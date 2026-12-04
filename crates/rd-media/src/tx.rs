use bytes::{Bytes, BytesMut};
use rd_core::{RdError, Result};
use rd_network::connection::PeerConnection;
use rd_network::datagram::send_video_fragments_datagram;
use rd_network::stream::{
    send_video_short_stream, send_video_short_stream_tracked, VideoShortStreamTracker,
};
use rd_protocol::{VideoFragmenter, VIDEO_HEADER_SIZE};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tracing::debug;

use crate::pipeline_host::OutgoingEncodedVideoFrame;

pub const DEFAULT_MAX_DATAGRAM_FRAGS_PER_PFRAME: u16 = 24;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoTxOptions {
    pub rtt_ms: f32,
    pub target_bitrate_kbps: u32,
    pub max_datagram_frags_per_pframe: u16,
    pub await_idr_peer_ack: bool,
}

impl Default for VideoTxOptions {
    fn default() -> Self {
        Self {
            rtt_ms: 25.0,
            target_bitrate_kbps: 2_000,
            max_datagram_frags_per_pframe: DEFAULT_MAX_DATAGRAM_FRAGS_PER_PFRAME,
            await_idr_peer_ack: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoTxOutcome {
    SentKeyframe,
    SentPFrameDatagram,
    SentPFrameShortStream,
    SkippedUnackedConfig,
    SkippedAwaitingIdr,
    /// Predicted frame could not be sent cleanly (datagram send buffer full or short-stream
    /// timeout/error), breaking the reference chain. Caller must halt P-frames and request IDR.
    DroppedRefChain,
}

#[derive(Debug, Clone, Default)]
pub struct VideoTxStats {
    pub keyframes_sent: u64,
    pub pframes_sent_datagram: u64,
    pub pframes_sent_stream_fallback: u64,
    pub pframes_skipped_unacked: u64,
    pub pframes_skipped_awaiting_idr: u64,
    pub pframes_dropped_ref_chain: u64,
    pub pframes_dropped_dgram_buffer_full: u64,
    pub tx_errors: u64,
    pub bytes_sent: u64,
}

/// Computes adaptive short-stream timeout for a P-frame: `max(250ms, 2 * rtt + frame_bits / bitrate)`,
/// capped at 2000ms so narrow/high-RTT links do not abort healthy P-frames prematurely while
/// truly stalled streams still reset cleanly.
pub fn compute_pframe_stream_deadline(
    rtt_ms: f32,
    target_bitrate_kbps: u32,
    packet_bytes: usize,
) -> Duration {
    let rtt = if rtt_ms.is_finite() && rtt_ms > 0.0 {
        rtt_ms as f64
    } else {
        25.0
    };
    let kbps = target_bitrate_kbps.max(80) as f64;
    let serial_ms = (packet_bytes as f64 * 8.0) / kbps;
    let ms = (2.0 * rtt + serial_ms).clamp(250.0, 2000.0);
    Duration::from_millis(ms.round() as u64)
}

/// Computes adaptive short-stream timeout for an IDR keyframe so narrow 80–300 kbps links
/// can finish delivering a recovery IDR without spurious resets.
pub fn compute_idr_stream_deadline(
    rtt_ms: f32,
    target_bitrate_kbps: u32,
    packet_bytes: usize,
) -> Duration {
    let rtt = if rtt_ms.is_finite() && rtt_ms > 0.0 {
        rtt_ms as f64
    } else {
        25.0
    };
    let kbps = target_bitrate_kbps.max(80) as f64;
    let serial_ms = (packet_bytes as f64 * 8.0) / kbps;
    let ms = (3.0 * rtt + serial_ms * 1.5 + 1500.0).clamp(5000.0, 15000.0);
    Duration::from_millis(ms.round() as u64)
}

/// Computes datagram max-age tolerance scaled gently for constrained/high-RTT paths.
pub fn compute_datagram_max_age(rtt_ms: f32, target_bitrate_kbps: u32) -> Duration {
    if target_bitrate_kbps >= 1_500 {
        return Duration::from_millis(55);
    }
    let rtt = if rtt_ms.is_finite() && rtt_ms > 0.0 {
        rtt_ms as f64
    } else {
        25.0
    };
    let ms = (55.0 + rtt * 0.5).clamp(55.0, 200.0);
    Duration::from_millis(ms.round() as u64)
}

/// Enforces spec 5.6 config synchronization:
/// wait for matching `VIDEO_CONFIG_ACK` before sending predicted frames under a new `config_id`.
#[derive(Debug, Default)]
pub struct ConfigAckGate {
    sent_config_id: AtomicU32,
    acked_config_id: AtomicU32,
    notify: Notify,
}

impl ConfigAckGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_config_sent(&self, config_id: u32) {
        self.sent_config_id.store(config_id, Ordering::Release);
    }

    pub fn sent_config_id(&self) -> u32 {
        self.sent_config_id.load(Ordering::Acquire)
    }

    pub fn acked_config_id(&self) -> u32 {
        self.acked_config_id.load(Ordering::Acquire)
    }

    pub fn on_ack(&self, config_id: u32, accepted: bool) {
        if accepted {
            let cur = self.acked_config_id.load(Ordering::Acquire);
            if config_id >= cur {
                self.acked_config_id.store(config_id, Ordering::Release);
            }
            self.notify.notify_waiters();
        }
    }

    pub fn is_acked(&self, config_id: u32) -> bool {
        self.acked_config_id.load(Ordering::Acquire) >= config_id
    }

    pub async fn wait_for_ack(&self, config_id: u32, timeout: Duration) -> bool {
        if self.is_acked(config_id) {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            // Register waiter BEFORE checking atomic state so `on_ack`'s `notify_waiters()`
            // can never race between the check and `.await` and cause a lost wakeup.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_acked(config_id) {
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return self.is_acked(config_id);
            }
            let _ = tokio::time::timeout(rem, notified).await;
            if self.is_acked(config_id) {
                return true;
            }
        }
    }
}

fn prepend_parameter_sets_if_needed(param_sets: &[u8], payload: &[u8]) -> Bytes {
    if param_sets.is_empty() || payload.starts_with(param_sets) {
        return Bytes::copy_from_slice(payload);
    }
    let mut out = BytesMut::with_capacity(param_sets.len() + payload.len());
    out.extend_from_slice(param_sets);
    out.extend_from_slice(payload);
    out.freeze()
}

/// Hybrid video transmission with `VideoShortStreamTracker`, atomic datagram admission,
/// adaptive P-frame/IDR deadlines, and explicit ref-chain break signaling (`VideoTxOutcome::DroppedRefChain`).
#[allow(clippy::too_many_arguments)]
pub async fn send_encoded_frame_hybrid_tracked(
    conn: &PeerConnection,
    session_epoch: u32,
    frame: &OutgoingEncodedVideoFrame,
    short_stream_limiter: &Arc<Semaphore>,
    tracker: &Arc<VideoShortStreamTracker>,
    options: VideoTxOptions,
    stats: &mut VideoTxStats,
    gate: Option<&ConfigAckGate>,
) -> Result<VideoTxOutcome> {
    if let Some(g) = gate {
        if !frame.is_keyframe && !g.is_acked(frame.config_id) {
            stats.pframes_skipped_unacked += 1;
            return Ok(VideoTxOutcome::SkippedUnackedConfig);
        }
    }

    if frame.is_keyframe {
        let annex_b = prepend_parameter_sets_if_needed(&frame.parameter_sets, &frame.data);
        let packet = VideoFragmenter::encode_single_stream_frame(
            session_epoch,
            frame.config_id,
            frame.frame_id,
            frame.capture_timestamp,
            frame.flags,
            &annex_b,
        )?;
        let len = packet.len() as u64;
        let deadline =
            compute_idr_stream_deadline(options.rtt_ms, options.target_bitrate_kbps, packet.len());
        match send_video_short_stream_tracked(
            conn,
            session_epoch,
            packet,
            true,
            deadline,
            short_stream_limiter,
            tracker,
            options.await_idr_peer_ack,
        )
        .await
        {
            Ok(()) => {
                stats.keyframes_sent += 1;
                stats.bytes_sent += len;
                Ok(VideoTxOutcome::SentKeyframe)
            }
            Err(e) => {
                stats.tx_errors += 1;
                Err(e)
            }
        }
    } else {
        let max_frags = options
            .max_datagram_frags_per_pframe
            .clamp(1, DEFAULT_MAX_DATAGRAM_FRAGS_PER_PFRAME) as usize;
        let enqueued_at = Instant::now();
        let dgram_max_age =
            compute_datagram_max_age(options.rtt_ms, options.target_bitrate_kbps);

        if let Some(max_dgram) = conn.max_datagram_size() {
            if max_dgram > VIDEO_HEADER_SIZE + 64 {
                if let Ok(frags) = VideoFragmenter::fragment_for_datagram(
                    session_epoch,
                    frame.config_id,
                    frame.frame_id,
                    frame.capture_timestamp,
                    frame.flags,
                    &frame.data,
                    max_dgram,
                ) {
                    if frags.len() <= max_frags {
                        let bytes: usize = frags.iter().map(|b| b.len()).sum();
                        let avail_before = conn.datagram_send_buffer_space();
                        if avail_before < bytes {
                            // Congested datagram send buffer: atomically drop the entire P-frame
                            // and signal ref-chain break instead of spilling into a reliable stream.
                            stats.pframes_dropped_dgram_buffer_full += 1;
                            stats.pframes_dropped_ref_chain += 1;
                            debug!(
                                avail_bytes = avail_before,
                                frame_bytes = bytes,
                                frame_id = frame.frame_id,
                                "datagram send buffer full; dropping whole P-frame and breaking ref chain"
                            );
                            return Ok(VideoTxOutcome::DroppedRefChain);
                        }
                        match send_video_fragments_datagram(
                            conn,
                            &frags,
                            enqueued_at,
                            dgram_max_age,
                        ) {
                            Ok(()) => {
                                stats.pframes_sent_datagram += 1;
                                stats.bytes_sent += bytes as u64;
                                return Ok(VideoTxOutcome::SentPFrameDatagram);
                            }
                            Err(e) => {
                                // Whole-frame atomic rejection (buffer race / partial queue / expired):
                                // report ref-chain break rather than silently pushing more bytes onto QUIC.
                                stats.pframes_dropped_dgram_buffer_full += 1;
                                stats.pframes_dropped_ref_chain += 1;
                                debug!(
                                    error = %e,
                                    frags = frags.len(),
                                    frame_id = frame.frame_id,
                                    "atomic datagram P-frame send rejected; signaling ref-chain break"
                                );
                                return Ok(VideoTxOutcome::DroppedRefChain);
                            }
                        }
                    } else {
                        debug!(
                            frags = frags.len(),
                            max_frags,
                            frame_id = frame.frame_id,
                            "P-frame exceeds dynamic datagram fragment cap; routing via tracked short stream"
                        );
                    }
                }
            }
        }

        // Relay / datagram-disabled / >max_frags fallback: tracked short uni stream with adaptive deadline
        let packet = VideoFragmenter::encode_single_stream_frame(
            session_epoch,
            frame.config_id,
            frame.frame_id,
            frame.capture_timestamp,
            frame.flags,
            &frame.data,
        )?;
        let len = packet.len() as u64;
        let deadline = compute_pframe_stream_deadline(
            options.rtt_ms,
            options.target_bitrate_kbps,
            packet.len(),
        );
        match send_video_short_stream_tracked(
            conn,
            session_epoch,
            packet,
            false,
            deadline,
            short_stream_limiter,
            tracker,
            false,
        )
        .await
        {
            Ok(()) => {
                stats.pframes_sent_stream_fallback += 1;
                stats.bytes_sent += len;
                Ok(VideoTxOutcome::SentPFrameShortStream)
            }
            Err(e) => {
                stats.tx_errors += 1;
                stats.pframes_dropped_ref_chain += 1;
                debug!(
                    error = %e,
                    frame_id = frame.frame_id,
                    deadline_ms = deadline.as_millis() as u64,
                    "fallback tracked short-stream P-frame failed; signaling ref-chain break"
                );
                Ok(VideoTxOutcome::DroppedRefChain)
            }
        }
    }
}

/// Backward-compatible hybrid video transmission helper.
/// Unlike the legacy implementation, a P-frame timeout/buffer-full drop now returns `Err`
/// rather than silently returning `Ok(())`, preventing silent reference-chain breakage.
pub async fn send_encoded_frame_hybrid(
    conn: &PeerConnection,
    session_epoch: u32,
    frame: &OutgoingEncodedVideoFrame,
    short_stream_limiter: &Arc<Semaphore>,
    stats: &mut VideoTxStats,
    gate: Option<&ConfigAckGate>,
) -> Result<()> {
    if let Some(g) = gate {
        if !frame.is_keyframe && !g.is_acked(frame.config_id) {
            stats.pframes_skipped_unacked += 1;
            return Ok(());
        }
    }

    if frame.is_keyframe {
        let annex_b = prepend_parameter_sets_if_needed(&frame.parameter_sets, &frame.data);
        let packet = VideoFragmenter::encode_single_stream_frame(
            session_epoch,
            frame.config_id,
            frame.frame_id,
            frame.capture_timestamp,
            frame.flags,
            &annex_b,
        )?;
        let len = packet.len() as u64;
        match send_video_short_stream(
            conn,
            session_epoch,
            packet,
            Duration::from_millis(5000),
            short_stream_limiter,
        )
        .await
        {
            Ok(()) => {
                stats.keyframes_sent += 1;
                stats.bytes_sent += len;
                Ok(())
            }
            Err(e) => {
                stats.tx_errors += 1;
                Err(e)
            }
        }
    } else {
        let tracker = Arc::new(VideoShortStreamTracker::new(2));
        let outcome = send_encoded_frame_hybrid_tracked(
            conn,
            session_epoch,
            frame,
            short_stream_limiter,
            &tracker,
            VideoTxOptions::default(),
            stats,
            gate,
        )
        .await?;
        if outcome == VideoTxOutcome::DroppedRefChain {
            return Err(RdError::Timeout(
                "预测视频帧发送失败导致参考链中断".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_ack_gate_wait_for_ack_never_loses_wakeup_under_concurrent_ack() {
        for iter in 1..=200u32 {
            let gate = Arc::new(ConfigAckGate::new());
            gate.mark_config_sent(iter);
            let gate_ack = Arc::clone(&gate);
            let t0 = Instant::now();

            let ack_task = tokio::spawn(async move {
                // Deliberately trigger concurrent ack immediately on another worker thread
                tokio::task::yield_now().await;
                gate_ack.on_ack(iter, true);
            });

            let ok = gate.wait_for_ack(iter, Duration::from_secs(2)).await;
            let elapsed = t0.elapsed();
            ack_task.await.unwrap();

            assert!(ok, "iter {iter}: wait_for_ack must succeed");
            assert!(
                elapsed < Duration::from_millis(500),
                "iter {iter}: wait_for_ack lost wakeup and stalled for {elapsed:?}"
            );
        }
    }
}
