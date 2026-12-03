use bytes::{Bytes, BytesMut};
use rd_core::Result;
use rd_network::connection::PeerConnection;
use rd_network::datagram::send_video_fragments_datagram;
use rd_network::stream::send_video_short_stream;
use rd_protocol::{VideoFragmenter, VIDEO_HEADER_SIZE};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tracing::debug;

use crate::pipeline_host::OutgoingEncodedVideoFrame;

#[derive(Debug, Clone, Default)]
pub struct VideoTxStats {
    pub keyframes_sent: u64,
    pub pframes_sent_datagram: u64,
    pub pframes_sent_stream_fallback: u64,
    pub pframes_skipped_unacked: u64,
    pub tx_errors: u64,
    pub bytes_sent: u64,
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
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return self.is_acked(config_id);
            }
            let _ = tokio::time::timeout(rem, self.notify.notified()).await;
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

/// Hybrid video transmission per spec 5.6:
/// - Keyframes (IDR): sent over a dedicated unidirectional short QUIC stream with deadline reset.
/// - Predicted frames (P): fragmented and sent via unreliable QUIC datagrams when path MTU allows;
///   automatically falls back to bounded short QUIC stream when relay/path disables datagrams.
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
        const MAX_DATAGRAM_FRAGS_PER_PFRAME: usize = 24;
        let enqueued_at = Instant::now();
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
                    if frags.len() <= MAX_DATAGRAM_FRAGS_PER_PFRAME {
                        let bytes: u64 = frags.iter().map(|b| b.len() as u64).sum();
                        match send_video_fragments_datagram(
                            conn,
                            &frags,
                            enqueued_at,
                            Duration::from_millis(55),
                        ) {
                            Ok(()) => {
                                stats.pframes_sent_datagram += 1;
                                stats.bytes_sent += bytes;
                                return Ok(());
                            }
                            Err(e) => {
                                debug!(
                                    error = %e,
                                    frags = frags.len(),
                                    "datagram P-frame send failed; falling back to short stream"
                                );
                            }
                        }
                    } else {
                        debug!(
                            frags = frags.len(),
                            frame_id = frame.frame_id,
                            "large P-frame exceeds datagram burst cap; routing via bounded short stream"
                        );
                    }
                }
            }
        }

        // Relay, large P-frame, or datagram-failure fallback: bounded short uni stream (120ms deadline)
        let packet = VideoFragmenter::encode_single_stream_frame(
            session_epoch,
            frame.config_id,
            frame.frame_id,
            frame.capture_timestamp,
            frame.flags,
            &frame.data,
        )?;
        let len = packet.len() as u64;
        match send_video_short_stream(
            conn,
            session_epoch,
            packet,
            Duration::from_millis(120),
            short_stream_limiter,
        )
        .await
        {
            Ok(()) => {
                stats.pframes_sent_stream_fallback += 1;
                stats.bytes_sent += len;
                Ok(())
            }
            Err(e) => {
                stats.tx_errors += 1;
                debug!(error = %e, "fallback stream P-frame send aborted");
                Ok(())
            }
        }
    }
}
