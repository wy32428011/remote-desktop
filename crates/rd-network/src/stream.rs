use bytes::Bytes;
use parking_lot::Mutex;
use rd_core::{RdError, Result};
use rd_protocol::{read_control_frame, write_control_frame, ChannelId, ControlFrame, MessageType};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Semaphore};

use crate::connection::{channel_stream_priority, PeerConnection};

pub const VIDEO_STREAM_RESET_WRITE_ERR: u32 = 1;
pub const VIDEO_STREAM_RESET_TIMEOUT: u32 = 2;
pub const VIDEO_STREAM_RESET_SUPERSEDED: u32 = 3;

/// Sends a control frame.
pub async fn send_control<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ControlFrame,
) -> Result<()> {
    write_control_frame(writer, frame).await
}

/// Receives a control frame using pre-allocation header verification.
pub async fn recv_control<R, F>(reader: &mut R, validator: F) -> Result<ControlFrame>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnOnce(u16, MessageType, u64, u32) -> Result<()>,
{
    read_control_frame(reader, validator).await
}

struct TrackedShortStream {
    id: u64,
    is_keyframe: bool,
    started_at: Instant,
    cancel_tx: Option<oneshot::Sender<u32>>,
}

/// Tracks in-flight unidirectional video short streams so stale P-frame streams can be
/// immediately cancelled (`SendStream::reset`) when newer frames or keyframes arrive, or when
/// ABR triggers `flush_stale_frames`, and reports real in-flight age for `send_queue_age_ms`.
pub struct VideoShortStreamTracker {
    max_in_flight_pframes: usize,
    next_id: AtomicU64,
    entries: Mutex<VecDeque<TrackedShortStream>>,
    timed_out_pframes: AtomicU64,
    timed_out_keyframes: AtomicU64,
    cancelled_streams: AtomicU64,
}

impl Default for VideoShortStreamTracker {
    fn default() -> Self {
        Self::new(2)
    }
}

impl VideoShortStreamTracker {
    pub fn new(max_in_flight_pframes: usize) -> Self {
        Self {
            max_in_flight_pframes: max_in_flight_pframes.max(1),
            next_id: AtomicU64::new(1),
            entries: Mutex::new(VecDeque::with_capacity(8)),
            timed_out_pframes: AtomicU64::new(0),
            timed_out_keyframes: AtomicU64::new(0),
            cancelled_streams: AtomicU64::new(0),
        }
    }

    fn register(&self, is_keyframe: bool, started_at: Instant) -> (u64, oneshot::Receiver<u32>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.entries.lock().push_back(TrackedShortStream {
            id,
            is_keyframe,
            started_at,
            cancel_tx: Some(tx),
        });
        (id, rx)
    }

    fn remove(&self, id: u64) {
        let mut q = self.entries.lock();
        if let Some(pos) = q.iter().position(|e| e.id == id) {
            q.remove(pos);
        }
    }

    /// Cancels all in-flight P-frame short streams (e.g. when a fresh IDR keyframe arrives).
    pub fn cancel_pending_pframes(&self, reset_code: u32) -> usize {
        let mut q = self.entries.lock();
        let mut cancelled = 0usize;
        let mut keep = VecDeque::with_capacity(q.len());
        while let Some(mut entry) = q.pop_front() {
            if !entry.is_keyframe {
                if let Some(tx) = entry.cancel_tx.take() {
                    let _ = tx.send(reset_code);
                }
                cancelled += 1;
            } else {
                keep.push_back(entry);
            }
        }
        *q = keep;
        if cancelled > 0 {
            self.cancelled_streams
                .fetch_add(cancelled as u64, Ordering::Relaxed);
        }
        cancelled
    }

    /// Trims excess in-flight P-frame short streams so at most `max_in_flight_pframes - 1`
    /// remain before queueing a new P-frame.
    fn trim_pframes_for_new(&self) -> usize {
        let mut q = self.entries.lock();
        let mut p_count = q.iter().filter(|e| !e.is_keyframe).count();
        let mut cancelled = 0usize;
        while p_count >= self.max_in_flight_pframes {
            let Some(pos) = q.iter().position(|e| !e.is_keyframe) else {
                break;
            };
            if let Some(mut old) = q.remove(pos) {
                if let Some(tx) = old.cancel_tx.take() {
                    let _ = tx.send(VIDEO_STREAM_RESET_SUPERSEDED);
                }
                p_count -= 1;
                cancelled += 1;
            }
        }
        if cancelled > 0 {
            self.cancelled_streams
                .fetch_add(cancelled as u64, Ordering::Relaxed);
        }
        cancelled
    }

    /// Cancels ALL in-flight video short streams (keyframes and P-frames), e.g. on `flush_stale_frames`.
    pub fn cancel_all(&self, reset_code: u32) -> usize {
        let mut q = self.entries.lock();
        let mut cancelled = 0usize;
        while let Some(mut entry) = q.pop_front() {
            if let Some(tx) = entry.cancel_tx.take() {
                let _ = tx.send(reset_code);
            }
            cancelled += 1;
        }
        if cancelled > 0 {
            self.cancelled_streams
                .fetch_add(cancelled as u64, Ordering::Relaxed);
        }
        cancelled
    }

    pub fn in_flight_count(&self) -> usize {
        self.entries.lock().len()
    }

    /// Age of the oldest still-unacknowledged in-flight video short stream (ms), for `send_queue_age_ms`.
    pub fn oldest_in_flight_age_ms(&self) -> f32 {
        let q = self.entries.lock();
        q.iter()
            .map(|e| e.started_at)
            .min()
            .map(|ts| ts.elapsed().as_secs_f32() * 1000.0)
            .unwrap_or(0.0)
    }

    /// Atomically reads and resets the count of P-frame short streams that timed out or were peer-stopped.
    pub fn take_timed_out_pframes(&self) -> u64 {
        self.timed_out_pframes.swap(0, Ordering::Relaxed)
    }

    /// Atomically reads and resets the count of keyframe short streams that timed out or were peer-stopped.
    pub fn take_timed_out_keyframes(&self) -> u64 {
        self.timed_out_keyframes.swap(0, Ordering::Relaxed)
    }

    pub fn cancelled_streams_total(&self) -> u64 {
        self.cancelled_streams.load(Ordering::Relaxed)
    }
}

/// Sends a single complete encoded video frame over a dedicated unidirectional short QUIC stream
/// with deadline cancellation covering semaphore wait, `open_channel_uni`, write, and finish.
pub async fn send_video_short_stream(
    conn: &PeerConnection,
    session_epoch: u32,
    packet: Bytes,
    deadline: Duration,
    limiter: &Arc<Semaphore>,
) -> Result<()> {
    let started = Instant::now();
    let permit = tokio::time::timeout(deadline, limiter.clone().acquire_owned())
        .await
        .map_err(|_| RdError::Timeout("视频短流并发槽等待超时".into()))?
        .map_err(|_| RdError::Cancelled("视频短流信号量已关闭".into()))?;

    let rem = deadline.saturating_sub(started.elapsed());
    if rem.is_zero() {
        drop(permit);
        return Err(RdError::Timeout("视频短流建流前已超时".into()));
    }

    let mut send = tokio::time::timeout(
        rem,
        conn.open_channel_uni(ChannelId::Video, session_epoch),
    )
    .await
    .map_err(|_| RdError::Timeout("打开视频单向短流超时".into()))??;

    let rem_write = deadline.saturating_sub(started.elapsed());
    if rem_write.is_zero() {
        let _ = send.reset(VIDEO_STREAM_RESET_TIMEOUT.into());
        drop(permit);
        return Err(RdError::Timeout("视频短流写入前已超时，已重置流".into()));
    }

    let write_res = tokio::time::timeout(rem_write, async {
        send.write_all(&packet)
            .await
            .map_err(|e| RdError::Network(format!("写入视频短流失败: {e}")))?;
        send.finish()
            .map_err(|e| RdError::Network(format!("结束视频短流失败: {e}")))?;
        Ok::<(), RdError>(())
    })
    .await;

    drop(permit);

    match write_res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            let _ = send.reset(VIDEO_STREAM_RESET_WRITE_ERR.into());
            Err(e)
        }
        Err(_) => {
            let _ = send.reset(VIDEO_STREAM_RESET_TIMEOUT.into());
            Err(RdError::Timeout("视频短流发送超时，已重置流".into()))
        }
    }
}

/// Sends a single encoded video frame over a tracked unidirectional short QUIC stream:
/// - Keyframes get priority `+10` (above P-frames at `0`) and immediately cancel (`reset`) any stale in-flight P-frames.
/// - P-frames trim excess in-flight P-frames via `tracker` so obsolete frames never pile up in QUIC retransmit buffers.
/// - Bounds semaphore acquisition, `open_channel_uni`, write, finish, and post-finish peer delivery within `deadline`.
/// - When `await_peer_ack == true` (recommended for IDR keyframes), awaits `SendStream::stopped()` within `deadline`
///   and resets/returns `Err` on timeout or peer `STOP_SENDING`.
/// - When `await_peer_ack == false` (recommended for non-blocking P-frame fallback), monitors delivery in a lightweight
///   watcher that automatically resets the stream on deadline expiry or cancellation and updates `tracker` counters.
#[allow(clippy::too_many_arguments)]
pub async fn send_video_short_stream_tracked(
    conn: &PeerConnection,
    session_epoch: u32,
    packet: Bytes,
    is_keyframe: bool,
    deadline: Duration,
    limiter: &Arc<Semaphore>,
    tracker: &Arc<VideoShortStreamTracker>,
    await_peer_ack: bool,
) -> Result<()> {
    if is_keyframe {
        tracker.cancel_pending_pframes(VIDEO_STREAM_RESET_SUPERSEDED);
    } else {
        tracker.trim_pframes_for_new();
    }

    let started = Instant::now();
    let abs_deadline = tokio::time::Instant::now() + deadline;

    let permit = tokio::time::timeout(deadline, limiter.clone().acquire_owned())
        .await
        .map_err(|_| RdError::Timeout("视频短流并发槽等待超时".into()))?
        .map_err(|_| RdError::Cancelled("视频短流信号量已关闭".into()))?;

    let rem_open = deadline.saturating_sub(started.elapsed());
    if rem_open.is_zero() {
        drop(permit);
        return Err(RdError::Timeout("视频短流打开前已超时".into()));
    }

    let prio = if is_keyframe {
        channel_stream_priority(ChannelId::Video) + 10
    } else {
        channel_stream_priority(ChannelId::Video)
    };
    let mut send = tokio::time::timeout(
        rem_open,
        conn.open_channel_uni_with_priority(ChannelId::Video, session_epoch, prio),
    )
    .await
    .map_err(|_| RdError::Timeout("打开视频单向短流超时".into()))??;

    let rem_write = deadline.saturating_sub(started.elapsed());
    if rem_write.is_zero() {
        let _ = send.reset(VIDEO_STREAM_RESET_TIMEOUT.into());
        drop(permit);
        return Err(RdError::Timeout("视频短流写入前已超时，已重置流".into()));
    }

    let write_res = tokio::time::timeout(rem_write, async {
        send.write_all(&packet)
            .await
            .map_err(|e| RdError::Network(format!("写入视频短流失败: {e}")))?;
        send.finish()
            .map_err(|e| RdError::Network(format!("结束视频短流失败: {e}")))?;
        Ok::<(), RdError>(())
    })
    .await;

    match write_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let _ = send.reset(VIDEO_STREAM_RESET_WRITE_ERR.into());
            drop(permit);
            return Err(e);
        }
        Err(_) => {
            let _ = send.reset(VIDEO_STREAM_RESET_TIMEOUT.into());
            drop(permit);
            return Err(RdError::Timeout("视频短流发送超时，已重置流".into()));
        }
    }

    let (track_id, cancel_rx) = tracker.register(is_keyframe, started);

    if await_peer_ack {
        let res = tokio::select! {
            stopped = send.stopped() => {
                match stopped {
                    Ok(None) => Ok(()),
                    Ok(Some(code)) => {
                        if is_keyframe {
                            tracker.timed_out_keyframes.fetch_add(1, Ordering::Relaxed);
                        } else {
                            tracker.timed_out_pframes.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(RdError::Network(format!("对端中断视频短流 (STOP_SENDING={code})")))
                    }
                    Err(e) => Err(RdError::Network(format!("等待视频短流确认失败: {e}"))),
                }
            }
            code_res = cancel_rx => {
                let code = code_res.unwrap_or(VIDEO_STREAM_RESET_SUPERSEDED);
                let _ = send.reset(code.into());
                Err(RdError::Cancelled(format!("视频短流已被新帧或冲刷取消 (code={code})")))
            }
            _ = tokio::time::sleep_until(abs_deadline) => {
                let _ = send.reset(VIDEO_STREAM_RESET_TIMEOUT.into());
                if is_keyframe {
                    tracker.timed_out_keyframes.fetch_add(1, Ordering::Relaxed);
                } else {
                    tracker.timed_out_pframes.fetch_add(1, Ordering::Relaxed);
                }
                Err(RdError::Timeout("视频短流等待对端确认超时，已重置流".into()))
            }
        };
        tracker.remove(track_id);
        drop(permit);
        res
    } else {
        let tracker_bg = Arc::clone(tracker);
        tokio::spawn(async move {
            tokio::select! {
                stopped = send.stopped() => {
                    if let Ok(Some(_)) = stopped {
                        if is_keyframe {
                            tracker_bg.timed_out_keyframes.fetch_add(1, Ordering::Relaxed);
                        } else {
                            tracker_bg.timed_out_pframes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                code_res = cancel_rx => {
                    let code = code_res.unwrap_or(VIDEO_STREAM_RESET_SUPERSEDED);
                    let _ = send.reset(code.into());
                }
                _ = tokio::time::sleep_until(abs_deadline) => {
                    let _ = send.reset(VIDEO_STREAM_RESET_TIMEOUT.into());
                    if is_keyframe {
                        tracker_bg.timed_out_keyframes.fetch_add(1, Ordering::Relaxed);
                    } else {
                        tracker_bg.timed_out_pframes.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            tracker_bg.remove(track_id);
            drop(permit);
        });
        Ok(())
    }
}

/// Reads a single bounded video frame packet from a unidirectional short QUIC stream.
pub async fn recv_video_short_stream(
    mut recv: iroh::endpoint::RecvStream,
    max_bytes: usize,
    deadline: Duration,
) -> Result<Bytes> {
    let res = tokio::time::timeout(deadline, async {
        let data = recv
            .read_to_end(max_bytes)
            .await
            .map_err(|e| RdError::Network(format!("读取视频短流失败: {e}")))?;
        Ok::<Bytes, RdError>(Bytes::from(data))
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => {
            let _ = recv.stop(VIDEO_STREAM_RESET_TIMEOUT.into());
            Err(RdError::Timeout("视频短流接收超时，已停止读取".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_trims_stale_pframes_and_idr_cancels_all_pending_pframes() {
        let tracker = VideoShortStreamTracker::new(2);
        let t0 = Instant::now();

        let (_id1, mut rx1) = tracker.register(false, t0);
        let (_id2, mut rx2) = tracker.register(false, t0);
        assert_eq!(tracker.in_flight_count(), 2);

        // New P-frame trims oldest P-frame so at most max_in_flight_pframes - 1 remain
        assert_eq!(tracker.trim_pframes_for_new(), 1);
        assert_eq!(rx1.try_recv().ok(), Some(VIDEO_STREAM_RESET_SUPERSEDED));
        assert!(rx2.try_recv().is_err());

        // Register a keyframe + another P-frame, then cancel_pending_pframes must leave keyframe intact
        let (_idk, mut rxk) = tracker.register(true, t0);
        let (_id3, mut rx3) = tracker.register(false, t0);
        assert_eq!(tracker.cancel_pending_pframes(VIDEO_STREAM_RESET_SUPERSEDED), 2);
        assert_eq!(rx2.try_recv().ok(), Some(VIDEO_STREAM_RESET_SUPERSEDED));
        assert_eq!(rx3.try_recv().ok(), Some(VIDEO_STREAM_RESET_SUPERSEDED));
        assert!(rxk.try_recv().is_err());
        assert_eq!(tracker.in_flight_count(), 1);
        assert!(tracker.oldest_in_flight_age_ms() >= 0.0);

        // cancel_all cancels the remaining keyframe too
        assert_eq!(tracker.cancel_all(VIDEO_STREAM_RESET_TIMEOUT), 1);
        assert_eq!(rxk.try_recv().ok(), Some(VIDEO_STREAM_RESET_TIMEOUT));
        assert_eq!(tracker.in_flight_count(), 0);
        assert_eq!(tracker.cancelled_streams_total(), 4);
    }
}
