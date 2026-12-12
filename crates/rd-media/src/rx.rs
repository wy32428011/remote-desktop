use bytes::{Bytes, BytesMut};
use rd_core::VideoCodec;
use rd_protocol::{
    pb, ReassemblerConfig, VideoFragmentHeader, VideoReassembler, VIDEO_FLAG_FULL_RANGE,
    VIDEO_FLAG_KEYFRAME,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const LOSS_WINDOW_DURATION: Duration = Duration::from_secs(2);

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
            keyframe_request_cooldown: Duration::from_millis(1000),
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
    pub window_frames_received: u32,
    pub window_frames_dropped: u32,
    pub jitter_ms: f64,
    pub waiting_for_idr: bool,
    pub stalled_ms: u32,
}

#[derive(Debug, Default)]
pub struct VideoRxOutcome {
    pub frame: Option<DecodedReadyFrame>,
    pub request_keyframe: Option<pb::RequestKeyframe>,
}

/// Controller-side video RX pipeline with spec section 5.5/5.6/7.4 reference-chain recovery:
/// - Rejects stale epochs and unconfigured packets
/// - Discards predicted P-frames when an incomplete frame breaks the reference chain
/// - Requests a single initial IDR on break and delegates all retries to `tick()` with RTT-adaptive
///   exponential backoff (`max(1000ms, 3*rtt)` -> 2s -> 4s), preventing PLI storms on narrow links
/// - Tracks sliding 2s window frame loss, inter-arrival jitter, and `stalled_ms` for `ReceiverReport`
pub struct VideoRxPipeline {
    cfg: VideoRxConfig,
    reassembler: VideoReassembler,
    active_epoch: u32,
    active_config: Option<pb::VideoConfig>,
    active_codec: VideoCodec,
    waiting_for_idr: bool,
    waiting_for_idr_since: Option<Instant>,
    need_param_prepend: bool,
    last_complete_frame_id: u64,
    last_observed_reassembler_drops: u64,
    config_applied_at: Option<Instant>,
    last_kf_req_at: Option<Instant>,
    awaiting_idr_attempts: u32,
    rtt_ms: f32,
    last_report_at: Instant,
    fps_window: VecDeque<(Instant, usize)>,
    loss_window: VecDeque<(Instant, bool)>,
    last_frame_arrival: Option<(Instant, u64)>,
    jitter_ms_ema: f64,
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
            waiting_for_idr_since: None,
            need_param_prepend: true,
            last_complete_frame_id: 0,
            last_observed_reassembler_drops: 0,
            config_applied_at: None,
            last_kf_req_at: None,
            awaiting_idr_attempts: 0,
            rtt_ms: 0.0,
            last_report_at: Instant::now(),
            fps_window: VecDeque::with_capacity(180),
            loss_window: VecDeque::with_capacity(256),
            last_frame_arrival: None,
            jitter_ms_ema: 0.0,
            stats: VideoRxStats::default(),
        }
    }

    pub fn set_session_epoch(&mut self, epoch: u32) {
        self.active_epoch = epoch;
        let cfg_id = self.active_config.as_ref().map(|c| c.config_id).unwrap_or(0);
        self.reassembler.set_active_epoch_and_config(epoch, cfg_id);
        self.waiting_for_idr = true;
        self.waiting_for_idr_since = Some(Instant::now());
        self.last_complete_frame_id = 0;
        self.last_kf_req_at = None;
        self.awaiting_idr_attempts = 0;
    }

    /// Updates observed path RTT (ms) used for RTT-adaptive PLI retry backoff (`max(1000ms, 3*rtt)`).
    pub fn set_rtt_ms(&mut self, rtt_ms: f32) {
        if rtt_ms.is_finite() && rtt_ms >= 0.0 {
            self.rtt_ms = rtt_ms;
        }
    }

    /// Dynamically updates fragment reassembly timeout (clamped by `VideoReassembler` to `[50ms, 2000ms]`).
    pub fn set_reassembler_max_wait(&mut self, max_wait: Duration) {
        self.reassembler.set_max_wait(max_wait);
    }

    pub fn reassembler_max_wait(&self) -> Duration {
        self.reassembler.max_wait()
    }

    /// Updates both RTT-adaptive PLI backoff and dynamic `VideoReassembler::max_wait` from live path metrics.
    pub fn update_network_conditions(
        &mut self,
        rtt_ms: f32,
        target_bitrate_kbps: u32,
        approx_frame_bytes: usize,
    ) {
        self.set_rtt_ms(rtt_ms);
        let recommended =
            VideoReassembler::recommended_max_wait(rtt_ms, target_bitrate_kbps, approx_frame_bytes);
        self.reassembler.set_max_wait(recommended);
    }

    pub fn window_frame_loss_rate(&self) -> f64 {
        self.stats.frame_loss_rate
    }

    pub fn window_frames_received(&self) -> u32 {
        self.stats.window_frames_received
    }

    pub fn window_frames_dropped(&self) -> u32 {
        self.stats.window_frames_dropped
    }

    pub fn waiting_for_idr(&self) -> bool {
        self.waiting_for_idr
    }

    pub fn stalled_ms(&self) -> u32 {
        if !self.waiting_for_idr {
            return 0;
        }
        self.waiting_for_idr_since
            .map(|t| t.elapsed().as_millis().min(u32::MAX as u128) as u32)
            .unwrap_or(0)
    }

    pub fn estimated_jitter_ms(&self) -> f64 {
        self.jitter_ms_ema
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

        let now = Instant::now();
        self.active_epoch = session_epoch;
        self.active_codec = codec;
        self.reassembler
            .set_active_epoch_and_config(session_epoch, vcfg.config_id);
        let config_id = vcfg.config_id;
        self.active_config = Some(vcfg);
        self.waiting_for_idr = true;
        self.waiting_for_idr_since = Some(now);
        self.need_param_prepend = true;
        self.last_complete_frame_id = 0;
        self.config_applied_at = Some(now);
        self.last_kf_req_at = None;
        self.awaiting_idr_attempts = 0;
        self.last_frame_arrival = None;
        self.stats.waiting_for_idr = true;
        self.stats.stalled_ms = 0;

        pb::VideoConfigAck {
            config_id,
            accepted: true,
            decoder_name: decoder_name.to_string(),
            hardware_decoding,
            reason: String::new(),
        }
    }

    fn enter_waiting_for_idr(&mut self, now: Instant) -> bool {
        let newly_entered = !self.waiting_for_idr;
        self.waiting_for_idr = true;
        if self.waiting_for_idr_since.is_none() {
            self.waiting_for_idr_since = Some(now);
        }
        self.stats.waiting_for_idr = true;
        self.stats.stalled_ms = self.stalled_ms();
        newly_entered
    }

    fn pli_retry_backoff(&self) -> Duration {
        let base_ms = ((self.rtt_ms.max(0.0) as f64) * 3.0).clamp(1000.0, 4000.0) as u64;
        match self.awaiting_idr_attempts {
            0 => Duration::ZERO,
            1 => Duration::from_millis(base_ms),
            2 => Duration::from_millis((base_ms * 2).clamp(2000, 4000)),
            _ => Duration::from_millis((base_ms * 4).clamp(4000, 6000)),
        }
    }

    fn should_emit_pli_at(&self, now: Instant, newly_entered: bool) -> bool {
        if !self.waiting_for_idr || self.active_config.is_none() {
            return false;
        }
        if newly_entered || self.awaiting_idr_attempts == 0 || self.last_kf_req_at.is_none() {
            return true;
        }
        let backoff = self.pli_retry_backoff();
        self.last_kf_req_at
            .map(|t| now.saturating_duration_since(t) >= backoff)
            .unwrap_or(true)
    }

    fn maybe_request_keyframe(&mut self, reason: &str) -> Option<pb::RequestKeyframe> {
        let cfg_id = self.active_config.as_ref()?.config_id;
        let now = Instant::now();
        let min_cooldown = if self.rtt_ms > 0.0 {
            self.cfg
                .keyframe_request_cooldown
                .max(Duration::from_millis((self.rtt_ms as f64 * 3.0).round() as u64))
        } else {
            self.cfg.keyframe_request_cooldown
        };
        if let Some(last) = self.last_kf_req_at {
            if now.duration_since(last) < min_cooldown {
                return None;
            }
        }
        self.last_kf_req_at = Some(now);
        self.awaiting_idr_attempts = self.awaiting_idr_attempts.saturating_add(1);
        self.stats.keyframe_requests_sent += 1;
        Some(pb::RequestKeyframe {
            config_id: cfg_id,
            reason: reason.to_string(),
        })
    }

    /// Marks the receiver reference chain as needing a fresh IDR (e.g. after a local decoder error
    /// or viewport reopen) and returns a rate-limited `RequestKeyframe` if due immediately;
    /// if currently throttled by cooldown, `tick()` / incoming packets automatically retry once due.
    pub fn request_recovery_idr(&mut self, reason: &str) -> Option<pb::RequestKeyframe> {
        let now = Instant::now();
        let newly_entered = self.enter_waiting_for_idr(now);
        if self.should_emit_pli_at(now, newly_entered) {
            self.maybe_request_keyframe(reason)
        } else {
            None
        }
    }

    fn record_window_drop(&mut self, now: Instant, count: u64) {
        let capped = count.min(64);
        for _ in 0..capped {
            self.loss_window.push_back((now, false));
        }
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

        while self
            .loss_window
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > LOSS_WINDOW_DURATION)
        {
            self.loss_window.pop_front();
        }
        let mut recv_cnt = 0u32;
        let mut drop_cnt = 0u32;
        for &(_, received) in &self.loss_window {
            if received {
                recv_cnt = recv_cnt.saturating_add(1);
            } else {
                drop_cnt = drop_cnt.saturating_add(1);
            }
        }
        self.stats.window_frames_received = recv_cnt;
        self.stats.window_frames_dropped = drop_cnt;
        let total = recv_cnt.saturating_add(drop_cnt);
        self.stats.frame_loss_rate = if total == 0 {
            0.0
        } else {
            drop_cnt as f64 / total as f64
        };
        self.stats.jitter_ms = self.jitter_ms_ema;
        self.stats.waiting_for_idr = self.waiting_for_idr;
        self.stats.stalled_ms = self.stalled_ms();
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

        let now = Instant::now();
        let res = self.reassembler.push_packet(raw);
        self.stats.dropped_incomplete_frames = self.reassembler.dropped_incomplete_frames;
        self.stats.rejected_packets = self.reassembler.rejected_malformed_packets;

        let mut outcome = VideoRxOutcome::default();
        if self.reassembler.dropped_incomplete_frames > self.last_observed_reassembler_drops {
            let delta =
                self.reassembler.dropped_incomplete_frames - self.last_observed_reassembler_drops;
            self.last_observed_reassembler_drops = self.reassembler.dropped_incomplete_frames;
            self.record_window_drop(now, delta);
            let newly_entered = self.enter_waiting_for_idr(now);
            // Emit initial PLI on break, or retry when backoff has elapsed without an IDR arriving.
            if self.should_emit_pli_at(now, newly_entered) {
                outcome.request_keyframe = self.maybe_request_keyframe("fragment_timeout_drop");
            }
            self.prune_window(now);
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
            self.waiting_for_idr_since = None;
            self.awaiting_idr_attempts = 0;
            self.last_complete_frame_id = reassembled.frame_id;
        } else {
            // Drop late/duplicate out-of-order P-frames (`frame_id <= last_complete_frame_id`)
            // without poisoning the decoder DPB or rewinding `last_complete_frame_id`!
            if !self.waiting_for_idr
                && self.last_complete_frame_id != 0
                && reassembled.frame_id <= self.last_complete_frame_id
                && (self.last_complete_frame_id - reassembled.frame_id) < 64
            {
                self.stats.dropped_ref_chain_frames += 1;
                self.prune_window(now);
                return outcome;
            }

            let broken_chain = self.waiting_for_idr
                || self.last_complete_frame_id == 0
                || reassembled.frame_id != self.last_complete_frame_id + 1;
            if broken_chain {
                let newly_entered = self.enter_waiting_for_idr(now);
                self.stats.dropped_ref_chain_frames += 1;
                self.record_window_drop(now, 1);
                self.prune_window(now);
                if outcome.request_keyframe.is_none()
                    && self.should_emit_pli_at(now, newly_entered)
                {
                    outcome.request_keyframe =
                        self.maybe_request_keyframe("reference_chain_broken");
                }
                return outcome;
            }
            self.last_complete_frame_id = reassembled.frame_id;
        }

        // Always ensure every IDR carries SPS/PPS/VPS parameter sets so mid-session decoder
        // flushes or software fallbacks can initialize cleanly on any recovery keyframe.
        let payload = if is_keyframe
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

        if let Some((prev_arrival, prev_cap_ts)) = self.last_frame_arrival {
            if reassembled.capture_timestamp > prev_cap_ts {
                let arrival_ms = now.duration_since(prev_arrival).as_secs_f64() * 1000.0;
                let cap_ms = (reassembled.capture_timestamp - prev_cap_ts) as f64 / 1000.0;
                let transit_diff = (arrival_ms - cap_ms).abs().min(500.0);
                self.jitter_ms_ema += (transit_diff - self.jitter_ms_ema) / 16.0;
            }
        }
        self.last_frame_arrival = Some((now, reassembled.capture_timestamp));

        self.fps_window.push_back((now, payload.len()));
        self.loss_window.push_back((now, true));
        self.stats.received_frames += 1;
        self.prune_window(now);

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
        let expired = self.reassembler.purge_expired();
        self.stats.dropped_incomplete_frames = self.reassembler.dropped_incomplete_frames;
        if expired > 0 || self.reassembler.dropped_incomplete_frames > self.last_observed_reassembler_drops
        {
            let delta = self
                .reassembler
                .dropped_incomplete_frames
                .saturating_sub(self.last_observed_reassembler_drops)
                .max(expired);
            self.last_observed_reassembler_drops = self.reassembler.dropped_incomplete_frames;
            self.record_window_drop(now, delta);
            let newly_entered = self.enter_waiting_for_idr(now);
            self.prune_window(now);
            if self.should_emit_pli_at(now, newly_entered) {
                return self.maybe_request_keyframe("periodic_fragment_expire");
            }
        }
        self.prune_window(now);

        if !self.waiting_for_idr || self.active_config.is_none() {
            return None;
        }

        // Initial grace right after VideoConfig so in-flight first IDR isn't duplicated.
        if self.last_complete_frame_id == 0
            && self.awaiting_idr_attempts == 0
            && self
                .config_applied_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(450))
        {
            return None;
        }

        if self.should_emit_pli_at(now, false) {
            return self.maybe_request_keyframe("awaiting_idr_timeout");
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
        let pkt_loss = packet_loss_rate.clamp(0.0, 1.0);
        Some(pb::ReceiverReport {
            report_timestamp_us: rd_core::monotonic_us(),
            config_id,
            last_complete_frame_id: self.last_complete_frame_id,
            rx_fps: self.stats.rx_fps,
            render_fps,
            frame_loss_rate: self.stats.frame_loss_rate,
            packet_loss_rate: pkt_loss,
            goodput_kbps: self.stats.goodput_kbps,
            decode_time_ms,
            decode_queue_depth,
            estimated_e2e_ms,
            window_frame_loss_rate: self.stats.frame_loss_rate,
            window_packet_loss_rate: pkt_loss,
            window_frames_received: self.stats.window_frames_received,
            window_frames_dropped: self.stats.window_frames_dropped,
            jitter_ms: self.jitter_ms_ema,
            waiting_for_idr: self.waiting_for_idr,
            stalled_ms: self.stalled_ms(),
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

        // Immediately after first request, backoff (>=1000ms) suppresses duplicate storm
        assert!(rx.tick().is_none());

        // ReceiverReport preserves real packet_loss_rate and new window/stall fields
        let rep = rx
            .maybe_build_receiver_report(30.0, 2.5, 0, 12.0, 0.045)
            .expect("receiver report");
        assert!((rep.packet_loss_rate - 0.045).abs() < 1e-6);
        assert!((rep.window_packet_loss_rate - 0.045).abs() < 1e-6);
        assert!(rep.waiting_for_idr);
    }

    #[test]
    fn waiting_for_idr_suppresses_pframe_pli_storm_and_uses_rtt_backoff() {
        let mut rx = VideoRxPipeline::new(VideoRxConfig {
            keyframe_request_cooldown: Duration::from_millis(10),
            ..Default::default()
        });
        rx.update_network_conditions(400.0, 200, 3_000);
        assert!(rx.reassembler_max_wait() >= Duration::from_millis(250));

        assert!(rx
            .apply_video_config(
                pb::VideoConfig {
                    config_id: 1,
                    codec: "h264".into(),
                    width: 640,
                    height: 360,
                    fps: 10,
                    bitrate_kbps: 200,
                    ..Default::default()
                },
                1,
                "test-dec",
                true,
            )
            .accepted);

        // Deliver initial IDR (#1)
        let idr = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            1,
            1,
            1,
            1_000,
            VIDEO_FLAG_KEYFRAME,
            &[0, 0, 0, 1, 0x65, 0x88],
        )
        .unwrap();
        assert!(rx.on_incoming_packet(&idr, true).frame.is_some());
        assert!(!rx.waiting_for_idr());

        // Gap P-frame (#3 skipped #2) -> emits exactly ONE PLI
        let p3 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            1,
            1,
            3,
            101_000,
            0,
            &[0, 0, 0, 1, 0x41, 0x9a],
        )
        .unwrap();
        let out3 = rx.on_incoming_packet(&p3, false);
        assert!(out3.frame.is_none());
        assert!(out3.request_keyframe.is_some());
        assert!(rx.waiting_for_idr());

        // Flood of subsequent P-frames (#4..#20) while waiting for IDR must NEVER emit PLI!
        rx.last_kf_req_at = Some(Instant::now() - Duration::from_millis(500));
        for fid in 4..20u64 {
            let pf = rd_protocol::VideoFragmenter::encode_single_stream_frame(
                1,
                1,
                fid,
                fid * 100_000,
                0,
                &[0, 0, 0, 1, 0x41, 0x9b],
            )
            .unwrap();
            let out = rx.on_incoming_packet(&pf, false);
            assert!(out.frame.is_none());
            assert!(
                out.request_keyframe.is_none(),
                "must NOT bypass tick() backoff on P-frame #{fid}"
            );
        }
        assert_eq!(rx.stats().keyframe_requests_sent, 1);

        // At 400ms RTT, retry #1 backoff is 3 * 400ms = 1200ms -> 500ms is NOT due yet
        assert!(rx.tick().is_none());

        // After 1250ms elapsed -> tick() fires retry #1
        rx.last_kf_req_at = Some(Instant::now() - Duration::from_millis(1250));
        assert!(rx.tick().is_some());
        assert_eq!(rx.stats().keyframe_requests_sent, 2);

        // Retry #2 backoff escalates to 2400ms -> 1500ms is NOT due yet
        rx.last_kf_req_at = Some(Instant::now() - Duration::from_millis(1500));
        assert!(rx.tick().is_none());
        rx.last_kf_req_at = Some(Instant::now() - Duration::from_millis(2500));
        assert!(rx.tick().is_some());
        assert_eq!(rx.stats().keyframe_requests_sent, 3);
    }

    #[test]
    fn sliding_window_frame_loss_recovers_to_zero_after_clean_period() {
        let mut rx = VideoRxPipeline::new(VideoRxConfig {
            receiver_report_interval: Duration::ZERO,
            ..Default::default()
        });
        assert!(rx
            .apply_video_config(
                pb::VideoConfig {
                    config_id: 1,
                    codec: "h264".into(),
                    width: 640,
                    height: 360,
                    fps: 10,
                    bitrate_kbps: 200,
                    ..Default::default()
                },
                1,
                "test-dec",
                true,
            )
            .accepted);

        // Inject aged-out loss records (3s old) + fresh received frames
        let old = Instant::now() - Duration::from_secs(3);
        rx.loss_window.push_back((old, false));
        rx.loss_window.push_back((old, false));

        let idr = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            1,
            1,
            1,
            1_000,
            VIDEO_FLAG_KEYFRAME,
            &[0, 0, 0, 1, 0x65, 0x88],
        )
        .unwrap();
        assert!(rx.on_incoming_packet(&idr, true).frame.is_some());

        assert_eq!(rx.window_frames_received(), 1);
        assert_eq!(rx.window_frames_dropped(), 0);
        assert_eq!(rx.window_frame_loss_rate(), 0.0);
        assert!(!rx.waiting_for_idr());
        assert_eq!(rx.stalled_ms(), 0);
    }

    #[test]
    fn rx_pipeline_ignores_late_old_pframes_retries_throttled_idr_and_prepends_params_on_recovery_idr() {
        let sps_pps = vec![0, 0, 0, 1, 0x67, 0x64, 0, 0, 0, 1, 0x68, 0xeb];
        let mut rx = VideoRxPipeline::new(VideoRxConfig {
            keyframe_request_cooldown: Duration::from_millis(80),
            ..Default::default()
        });
        assert!(rx
            .apply_video_config(
                pb::VideoConfig {
                    config_id: 3,
                    codec: "h264".into(),
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    bitrate_kbps: 6_000,
                    parameter_sets: sps_pps.clone(),
                    ..Default::default()
                },
                2,
                "d3d11va",
                true,
            )
            .accepted);

        // 1. Initial IDR #1 + P #2 + P #3
        let idr1 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            2,
            3,
            1,
            1_000,
            VIDEO_FLAG_KEYFRAME,
            &[0, 0, 0, 1, 0x65, 0x01],
        )
        .unwrap();
        let out_idr1 = rx.on_incoming_packet(&idr1, true).frame.expect("IDR #1");
        assert!(out_idr1.payload.starts_with(&sps_pps));
        for fid in [2u64, 3] {
            let pf = rd_protocol::VideoFragmenter::encode_single_stream_frame(
                2,
                3,
                fid,
                fid * 16_000,
                0,
                &[0, 0, 0, 1, 0x41, fid as u8],
            )
            .unwrap();
            assert_eq!(rx.on_incoming_packet(&pf, false).frame.unwrap().frame_id, fid);
        }

        // 2. Late/duplicate old P #2 arrives out-of-order: MUST be dropped silently without breaking chain!
        let late_p2 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            2,
            3,
            2,
            32_000,
            0,
            &[0, 0, 0, 1, 0x41, 0x02],
        )
        .unwrap();
        let late_out = rx.on_incoming_packet(&late_p2, false);
        assert!(late_out.frame.is_none(), "late old P-frame must never enter decoder");
        assert!(late_out.request_keyframe.is_none());
        assert!(!rx.waiting_for_idr());

        // Next contiguous P #4 still decodes cleanly!
        let p4 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            2,
            3,
            4,
            64_000,
            0,
            &[0, 0, 0, 1, 0x41, 0x04],
        )
        .unwrap();
        assert_eq!(rx.on_incoming_packet(&p4, false).frame.unwrap().frame_id, 4);

        // 3. First gap (P #6 skipped #5) -> sends PLI #1, then recovers on IDR #7
        let p6 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            2,
            3,
            6,
            96_000,
            0,
            &[0, 0, 0, 1, 0x41, 0x06],
        )
        .unwrap();
        assert!(rx.on_incoming_packet(&p6, false).request_keyframe.is_some());

        let idr7 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            2,
            3,
            7,
            112_000,
            VIDEO_FLAG_KEYFRAME,
            &[0, 0, 0, 1, 0x65, 0x07], // bare IDR slice without inline SPS/PPS
        )
        .unwrap();
        let out_idr7 = rx.on_incoming_packet(&idr7, true).frame.expect("recovery IDR #7");
        assert!(
            out_idr7.payload.starts_with(&sps_pps),
            "mid-session recovery IDR must also receive prepended SPS/PPS"
        );

        // 4. Immediate second gap inside 80ms cooldown (P #9 skipped #8):
        // Initial break is throttled by anti-storm cooldown, BUT guaranteed to retry once cooldown expires!
        let p9 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            2,
            3,
            9,
            144_000,
            0,
            &[0, 0, 0, 1, 0x41, 0x09],
        )
        .unwrap();
        let out9 = rx.on_incoming_packet(&p9, false);
        assert!(out9.frame.is_none());
        assert!(out9.request_keyframe.is_none(), "throttled inside 80ms cooldown");
        assert!(rx.waiting_for_idr());

        std::thread::sleep(Duration::from_millis(90));
        let guaranteed_retry = rx
            .tick()
            .expect("must automatically emit deferred recovery IDR request once cooldown expires");
        assert_eq!(guaranteed_retry.config_id, 3);
    }
}
