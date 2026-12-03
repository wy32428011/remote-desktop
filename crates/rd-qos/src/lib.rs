//! Adaptive bitrate, resolution, FPS, and file-transfer pacing controller (spec Chapter 7).

use rd_core::VideoConfigSettings;
use rd_telemetry::PathKind;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct QosObservation {
    pub rtt_ms: f32,
    pub rtt_baseline_ms: f32,
    pub packet_loss_rate: f32,
    pub frame_loss_rate: f32,
    pub goodput_kbps: f32,
    pub send_queue_age_ms: f32,
    pub decode_queue_depth: u32,
    pub render_fps: f32,
    pub path_kind: PathKind,
    pub encode_ms: f32,
    pub decode_ms: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbrDecision {
    pub target_width: u32,
    pub target_height: u32,
    pub target_fps: u32,
    pub target_bitrate_kbps: u32,
    /// Dynamic bandwidth budget reserved for file transfer (`0` = paused during congestion).
    pub file_transfer_budget_kbps: u32,
    pub request_keyframe: bool,
    pub flush_stale_frames: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QualityTier {
    width: u32,
    height: u32,
    fps: u32,
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
}

const TIERS: &[QualityTier] = &[
    QualityTier {
        width: 960,
        height: 540,
        fps: 15,
        min_bitrate_kbps: 400,
        max_bitrate_kbps: 1200,
    },
    QualityTier {
        width: 1280,
        height: 720,
        fps: 30,
        min_bitrate_kbps: 1000,
        max_bitrate_kbps: 3500,
    },
    QualityTier {
        width: 1920,
        height: 1080,
        fps: 30,
        min_bitrate_kbps: 2500,
        max_bitrate_kbps: 7000,
    },
    QualityTier {
        width: 1920,
        height: 1080,
        fps: 60,
        min_bitrate_kbps: 5000,
        max_bitrate_kbps: 15000,
    },
    QualityTier {
        width: 2560,
        height: 1440,
        fps: 60,
        min_bitrate_kbps: 10000,
        max_bitrate_kbps: 25000,
    },
    QualityTier {
        width: 3840,
        height: 2160,
        fps: 60,
        min_bitrate_kbps: 20000,
        max_bitrate_kbps: 50000,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UserVideoOverride {
    target_width: u32,
    target_height: u32,
    target_fps: u32,
    target_bitrate_kbps: u32,
    /// Current dynamic scale divisor in percent (100 = full user resolution, 75 or 50 under congestion).
    scale_pct: u32,
    current_fps: u32,
}

pub struct AbrController {
    cfg: VideoConfigSettings,
    cap_width: u32,
    cap_height: u32,
    cap_fps: u32,
    current_tier: usize,
    current_bitrate_kbps: u32,
    current_path: PathKind,
    user_override: Option<UserVideoOverride>,
    stable_since: Option<Instant>,
    last_tier_change: Instant,
    last_eval: Instant,
}

impl AbrController {
    pub fn new(
        cfg: VideoConfigSettings,
        negotiated_max_width: u32,
        negotiated_max_height: u32,
        negotiated_max_fps: u32,
        initial_path: PathKind,
    ) -> Self {
        let cap_w = cfg.width.min(negotiated_max_width).max(320);
        let cap_h = cfg.height.min(negotiated_max_height).max(240);
        let cap_fps = cfg.fps.min(negotiated_max_fps).max(15);

        let (init_w, init_h, init_fps, init_kbps) = if initial_path == PathKind::Relay {
            (
                cfg.relay_profile.initial_width.min(cap_w),
                cfg.relay_profile.initial_height.min(cap_h),
                cfg.relay_profile.initial_fps.min(cap_fps),
                cfg.relay_profile.initial_bitrate_kbps,
            )
        } else {
            // Spec section 7.3: Direct probing starts at 1080p30 / 4 Mbps and ramps up when stable
            (
                1920u32.min(cap_w),
                1080u32.min(cap_h),
                cfg.initial_fps.min(cap_fps),
                cfg.initial_bitrate_kbps,
            )
        };

        let tier_idx = Self::find_tier_index(init_w, init_h, init_fps, cap_w, cap_h, cap_fps);
        let now = Instant::now();
        Self {
            cfg,
            cap_width: cap_w,
            cap_height: cap_h,
            cap_fps,
            current_tier: tier_idx,
            current_bitrate_kbps: init_kbps.max(400),
            current_path: initial_path,
            user_override: None,
            stable_since: Some(now),
            last_tier_change: now,
            last_eval: now,
        }
    }

    /// Applies independent user-selected resolution, frame rate, bitrate (quality), and ABR toggle.
    ///
    /// Unlike the legacy coupled tier table, this honors arbitrary combinations such as
    /// `2560x1440 @ 30fps / 22 Mbps` (crisp office text) or `1920x1080 @ 120fps / 18 Mbps`.
    /// When `adaptive == false`, ABR will never overwrite the user's resolution, FPS, or bitrate.
    pub fn apply_user_override(
        &mut self,
        target_width: u32,
        target_height: u32,
        target_fps: u32,
        target_bitrate_kbps: u32,
        adaptive: bool,
    ) -> AbrDecision {
        let now = Instant::now();
        let w = (target_width.clamp(320, 3840) & !1).max(64);
        let h = (target_height.clamp(240, 2160) & !1).max(64);
        let fps = target_fps.clamp(15, 240);
        let br = target_bitrate_kbps.clamp(400, 100_000);

        self.cap_width = w;
        self.cap_height = h;
        self.cap_fps = fps;
        self.cfg.max_bitrate_kbps = br;
        self.cfg.adaptive_bitrate = adaptive;

        let effective_br = if adaptive && self.current_path == PathKind::Relay {
            br.min(self.cfg.relay_profile.max_bitrate_kbps.max(2500))
        } else {
            br
        };

        self.current_bitrate_kbps = effective_br;
        self.current_tier = Self::find_tier_index(w, h, fps, w, h, fps);
        self.user_override = Some(UserVideoOverride {
            target_width: w,
            target_height: h,
            target_fps: fps,
            target_bitrate_kbps: br,
            scale_pct: 100,
            current_fps: fps,
        });
        self.stable_since = Some(now);
        self.last_tier_change = now;
        self.last_eval = now;

        let mut dec = self.current_decision(if adaptive {
            "应用用户独立分辨率/画质/帧频设置（开启自适应降码保护）"
        } else {
            "锁定用户独立分辨率/画质/帧频设置（已关闭自适应降码）"
        });
        dec.request_keyframe = true;
        dec
    }

    fn scaled_override_dims(ov: UserVideoOverride) -> (u32, u32) {
        if ov.scale_pct >= 100 {
            return (ov.target_width, ov.target_height);
        }
        let w = (((ov.target_width as u64 * ov.scale_pct as u64) / 100) as u32 & !1).max(640).min(ov.target_width);
        let h = (((ov.target_height as u64 * ov.scale_pct as u64) / 100) as u32 & !1).max(360).min(ov.target_height);
        (w, h)
    }

    fn min_bitrate_for_dims(w: u32, h: u32, fps: u32) -> u32 {
        let pixels = (w as f64) * (h as f64);
        let area = (pixels / (1920.0 * 1080.0)).max(0.25);
        let fps_f = (fps as f64 / 30.0).clamp(0.5, 3.0);
        // Roughly 2.2 Mbps floor for 1080p30 before downscaling resolution so text stays readable
        ((2200.0 * area.powf(0.75) * fps_f.powf(0.45)).round() as u32).clamp(500, 12_000)
    }

    fn find_tier_index(w: u32, h: u32, fps: u32, cap_w: u32, cap_h: u32, cap_fps: u32) -> usize {
        let mut best = 0usize;
        for (i, t) in TIERS.iter().enumerate() {
            if t.width <= cap_w
                && t.height <= cap_h
                && t.fps <= cap_fps
                && t.width <= w
                && t.height <= h
                && t.fps <= fps
            {
                best = i;
            }
        }
        best
    }

    fn max_allowed_tier(&self) -> usize {
        let mut max_idx = 0usize;
        for (i, t) in TIERS.iter().enumerate() {
            if t.width <= self.cap_width && t.height <= self.cap_height && t.fps <= self.cap_fps {
                max_idx = i;
            }
        }
        max_idx
    }

    fn max_bitrate_for_path(&self, path: PathKind) -> u32 {
        if path == PathKind::Relay {
            self.cfg
                .relay_profile
                .max_bitrate_kbps
                .min(self.cfg.max_bitrate_kbps)
        } else {
            self.cfg.max_bitrate_kbps
        }
    }

    pub fn current_decision(&self, reason: impl Into<String>) -> AbrDecision {
        let (w, h, fps) = if let Some(ov) = self.user_override {
            let (sw, sh) = Self::scaled_override_dims(ov);
            (sw, sh, ov.current_fps)
        } else {
            let tier = TIERS[self.current_tier];
            (
                tier.width.min(self.cap_width),
                tier.height.min(self.cap_height),
                tier.fps.min(self.cap_fps),
            )
        };
        AbrDecision {
            target_width: w,
            target_height: h,
            target_fps: fps,
            target_bitrate_kbps: self.current_bitrate_kbps,
            file_transfer_budget_kbps: self.current_bitrate_kbps / 4,
            request_keyframe: false,
            flush_stale_frames: false,
            reason: reason.into(),
        }
    }

    /// Evaluates path change immediately (spec section 7.4).
    pub fn on_path_changed(&mut self, new_path: PathKind) -> Option<AbrDecision> {
        if new_path == self.current_path {
            return None;
        }
        let was_direct = self.current_path.is_direct();
        self.current_path = new_path;
        self.stable_since = Some(Instant::now());

        if was_direct && new_path == PathKind::Relay {
            // If user explicitly locked ABR off, only pause file transfer and flush stale frames.
            if !self.cfg.adaptive_bitrate {
                let mut dec = self.current_decision("路径切换为 Relay（已锁定画质参数）：暂停文件传输并清理积压帧");
                dec.file_transfer_budget_kbps = 0;
                dec.flush_stale_frames = true;
                return Some(dec);
            }
            // Spec 7.4: Direct -> Relay: immediately cap rate, flush stale frames, step down if needed
            let relay_cap = self.max_bitrate_for_path(PathKind::Relay);
            self.current_bitrate_kbps = self
                .current_bitrate_kbps
                .min(self.cfg.relay_profile.initial_bitrate_kbps.max(1500))
                .min(relay_cap);
            let tier_changed = if let Some(ov) = &mut self.user_override {
                let prev = (ov.scale_pct, ov.current_fps);
                if ov.target_width > 1280 {
                    ov.scale_pct = 75;
                }
                ov.current_fps = ov.current_fps.min(30);
                let changed = (ov.scale_pct, ov.current_fps) != prev;
                if changed {
                    self.last_tier_change = Instant::now();
                }
                changed
            } else {
                let relay_tier = Self::find_tier_index(
                    self.cfg.relay_profile.initial_width,
                    self.cfg.relay_profile.initial_height,
                    self.cfg.relay_profile.initial_fps,
                    self.cap_width,
                    self.cap_height,
                    self.cap_fps,
                );
                let changed = relay_tier < self.current_tier;
                if changed {
                    self.current_tier = relay_tier;
                    self.last_tier_change = Instant::now();
                }
                changed
            };
            let mut dec = self.current_decision("路径切换为 Relay：立即限速并清理积压帧");
            dec.file_transfer_budget_kbps = 0;
            dec.flush_stale_frames = true;
            dec.request_keyframe = tier_changed;
            return Some(dec);
        }

        if !was_direct && new_path.is_direct() {
            // Spec 7.4: Relay -> Direct: do NOT jump to max bitrate immediately; ramp up gradually
            let mut dec = self.current_decision("恢复 P2P 直连：重置稳定窗口后逐步提升码率");
            dec.file_transfer_budget_kbps = self.current_bitrate_kbps / 4;
            return Some(dec);
        }

        None
    }

    /// Evaluates network & codec observation (intended every ~500ms, or injected `now` for deterministic tests).
    pub fn evaluate_at(&mut self, obs: &QosObservation, now: Instant) -> Option<AbrDecision> {
        if let Some(path_dec) = self.on_path_changed(obs.path_kind) {
            self.last_eval = now;
            return Some(path_dec);
        }
        if now.duration_since(self.last_eval) < Duration::from_millis(450) {
            return None;
        }
        self.last_eval = now;

        if !self.cfg.adaptive_bitrate {
            return None;
        }

        let rtt_growth = (obs.rtt_ms - obs.rtt_baseline_ms).max(0.0);
        let congested = obs.send_queue_age_ms > 35.0
            || obs.frame_loss_rate > 0.03
            || obs.packet_loss_rate > 0.03
            || rtt_growth > 30.0
            || obs.decode_queue_depth >= 3;

        if congested {
            self.stable_since = None;
            let prev_bitrate = self.current_bitrate_kbps;
            self.current_bitrate_kbps = ((self.current_bitrate_kbps as f32 * 0.75) as u32).max(400);

            let mut tier_changed = false;
            if let Some(ov) = &mut self.user_override {
                let (cur_w, cur_h) = Self::scaled_override_dims(*ov);
                let floor_br = Self::min_bitrate_for_dims(cur_w, cur_h, ov.current_fps);
                if (self.cfg.adaptive_resolution || self.cfg.adaptive_fps)
                    && self.current_bitrate_kbps < floor_br
                    && now.duration_since(self.last_tier_change) >= Duration::from_secs(2)
                {
                    if self.cfg.adaptive_fps && ov.current_fps > 30 {
                        ov.current_fps = (ov.current_fps / 2).max(30);
                        self.last_tier_change = now;
                        tier_changed = true;
                    } else if self.cfg.adaptive_resolution && ov.scale_pct > 50 {
                        ov.scale_pct = if ov.scale_pct > 75 { 75 } else { 50 };
                        self.last_tier_change = now;
                        tier_changed = true;
                    } else if self.cfg.adaptive_fps && ov.current_fps > 15 {
                        ov.current_fps = 15;
                        self.last_tier_change = now;
                        tier_changed = true;
                    }
                }
            } else {
                let tier = TIERS[self.current_tier];
                if (self.cfg.adaptive_resolution || self.cfg.adaptive_fps)
                    && self.current_bitrate_kbps < tier.min_bitrate_kbps
                    && self.current_tier > 0
                    && now.duration_since(self.last_tier_change) >= Duration::from_secs(2)
                {
                    self.current_tier -= 1;
                    self.last_tier_change = now;
                    tier_changed = true;
                }
            }

            if self.current_bitrate_kbps != prev_bitrate || tier_changed {
                let mut dec = self.current_decision("检测到网络拥堵或排队积压：快速降码率并限制文件传输");
                dec.file_transfer_budget_kbps = 0; // Pause/throttle file transfer
                dec.request_keyframe = tier_changed;
                return Some(dec);
            }
            return None;
        }

        // Healthy window check: 5s continuous stability with codec & queue headroom
        let pipeline_healthy =
            obs.encode_ms <= 12.0 && obs.decode_ms <= 12.0 && obs.send_queue_age_ms < 15.0;
        if !pipeline_healthy {
            self.stable_since = None;
            return None;
        }

        let stable_start = *self.stable_since.get_or_insert(now);
        if now.duration_since(stable_start) < Duration::from_secs(5) {
            return None;
        }

        // Reset stability timer immediately after stepping up so we don't increase every 500ms tick
        self.stable_since = Some(now);
        let path_max = self.max_bitrate_for_path(obs.path_kind);
        let next_bitrate = ((self.current_bitrate_kbps as f32 * 1.10).round() as u32)
            .min(path_max)
            .max(self.current_bitrate_kbps + 100)
            .min(path_max);

        let mut tier_changed = false;
        if let Some(ov) = &mut self.user_override {
            if (self.cfg.adaptive_resolution || self.cfg.adaptive_fps)
                && now.duration_since(self.last_tier_change) >= Duration::from_secs(4)
            {
                if ov.scale_pct < 100 {
                    let next_pct = if ov.scale_pct < 75 { 75 } else { 100 };
                    let mut probe = *ov;
                    probe.scale_pct = next_pct;
                    let (pw, ph) = Self::scaled_override_dims(probe);
                    let need_br = (Self::min_bitrate_for_dims(pw, ph, ov.current_fps) * 115) / 100;
                    if next_bitrate >= need_br {
                        ov.scale_pct = next_pct;
                        self.last_tier_change = now;
                        tier_changed = true;
                    }
                } else if ov.current_fps < ov.target_fps {
                    let next_fps = (ov.current_fps * 2).min(ov.target_fps);
                    let (pw, ph) = Self::scaled_override_dims(*ov);
                    let need_br = (Self::min_bitrate_for_dims(pw, ph, next_fps) * 115) / 100;
                    if next_bitrate >= need_br {
                        ov.current_fps = next_fps;
                        self.last_tier_change = now;
                        tier_changed = true;
                    }
                }
            }
        } else {
            let max_tier = self.max_allowed_tier();
            if (self.cfg.adaptive_resolution || self.cfg.adaptive_fps)
                && self.current_tier < max_tier
                && now.duration_since(self.last_tier_change) >= Duration::from_secs(4)
            {
                let next_tier = TIERS[self.current_tier + 1];
                // Hysteresis: require bitrate headroom >= 115% of next tier's minimum
                if next_bitrate >= (next_tier.min_bitrate_kbps * 115) / 100 {
                    self.current_tier += 1;
                    self.last_tier_change = now;
                    tier_changed = true;
                }
            }
        }

        if next_bitrate > self.current_bitrate_kbps || tier_changed {
            self.current_bitrate_kbps = next_bitrate;
            let mut dec = self.current_decision("链路连续 5s 稳定：温和提升码率档位");
            dec.file_transfer_budget_kbps = (self.current_bitrate_kbps / 3).max(512);
            dec.request_keyframe = tier_changed;
            return Some(dec);
        }

        None
    }

    /// Fast downshift when host-side keyframe (IDR) short-stream transmission fails or times out
    /// (for example peer `STOP_SENDING(2)` on a constrained/congested link before any ReceiverReport arrives).
    pub fn on_idr_send_failure(&mut self, now: Instant) -> Option<AbrDecision> {
        if !self.cfg.adaptive_bitrate {
            return None;
        }
        // Avoid over-reacting to clustered retries within 1.2s, unless we are still above 2 Mbps
        if now.duration_since(self.last_eval) < Duration::from_millis(1200)
            && self.current_bitrate_kbps <= 2000
        {
            return None;
        }
        self.last_eval = now;
        self.stable_since = None;

        let prev_bitrate = self.current_bitrate_kbps;
        let prev_tier = self.current_tier;
        // Cut bitrate aggressively by 40% (floor 400 kbps) so the next IDR shrinks quickly
        self.current_bitrate_kbps = ((self.current_bitrate_kbps as f32 * 0.60) as u32).max(400);

        let mut ov_changed = false;
        if let Some(ov) = &mut self.user_override {
            if self.cfg.adaptive_resolution && ov.scale_pct > 75 {
                ov.scale_pct = 75;
                ov_changed = true;
                self.last_tier_change = now;
            } else if self.cfg.adaptive_fps && ov.current_fps > 30 {
                ov.current_fps = 30;
                ov_changed = true;
                self.last_tier_change = now;
            } else if self.cfg.adaptive_resolution && ov.scale_pct > 50 {
                ov.scale_pct = 50;
                ov_changed = true;
                self.last_tier_change = now;
            }
        } else if self.cfg.adaptive_resolution || self.cfg.adaptive_fps {
            // Immediately drop down to at most 720p30 (tier 1) or one tier lower when IDR cannot finish in time
            if self.current_tier > 1 {
                self.current_tier = 1;
                self.last_tier_change = now;
            } else if self.current_tier > 0
                && self.current_bitrate_kbps < TIERS[self.current_tier].min_bitrate_kbps
            {
                self.current_tier -= 1;
                self.last_tier_change = now;
            }
        }

        if self.current_bitrate_kbps != prev_bitrate || self.current_tier != prev_tier || ov_changed {
            let mut dec = self.current_decision("关键帧发送超时或被对端中断：立即下探分辨率与码率以快速出图");
            dec.file_transfer_budget_kbps = 0;
            dec.flush_stale_frames = true;
            dec.request_keyframe = true;
            return Some(dec);
        }
        None
    }

    pub fn evaluate(&mut self, obs: &QosObservation) -> Option<AbrDecision> {
        self.evaluate_at(obs, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy_obs(path: PathKind) -> QosObservation {
        QosObservation {
            rtt_ms: 8.0,
            rtt_baseline_ms: 8.0,
            packet_loss_rate: 0.0,
            frame_loss_rate: 0.0,
            goodput_kbps: 20_000.0,
            send_queue_age_ms: 2.0,
            decode_queue_depth: 0,
            render_fps: 60.0,
            path_kind: path,
            encode_ms: 3.5,
            decode_ms: 2.2,
        }
    }

    #[test]
    fn abr_cuts_on_congestion_ramps_after_5s_and_reacts_to_relay_switch() {
        let cfg = VideoConfigSettings {
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 4000,
            max_bitrate_kbps: 15000,
            ..Default::default()
        };

        let mut abr = AbrController::new(cfg, 1920, 1080, 60, PathKind::LanDirect);
        let t0 = Instant::now();
        let init = abr.current_decision("init");
        assert_eq!(init.target_bitrate_kbps, 4000);
        assert_eq!(init.target_width, 1920);
        assert_eq!(init.target_fps, 30);

        // Congestion cuts bitrate by 25% and pauses file transfer
        let mut bad = healthy_obs(PathKind::LanDirect);
        bad.frame_loss_rate = 0.08;
        let cut = abr.evaluate_at(&bad, t0 + Duration::from_millis(500)).unwrap();
        assert_eq!(cut.target_bitrate_kbps, 3000);
        assert_eq!(cut.file_transfer_budget_kbps, 0);

        // Must stay stable for 5s before ramping up by 10%
        let good = healthy_obs(PathKind::LanDirect);
        assert!(abr.evaluate_at(&good, t0 + Duration::from_secs(2)).is_none());
        let _start_stable = abr.evaluate_at(&good, t0 + Duration::from_secs(3));
        let ramp = abr.evaluate_at(&good, t0 + Duration::from_secs(8)).unwrap();
        assert_eq!(ramp.target_bitrate_kbps, 3300);
        // Immediate next 500ms tick must NOT ramp again because stability window reset
        assert!(abr
            .evaluate_at(&good, t0 + Duration::from_millis(8500))
            .is_none());

        // Switching Direct -> Relay immediately throttles & flushes stale frames
        let relay_obs = healthy_obs(PathKind::Relay);
        let relay_dec = abr.evaluate_at(&relay_obs, t0 + Duration::from_secs(9)).unwrap();
        assert!(relay_dec.flush_stale_frames);
        assert_eq!(relay_dec.target_width, 1280);
        assert!(relay_dec.target_bitrate_kbps <= 1500);
    }

    #[test]
    fn abr_fast_downshifts_on_idr_send_failure() {
        let cfg = VideoConfigSettings {
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 4000,
            max_bitrate_kbps: 15000,
            ..Default::default()
        };
        let mut abr = AbrController::new(cfg, 1920, 1080, 60, PathKind::Ipv4Direct);
        let t0 = Instant::now();
        let dec1 = abr
            .on_idr_send_failure(t0 + Duration::from_millis(500))
            .expect("first IDR failure must downshift");
        assert!(dec1.target_bitrate_kbps <= 2400);
        assert_eq!(dec1.target_width, 1280);
        assert_eq!(dec1.target_fps, 30);
        assert_eq!(dec1.file_transfer_budget_kbps, 0);
        assert!(dec1.request_keyframe);
    }

    #[test]
    fn abr_user_override_respects_independent_dimensions_and_lock() {
        let cfg = VideoConfigSettings::default();
        let mut abr = AbrController::new(cfg, 2560, 1440, 60, PathKind::LanDirect);
        // Independent combination: 2560x1440 @ 30fps, Crisp 22 Mbps, ABR locked OFF
        let locked = abr.apply_user_override(2560, 1440, 30, 22_000, false);
        assert_eq!(locked.target_width, 2560);
        assert_eq!(locked.target_height, 1440);
        assert_eq!(locked.target_fps, 30);
        assert_eq!(locked.target_bitrate_kbps, 22_000);

        let mut bad = healthy_obs(PathKind::LanDirect);
        bad.frame_loss_rate = 0.12;
        let t0 = Instant::now();
        assert!(
            abr.evaluate_at(&bad, t0 + Duration::from_secs(2)).is_none(),
            "when adaptive=false, ABR must never overwrite user's locked resolution/FPS/bitrate"
        );
        assert!(
            abr.on_idr_send_failure(t0 + Duration::from_secs(4)).is_none(),
            "when adaptive=false, IDR failure must not overwrite locked settings"
        );

        // Re-enable adaptive with independent 2K@30fps target
        let adaptive_dec = abr.apply_user_override(2560, 1440, 30, 18_000, true);
        assert_eq!(adaptive_dec.target_width, 2560);
        assert_eq!(adaptive_dec.target_fps, 30);
        assert_eq!(adaptive_dec.target_bitrate_kbps, 18_000);

        // Congestion reduces bitrate first while keeping user's resolution until below floor
        let cut = abr
            .evaluate_at(&bad, t0 + Duration::from_secs(6))
            .expect("adaptive mode should react to congestion");
        assert!(cut.target_bitrate_kbps < 18_000);
        assert_eq!(cut.target_width, 2560);
        assert_eq!(cut.target_fps, 30);
    }
}
