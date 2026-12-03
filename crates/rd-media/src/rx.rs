use bytes::{Bytes, BytesMut};
use rd_core::VideoCodec;
use rd_protocol::{
    pb, ReassemblerConfig, VideoFragmentHeader, VideoReassembler, VIDEO_FLAG_FULL_RANGE,
    VIDEO_FLAG_KEYFRAME,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct DecodedReadyFrame {
    pub config_id: u32,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub frame_id: u64,
    pub capture_timestamp: u64,
    pub is_keyframe: bool,
    pub full_range: bool,
    pub display_numeric_id: u32,
    pub display_rotation: u32,
    pub topology_epoch: u32,
    pub payload: Bytes,
}

#[derive(Debug, Clone)]
pub struct VideoRxConfig {
    pub reassembler: ReassemblerConfig,
    pub keyframe_request_cooldown: Duration,
    pub receiver_report_interval: Duration,
}

impl Default for VideoRxConfig {
    fn default() -> Self {
        Self {
            reassembler: ReassemblerConfig::default(),
            keyframe_request_cooldown: Duration::from_millis(350),
            receiver_report_interval: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VideoRxStats {
    pub received_frames: u64,
    pub datagram_packets: u64,
    pub short_stream_packets: u64,
    pub dropped_incomplete_frames: u64,
    pub dropped_ref_chain_frames: u64,
    pub rejected_packets: u64,
    pub keyframe_requests_sent: u64,
    pub rx_fps: f64,
    pub goodput_kbps: f64,
    pub frame_loss_rate: f64,
}

#[derive(Debug, Default)]
pub struct VideoRxOutcome {
    pub frame: Option<DecodedReadyFrame>,
    pub request_keyframe: Option<pb::RequestKeyframe>,
}

/// Controller-side video RX pipeline with spec section 5.5/5.6/7.4 reference-chain recovery:
/// - Rejects stale epochs and unconfigured packets
/// - Discards predicted P-frames when an incomplete frame breaks the reference chain
/// - Automatically requests a clean IDR (rate-limited)
pub struct VideoRxPipeline {
    cfg: VideoRxConfig,
    reassembler: VideoReassembler,
    active_epoch: u32,
    active_config: Option<pb::VideoConfig>,
    active_codec: VideoCodec,
    waiting_for_idr: bool,
    need_param_prepend: bool,
    last_complete_frame_id: u64,
    last_observed_reassembler_drops: u64,
    config_applied_at: Option<Instant>,
    last_kf_req_at: Option<Instant>,
    awaiting_idr_attempts: u32,
    last_report_at: Instant,
    fps_window: VecDeque<(Instant, usize)>,
    stats: VideoRxStats,
}

impl VideoRxPipeline {
    pub fn new(cfg: VideoRxConfig) -> Self {
        Self {
            reassembler: VideoReassembler::new(cfg.reassembler),
            cfg,
            active_epoch: 0,
            active_config: None,
            active_codec: VideoCodec::H264,
            waiting_for_idr: true,
            need_param_prepend: true,
            last_complete_frame_id: 0,
            last_observed_reassembler_drops: 0,
            config_applied_at: None,
            last_kf_req_at: None,
            awaiting_idr_attempts: 0,
            last_report_at: Instant::now(),
            fps_window: VecDeque::with_capacity(180),
            stats: VideoRxStats::default(),
        }
    }

    pub fn set_session_epoch(&mut self, epoch: u32) {
        self.active_epoch = epoch;
        let cfg_id = self.active_config.as_ref().map(|c| c.config_id).unwrap_or(0);
        self.reassembler.set_active_epoch_and_config(epoch, cfg_id);
        self.waiting_for_idr = true;
        self.last_complete_frame_id = 0;
    }

    pub fn apply_video_config(
        &mut self,
        vcfg: pb::VideoConfig,
        session_epoch: u32,
        decoder_name: &str,
        hardware_decoding: bool,
    ) -> pb::VideoConfigAck {
        let Some(codec) = VideoCodec::from_wire_str(&vcfg.codec) else {
            return pb::VideoConfigAck {
                config_id: vcfg.config_id,
                accepted: false,
                decoder_name: decoder_name.to_string(),
                hardware_decoding,
                reason: format!("不支持的视频编解码器: {}", vcfg.codec),
            };
        };

        self.active_epoch = session_epoch;
        self.active_codec = codec;
        self.reassembler
            .set_active_epoch_and_config(session_epoch, vcfg.config_id);
        let config_id = vcfg.config_id;
        self.active_config = Some(vcfg);
        self.waiting_for_idr = true;
        self.need_param_prepend = true;
        self.last_complete_frame_id = 0;
        self.config_applied_at = Some(Instant::now());
        self.last_kf_req_at = None;
        self.awaiting_idr_attempts = 0;

        pb::VideoConfigAck {
            config_id,
            accepted: true,
            decoder_name: decoder_name.to_string(),
            hardware_decoding,
            reason: String::new(),
        }
    }

    fn maybe_request_keyframe(&mut self, reason: &str) -> Option<pb::RequestKeyframe> {
        let cfg_id = self.active_config.as_ref()?.config_id;
        let now = Instant::now();
        if let Some(last) = self.last_kf_req_at {
            if now.duration_since(last) < self.cfg.keyframe_request_cooldown {
                return None;
            }
        }
        self.last_kf_req_at = Some(now);
        self.stats.keyframe_requests_sent += 1;
        Some(pb::RequestKeyframe {
            config_id: cfg_id,
            reason: reason.to_string(),
        })
    }

    fn prune_window(&mut self, now: Instant) {
        while self
            .fps_window
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(1))
        {
            self.fps_window.pop_front();
        }
        let bytes: usize = self.fps_window.iter().map(|(_, b)| *b).sum();
        self.stats.rx_fps = self.fps_window.len() as f64;
        self.stats.goodput_kbps = (bytes as f64 * 8.0) / 1000.0;
    }

    pub fn on_incoming_packet(&mut self, raw: &[u8], from_short_stream: bool) -> VideoRxOutcome {
        if from_short_stream {
            self.stats.short_stream_packets += 1;
        } else {
            self.stats.datagram_packets += 1;
        }

        // Fast-check config/epoch before reassembling if no config applied yet
        let Some(cfg) = self.active_config.clone() else {
            self.stats.rejected_packets += 1;
            return VideoRxOutcome::default();
        };
        if let Ok(hdr) = VideoFragmentHeader::decode(raw) {
            if hdr.config_id != cfg.config_id {
                self.stats.rejected_packets += 1;
                return VideoRxOutcome::default();
            }
        }

        let res = self.reassembler.push_packet(raw);
        self.stats.dropped_incomplete_frames = self.reassembler.dropped_incomplete_frames;
        self.stats.rejected_packets = self.reassembler.rejected_malformed_packets;

        let mut outcome = VideoRxOutcome::default();
        if self.reassembler.dropped_incomplete_frames > self.last_observed_reassembler_drops {
            self.last_observed_reassembler_drops = self.reassembler.dropped_incomplete_frames;
            self.waiting_for_idr = true;
            outcome.request_keyframe = self.maybe_request_keyframe("fragment_timeout_drop");
        }

        let reassembled = match res {
            Ok(Some(f)) => f,
            Ok(None) => return outcome,
            Err(_) => {
                self.stats.rejected_packets = self.reassembler.rejected_malformed_packets;
                return outcome;
            }
        };

        let is_keyframe = (reassembled.flags & VIDEO_FLAG_KEYFRAME) != 0;
        let full_range = (reassembled.flags & VIDEO_FLAG_FULL_RANGE) != 0;

        if is_keyframe {
            self.waiting_for_idr = false;
            self.awaiting_idr_attempts = 0;
            self.last_complete_frame_id = reassembled.frame_id;
        } else {
            let broken_chain = self.waiting_for_idr
                || (self.last_complete_frame_id != 0
                    && reassembled.frame_id > self.last_complete_frame_id + 1);
            if broken_chain {
                self.waiting_for_idr = true;
                self.stats.dropped_ref_chain_frames += 1;
                if outcome.request_keyframe.is_none() {
                    outcome.request_keyframe =
                        self.maybe_request_keyframe("reference_chain_broken");
                }
                return outcome;
            }
            self.last_complete_frame_id = reassembled.frame_id;
        }

        let payload = if is_keyframe
            && self.need_param_prepend
            && !cfg.parameter_sets.is_empty()
            && !reassembled.data.starts_with(&cfg.parameter_sets)
        {
            self.need_param_prepend = false;
            let mut buf = BytesMut::with_capacity(cfg.parameter_sets.len() + reassembled.data.len());
            buf.extend_from_slice(&cfg.parameter_sets);
            buf.extend_from_slice(&reassembled.data);
            buf.freeze()
        } else {
            if is_keyframe {
                self.need_param_prepend = false;
            }
            reassembled.data
        };

        let now = Instant::now();
        self.fps_window.push_back((now, payload.len()));
        self.prune_window(now);
        self.stats.received_frames += 1;

        let total_frames = self.stats.received_frames
            + self.stats.dropped_incomplete_frames
            + self.stats.dropped_ref_chain_frames;
        self.stats.frame_loss_rate = if total_frames == 0 {
            0.0
        } else {
            (self.stats.dropped_incomplete_frames + self.stats.dropped_ref_chain_frames) as f64
                / total_frames as f64
        };

        outcome.frame = Some(DecodedReadyFrame {
            config_id: reassembled.config_id,
            codec: self.active_codec,
            width: cfg.width,
            height: cfg.height,
            frame_id: reassembled.frame_id,
            capture_timestamp: reassembled.capture_timestamp,
            is_keyframe,
            full_range,
            display_numeric_id: cfg.display_numeric_id,
            display_rotation: cfg.display_rotation,
            topology_epoch: cfg.topology_epoch,
            payload,
        });
        outcome
    }

    pub fn tick(&mut self) -> Option<pb::RequestKeyframe> {
        let now = Instant::now();
        self.prune_window(now);
        let expired = self.reassembler.purge_expired();
        self.stats.dropped_incomplete_frames = self.reassembler.dropped_incomplete_frames;
        if expired > 0 || self.reassembler.dropped_incomplete_frames > self.last_observed_reassembler_drops
        {
            self.last_observed_reassembler_drops = self.reassembler.dropped_incomplete_frames;
            self.waiting_for_idr = true;
            return self.maybe_request_keyframe("periodic_fragment_expire");
        }
        // If we are still waiting for an initial/recovery IDR after applying a VideoConfig,
        // request the first refresh after 450ms and apply exponential backoff (1500ms -> 3000ms)
        // for subsequent retries so slow/relay paths never suffer RequestKeyframe storms.
        if self.waiting_for_idr
            && self
                .config_applied_at
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(450))
        {
            let backoff = match self.awaiting_idr_attempts {
                0 => Duration::ZERO,
                1 => Duration::from_millis(1500),
                _ => Duration::from_millis(3000),
            };
            let due = self
                .last_kf_req_at
                .map(|t| now.duration_since(t) >= backoff)
                .unwrap_or(true);
            if due {
                if let Some(req) = self.maybe_request_keyframe("awaiting_idr_timeout") {
                    self.awaiting_idr_attempts = self.awaiting_idr_attempts.saturating_add(1);
                    return Some(req);
                }
            }
        }
        None
    }

    pub fn maybe_build_receiver_report(
        &mut self,
        render_fps: f64,
        decode_time_ms: f64,
        decode_queue_depth: u32,
        estimated_e2e_ms: f64,
        packet_loss_rate: f64,
    ) -> Option<pb::ReceiverReport> {
        let now = Instant::now();
        if now.duration_since(self.last_report_at) < self.cfg.receiver_report_interval {
            return None;
        }
        self.last_report_at = now;
        self.prune_window(now);

        let config_id = self.active_config.as_ref().map(|c| c.config_id).unwrap_or(0);
        Some(pb::ReceiverReport {
            report_timestamp_us: rd_core::monotonic_us(),
            config_id,
            last_complete_frame_id: self.last_complete_frame_id,
            rx_fps: self.stats.rx_fps,
            render_fps,
            frame_loss_rate: self.stats.frame_loss_rate,
            packet_loss_rate: packet_loss_rate.clamp(0.0, 1.0),
            goodput_kbps: self.stats.goodput_kbps,
            decode_time_ms,
            decode_queue_depth,
            estimated_e2e_ms,
        })
    }

    pub fn stats(&self) -> VideoRxStats {
        self.stats.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn awaiting_idr_uses_backoff_and_receiver_report_records_packet_loss() {
        let mut rx = VideoRxPipeline::new(VideoRxConfig {
            receiver_report_interval: Duration::ZERO,
            ..Default::default()
        });
        let ack = rx.apply_video_config(
            pb::VideoConfig {
                config_id: 1,
                codec: "h264".into(),
                width: 1280,
                height: 720,
                fps: 30,
                bitrate_kbps: 1500,
                ..Default::default()
            },
            1,
            "test-dec",
            true,
        );
        assert!(ack.accepted);
        // Immediately after config_applied_at, tick() must NOT spam awaiting_idr_timeout
        assert!(rx.tick().is_none());

        // Simulate 900ms elapsed without IDR -> first request allowed
        rx.config_applied_at = Some(Instant::now() - Duration::from_millis(900));
        let first = rx.tick();
        assert!(first.is_some());
        assert_eq!(rx.awaiting_idr_attempts, 1);

        // Immediately after first request, backoff (1500ms) suppresses duplicate storm
        assert!(rx.tick().is_none());

        // ReceiverReport preserves real packet_loss_rate passed from PathSnapshot
        let rep = rx
            .maybe_build_receiver_report(30.0, 2.5, 0, 12.0, 0.045)
            .expect("receiver report");
        assert!((rep.packet_loss_rate - 0.045).abs() < 1e-6);
    }
}
