//! Adaptive bitrate, resolution, FPS, audio yield, and file-transfer pacing controller (spec Chapter 7).

use rd_core::{
    DegradationPolicy, VideoConfigSettings, MAX_VIDEO_BITRATE_KBPS, MAX_VIDEO_FPS,
    MIN_VIDEO_BITRATE_KBPS, MIN_VIDEO_FPS,
};
use rd_telemetry::PathKind;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const NORMAL_EVAL_INTERVAL: Duration = Duration::from_millis(450);
const EMERGENCY_BRAKE_MIN_INTERVAL: Duration = Duration::from_millis(150);
const STEADY_RAMP_STABLE_WINDOW: Duration = Duration::from_secs(5);
const DIRECT_RECOVERY_STABLE_WINDOW: Duration = Duration::from_millis(1800);

#[derive(Debug, Clone, Default)]
pub struct QosObservation {
    pub rtt_ms: f32,
    pub rtt_baseline_ms: f32,
    /// Windowed selected-path TX packet loss rate (0.0..=1.0).
    pub packet_loss_rate: f32,
    /// Windowed video frame loss rate (0.0..=1.0).
    pub frame_loss_rate: f32,
    pub goodput_kbps: f32,
    pub send_queue_age_ms: f32,
    pub decode_queue_depth: u32,
    pub render_fps: f32,
    pub path_kind: PathKind,
    pub encode_ms: f32,
    pub decode_ms: f32,
    /// Optional transport congestion controller / cwnd-based sustainable bandwidth estimate (kbps).
    pub bandwidth_estimate_kbps: Option<f32>,
    /// Number of QUIC congestion events observed since the previous window.
    pub congestion_events_delta: u64,
    /// Whether the receiver is currently stalled waiting for a recovery IDR keyframe.
    pub waiting_for_idr: bool,
    /// How long the receiver has gone without rendering a new frame while expecting video (ms).
    pub stalled_ms: u32,
    /// Receiver-observed inter-arrival jitter (ms).
    pub jitter_ms: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbrDecision {
    pub target_width: u32,
    pub target_height: u32,
    pub target_fps: u32,
    pub target_bitrate_kbps: u32,
    /// Dynamic bandwidth budget reserved for file transfer (`0` = paused during congestion or narrow links).
    pub file_transfer_budget_kbps: u32,
    pub request_keyframe: bool,
    pub flush_stale_frames: bool,
    /// True when the link is degraded (congested, stepped down below target, or on constrained Relay).
    #[serde(default)]
    pub degraded: bool,
    /// True when operating in ultra-low-bandwidth protection (`<= 500 kbps` or `ControlFirst` low rate).
    #[serde(default)]
    pub low_bandwidth_mode: bool,
    /// True when static still-frame high-bitrate refinement MUST be disabled to prevent congestion spikes.
    #[serde(default)]
    pub disable_still_refine: bool,
    /// Recommended Opus audio bitrate in kbps (`0` when `audio_paused == true`).
    #[serde(default = "default_audio_bitrate_kbps")]
    pub audio_bitrate_kbps: u32,
    /// True when ABR auto-pauses audio to preserve control & minimal video usability (`< 200 kbps` / severe floor congestion).
    #[serde(default)]
    pub audio_paused: bool,
    /// True when Opus should switch to mono + VoIP/DTX (`< 450 kbps`).
    #[serde(default)]
    pub audio_mono: bool,
    /// True when clipboard background transfers should be throttled/chunked conservatively.
    #[serde(default)]
    pub clipboard_throttled: bool,
    /// Maximum UDP/QUIC datagram fragments allowed per P-frame before switching to bounded short stream.
    #[serde(default = "default_max_datagram_frags")]
    pub max_datagram_frags_per_pframe: u16,
    pub reason: String,
}

fn default_audio_bitrate_kbps() -> u32 {
    64
}

fn default_max_datagram_frags() -> u16 {
    24
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QualityTier {
    width: u32,
    height: u32,
    fps: u32,
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
}

/// Ordered quality tiers spanning ultra-low survival links (80 kbps @ 360p5) up to 4K60 (50 Mbps).
const TIERS: &[QualityTier] = &[
    // Ultra-low bandwidth survival tiers (control-first usability under 100-450 kbps)
    QualityTier {
        width: 640,
        height: 360,
        fps: 5,
        min_bitrate_kbps: 80,
        max_bitrate_kbps: 160,
    },
    QualityTier {
        width: 640,
        height: 360,
        fps: 10,
        min_bitrate_kbps: 150,
        max_bitrate_kbps: 300,
    },
    QualityTier {
        width: 854,
        height: 480,
        fps: 12,
        min_bitrate_kbps: 250,
        max_bitrate_kbps: 450,
    },
    // Standard -> 4K tiers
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

const TIER_720P30_IDX: usize = 4;

/// Dynamic percentage scale ladder allowing even 4K (`3840x2160`) to downscale cleanly all the way to `640x360`.
const OVERRIDE_SCALE_LADDER: &[u32] = &[100, 75, 50, 34, 25, 16];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UserVideoOverride {
    target_width: u32,
    target_height: u32,
    target_fps: u32,
    target_bitrate_kbps: u32,
    /// Index into `OVERRIDE_SCALE_LADDER` (`0` = 100%, up to `5` = 16% / `640x360` floor).
    scale_idx: usize,
    current_fps: u32,
    policy: DegradationPolicy,
    min_bitrate_kbps: u32,
    min_fps: u32,
}

pub struct AbrController {
    cfg: VideoConfigSettings,
    cap_width: u32,
    cap_height: u32,
    cap_fps: u32,
    current_tier: usize,
    current_bitrate_kbps: u32,
    current_path: PathKind,
    policy: DegradationPolicy,
    min_bitrate_kbps: u32,
    min_fps: u32,
    in_congestion: bool,
    last_loss_rate: f32,
    user_override: Option<UserVideoOverride>,
    stable_since: Option<Instant>,
    last_tier_change: Instant,
    last_eval: Instant,
    /// Guided fast-probe steps remaining immediately after a `Relay -> Direct` upgrade.
    post_direct_recovery_steps: u8,
    /// Soft-starts background file transfer at 50% budget on the very first recovery step after congestion.
    file_soft_start_active: bool,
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
        let cap_fps = cfg.fps.min(negotiated_max_fps).max(MIN_VIDEO_FPS);
        let policy = cfg.degradation_policy;

        let (init_w, init_h, init_fps, init_kbps) = if initial_path == PathKind::Relay {
            (
                cfg.relay_profile.initial_width.min(cap_w),
                cfg.relay_profile.initial_height.min(cap_h),
                cfg.relay_profile.initial_fps.min(cap_fps),
                cfg.relay_profile.initial_bitrate_kbps,
            )
        } else {
            // Spec section 7.3: Direct probing starts at <=1080p initial profile and ramps up when stable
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
            current_bitrate_kbps: init_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS),
            current_path: initial_path,
            policy,
            min_bitrate_kbps: MIN_VIDEO_BITRATE_KBPS,
            min_fps: MIN_VIDEO_FPS,
            in_congestion: false,
            last_loss_rate: 0.0,
            user_override: None,
            stable_since: Some(now),
            last_tier_change: now,
            last_eval: now,
            post_direct_recovery_steps: 0,
            file_soft_start_active: false,
        }
    }

    /// Applies independent user-selected resolution, frame rate, bitrate (quality), and ABR toggle.
    ///
    /// When `adaptive == false`, ABR will never overwrite the user's resolution, FPS, or bitrate,
    /// while still yielding background file transfer and audio under severe congestion.
    pub fn apply_user_override(
        &mut self,
        target_width: u32,
        target_height: u32,
        target_fps: u32,
        target_bitrate_kbps: u32,
        adaptive: bool,
    ) -> AbrDecision {
        self.apply_user_override_with_policy(
            target_width,
            target_height,
            target_fps,
            target_bitrate_kbps,
            adaptive,
            self.policy,
            None,
            None,
        )
    }

    /// Applies independent user video settings along with explicit degradation policy and optional floors.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_user_override_with_policy(
        &mut self,
        target_width: u32,
        target_height: u32,
        target_fps: u32,
        target_bitrate_kbps: u32,
        adaptive: bool,
        policy: DegradationPolicy,
        min_bitrate_kbps: Option<u32>,
        min_fps: Option<u32>,
    ) -> AbrDecision {
        let now = Instant::now();
        let w = (target_width.clamp(320, 3840) & !1).max(64);
        let h = (target_height.clamp(240, 2160) & !1).max(64);
        let fps = target_fps.clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS);
        let br = target_bitrate_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
        let eff_min_br = min_bitrate_kbps
            .unwrap_or(MIN_VIDEO_BITRATE_KBPS)
            .clamp(MIN_VIDEO_BITRATE_KBPS, br);
        let eff_min_fps = min_fps
            .unwrap_or(MIN_VIDEO_FPS)
            .clamp(MIN_VIDEO_FPS, fps);

        self.cap_width = w;
        self.cap_height = h;
        self.cap_fps = fps;
        self.cfg.max_bitrate_kbps = br;
        self.cfg.adaptive_bitrate = adaptive;
        self.cfg.degradation_policy = policy;
        self.policy = policy;
        self.min_bitrate_kbps = eff_min_br;
        self.min_fps = eff_min_fps;

        // Honor configured Relay max_bitrate_kbps without artificially raising it to 2500 kbps!
        let effective_br = if adaptive && self.current_path == PathKind::Relay {
            br.min(self.cfg.relay_profile.max_bitrate_kbps.max(eff_min_br))
        } else {
            br
        };

        self.current_bitrate_kbps = effective_br;
        self.current_tier = Self::find_tier_index(w, h, fps, w, h, fps);
        self.in_congestion = false;
        self.post_direct_recovery_steps = 0;
        self.file_soft_start_active = false;
        self.user_override = Some(UserVideoOverride {
            target_width: w,
            target_height: h,
            target_fps: fps,
            target_bitrate_kbps: br,
            scale_idx: 0,
            current_fps: fps,
            policy,
            min_bitrate_kbps: eff_min_br,
            min_fps: eff_min_fps,
        });
        if adaptive && self.current_path == PathKind::Relay {
            let _ = self.step_down_override_for_bitrate(now, true);
        }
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
        let pct = OVERRIDE_SCALE_LADDER
            .get(ov.scale_idx)
            .copied()
            .unwrap_or(16);
        if pct >= 100 {
            return (ov.target_width, ov.target_height);
        }
        let min_w = ov.target_width.min(640);
        let min_h = ov.target_height.min(360);
        let w = ((((ov.target_width as u64 * pct as u64) / 100) as u32) & !1)
            .max(min_w)
            .min(ov.target_width);
        let h = ((((ov.target_height as u64 * pct as u64) / 100) as u32) & !1)
            .max(min_h)
            .min(ov.target_height);
        (w, h)
    }

    fn can_scale_down_override(ov: UserVideoOverride) -> bool {
        let cur = Self::scaled_override_dims(ov);
        let mut probe = ov;
        for next_idx in (ov.scale_idx + 1)..OVERRIDE_SCALE_LADDER.len() {
            probe.scale_idx = next_idx;
            if Self::scaled_override_dims(probe) != cur {
                return true;
            }
        }
        false
    }

    fn step_down_override_scale(ov: &mut UserVideoOverride) -> bool {
        let cur = Self::scaled_override_dims(*ov);
        for next_idx in (ov.scale_idx + 1)..OVERRIDE_SCALE_LADDER.len() {
            let mut probe = *ov;
            probe.scale_idx = next_idx;
            if Self::scaled_override_dims(probe) != cur {
                ov.scale_idx = next_idx;
                return true;
            }
        }
        false
    }

    fn step_up_override_scale(ov: UserVideoOverride) -> Option<usize> {
        if ov.scale_idx == 0 {
            return None;
        }
        let cur = Self::scaled_override_dims(ov);
        for prev_idx in (0..ov.scale_idx).rev() {
            let mut probe = ov;
            probe.scale_idx = prev_idx;
            if Self::scaled_override_dims(probe) != cur {
                return Some(prev_idx);
            }
        }
        None
    }

    fn step_down_fps(current_fps: u32, min_fps: u32) -> Option<u32> {
        let floor = min_fps.max(MIN_VIDEO_FPS);
        if current_fps <= floor {
            return None;
        }
        let next = if current_fps > 60 {
            (current_fps / 2).max(60)
        } else if current_fps > 30 {
            30
        } else if current_fps > 15 {
            15
        } else if current_fps > 10 {
            10
        } else {
            floor
        }
        .max(floor);
        (next < current_fps).then_some(next)
    }

    fn step_up_fps(current_fps: u32, target_fps: u32) -> Option<u32> {
        if current_fps >= target_fps {
            return None;
        }
        let next = if current_fps < 10 {
            10
        } else if current_fps < 15 {
            15
        } else if current_fps < 30 {
            30
        } else {
            (current_fps * 2).min(target_fps)
        }
        .min(target_fps);
        (next > current_fps).then_some(next)
    }

    fn min_bitrate_for_dims(w: u32, h: u32, fps: u32) -> u32 {
        let pixels = (w as f64) * (h as f64);
        let area = (pixels / (1920.0 * 1080.0)).max(0.08);
        let fps_f = (fps as f64 / 30.0).clamp(0.16, 3.0);
        // Smooth perceptual curve: ~2000 kbps for 1080p30 down to ~110-140 kbps for 360p5.
        ((2000.0 * area.powf(0.80) * fps_f.powf(0.50)).round() as u32)
            .clamp(MIN_VIDEO_BITRATE_KBPS, 12_000)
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
                .max(self.min_bitrate_kbps)
        } else {
            self.cfg.max_bitrate_kbps.max(self.min_bitrate_kbps)
        }
    }

    fn compute_file_budget(&self, congested: bool) -> u32 {
        if congested || self.current_bitrate_kbps < 500 {
            return 0;
        }
        let base = if self.current_bitrate_kbps < 1500 {
            self.current_bitrate_kbps / 6
        } else {
            self.current_bitrate_kbps / 3
        };
        if self.file_soft_start_active {
            (base / 2).max(1)
        } else {
            base
        }
    }

    fn compute_audio_policy(&self, congested: bool, severe: bool) -> (bool, u32, bool) {
        let br = self.current_bitrate_kbps;
        let pause_threshold = match self.policy {
            DegradationPolicy::ControlFirst => 300,
            DegradationPolicy::LowBandwidth => 240,
            _ => 200,
        };
        if br < pause_threshold || (severe && br <= 350) || (congested && br <= 220) {
            // Pause audio completely to protect keyboard/mouse input and minimal video.
            (true, 0, true)
        } else if br < 450 || (congested && br < 650) {
            (false, 16, true)
        } else if br < 900 || self.current_path == PathKind::Relay {
            (false, 24, true)
        } else {
            (false, 64, false)
        }
    }

    fn compute_max_datagram_frags(&self, congested: bool) -> u16 {
        if self.current_bitrate_kbps < 450 || self.last_loss_rate > 0.02 || congested {
            3
        } else if self.current_bitrate_kbps < 1200 || self.current_path == PathKind::Relay {
            6
        } else {
            24
        }
    }

    fn is_stepped_down(&self) -> bool {
        if let Some(ov) = self.user_override {
            ov.scale_idx > 0
                || ov.current_fps < ov.target_fps
                || self.current_bitrate_kbps < (ov.target_bitrate_kbps * 85) / 100
        } else {
            self.current_tier < self.max_allowed_tier() && self.current_bitrate_kbps <= 1200
        }
    }

    fn build_decision(
        &self,
        reason: impl Into<String>,
        congested: bool,
        severe: bool,
    ) -> AbrDecision {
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
        let low_bw = self.current_bitrate_kbps <= 500
            || (matches!(
                self.policy,
                DegradationPolicy::ControlFirst | DegradationPolicy::LowBandwidth
            ) && self.current_bitrate_kbps <= 900);
        let degraded = congested || low_bw || self.is_stepped_down();
        let disable_still_refine = self.current_bitrate_kbps < 2500
            || degraded
            || low_bw
            || self.current_path == PathKind::Relay;
        let (audio_paused, audio_bitrate_kbps, audio_mono) =
            self.compute_audio_policy(congested, severe);
        let file_transfer_budget_kbps = self.compute_file_budget(congested);
        let clipboard_throttled = congested || self.current_bitrate_kbps < 600;
        let max_datagram_frags_per_pframe = self.compute_max_datagram_frags(congested);

        AbrDecision {
            target_width: w,
            target_height: h,
            target_fps: fps,
            target_bitrate_kbps: self.current_bitrate_kbps,
            file_transfer_budget_kbps,
            request_keyframe: false,
            flush_stale_frames: false,
            degraded,
            low_bandwidth_mode: low_bw,
            disable_still_refine,
            audio_bitrate_kbps,
            audio_paused,
            audio_mono,
            clipboard_throttled,
            max_datagram_frags_per_pframe,
            reason: reason.into(),
        }
    }

    pub fn current_decision(&self, reason: impl Into<String>) -> AbrDecision {
        self.build_decision(reason, self.in_congestion, false)
    }

    fn step_down_override_for_bitrate(
        &mut self,
        now: Instant,
        allow_multi_step: bool,
    ) -> bool {
        let Some(ov) = &mut self.user_override else {
            return false;
        };
        if !self.cfg.adaptive_resolution && !self.cfg.adaptive_fps {
            return false;
        }
        if !allow_multi_step && now.duration_since(self.last_tier_change) < Duration::from_secs(2) {
            return false;
        }

        let max_steps = if allow_multi_step { 10 } else { 1 };
        let mut changed = false;
        for _ in 0..max_steps {
            let (cur_w, cur_h) = Self::scaled_override_dims(*ov);
            let floor_br = Self::min_bitrate_for_dims(cur_w, cur_h, ov.current_fps);
            if self.current_bitrate_kbps >= floor_br {
                break;
            }
            let stepped = match ov.policy {
                DegradationPolicy::Clarity => {
                    // Clarity prefers preserving resolution until FPS drops to 10fps, then downscales.
                    if self.cfg.adaptive_fps && ov.current_fps > ov.min_fps.max(10) {
                        if let Some(nf) = Self::step_down_fps(ov.current_fps, ov.min_fps.max(10)) {
                            ov.current_fps = nf;
                            true
                        } else {
                            false
                        }
                    } else if self.cfg.adaptive_resolution && Self::can_scale_down_override(*ov) {
                        Self::step_down_override_scale(ov)
                    } else if self.cfg.adaptive_fps {
                        if let Some(nf) = Self::step_down_fps(ov.current_fps, ov.min_fps) {
                            ov.current_fps = nf;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                DegradationPolicy::ControlFirst | DegradationPolicy::LowBandwidth => {
                    // ControlFirst/LowBandwidth aggressively sheds resolution & FPS so input/latency stays crisp.
                    if self.cfg.adaptive_resolution && Self::can_scale_down_override(*ov) {
                        Self::step_down_override_scale(ov)
                    } else if self.cfg.adaptive_fps {
                        if let Some(nf) = Self::step_down_fps(ov.current_fps, ov.min_fps) {
                            ov.current_fps = nf;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                DegradationPolicy::Balanced => {
                    if self.cfg.adaptive_fps && ov.current_fps > 30 {
                        if let Some(nf) = Self::step_down_fps(ov.current_fps, 30.max(ov.min_fps)) {
                            ov.current_fps = nf;
                            true
                        } else {
                            false
                        }
                    } else if self.cfg.adaptive_resolution && Self::can_scale_down_override(*ov) {
                        Self::step_down_override_scale(ov)
                    } else if self.cfg.adaptive_fps {
                        if let Some(nf) = Self::step_down_fps(ov.current_fps, ov.min_fps) {
                            ov.current_fps = nf;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
            };
            if stepped {
                changed = true;
                self.last_tier_change = now;
            } else {
                break;
            }
        }
        changed
    }

    /// Evaluates path change immediately (spec section 7.4).
    pub fn on_path_changed(&mut self, new_path: PathKind) -> Option<AbrDecision> {
        self.on_path_changed_at(new_path, Instant::now())
    }

    pub fn on_path_changed_at(&mut self, new_path: PathKind, now: Instant) -> Option<AbrDecision> {
        if new_path == self.current_path {
            return None;
        }
        let was_direct = self.current_path.is_direct();
        self.current_path = new_path;
        self.stable_since = Some(now);

        if was_direct && new_path == PathKind::Relay {
            self.post_direct_recovery_steps = 0;
            self.file_soft_start_active = true;
            // If user explicitly locked ABR off, keep locked video params but pause file transfer & flush stale frames.
            if !self.cfg.adaptive_bitrate {
                let mut dec = self.build_decision(
                    "路径切换为 Relay（已锁定画质参数）：暂停文件传输并清理积压帧",
                    true,
                    false,
                );
                dec.file_transfer_budget_kbps = 0;
                dec.flush_stale_frames = true;
                dec.request_keyframe = true;
                return Some(dec);
            }
            // Spec 7.4: Direct -> Relay: immediately cap rate (no artificial 1500kbps floor), flush stale frames,
            // and emit a fresh IDR keyframe so reference-chain recovery never stalls after queue flush.
            let relay_cap = self.max_bitrate_for_path(PathKind::Relay);
            let relay_init = self
                .cfg
                .relay_profile
                .initial_bitrate_kbps
                .max(self.min_bitrate_kbps);
            self.current_bitrate_kbps = self
                .current_bitrate_kbps
                .min(relay_init)
                .min(relay_cap)
                .max(self.min_bitrate_kbps);

            if self.user_override.is_some() {
                if let Some(ov) = &mut self.user_override {
                    let prev = (ov.scale_idx, ov.current_fps);
                    let relay_w = self.cfg.relay_profile.initial_width.max(320);
                    let relay_fps = self.cfg.relay_profile.initial_fps.max(ov.min_fps);
                    if self.cfg.adaptive_resolution {
                        while Self::scaled_override_dims(*ov).0 > relay_w
                            && Self::can_scale_down_override(*ov)
                        {
                            if !Self::step_down_override_scale(ov) {
                                break;
                            }
                        }
                    }
                    if self.cfg.adaptive_fps {
                        ov.current_fps = ov.current_fps.min(relay_fps);
                    }
                    if (ov.scale_idx, ov.current_fps) != prev {
                        self.last_tier_change = now;
                    }
                }
                let _ = self.step_down_override_for_bitrate(now, true);
            } else {
                let relay_tier = Self::find_tier_index(
                    self.cfg.relay_profile.initial_width,
                    self.cfg.relay_profile.initial_height,
                    self.cfg.relay_profile.initial_fps,
                    self.cap_width,
                    self.cap_height,
                    self.cap_fps,
                );
                let mut target_tier = relay_tier.min(self.current_tier);
                while target_tier > 0
                    && self.current_bitrate_kbps < TIERS[target_tier].min_bitrate_kbps
                {
                    target_tier -= 1;
                }
                if target_tier < self.current_tier {
                    self.current_tier = target_tier;
                    self.last_tier_change = now;
                }
            }
            let mut dec =
                self.build_decision("路径切换为 Relay：立即限速并清理积压帧", true, false);
            dec.file_transfer_budget_kbps = 0;
            dec.flush_stale_frames = true;
            dec.request_keyframe = true;
            return Some(dec);
        }

        if !was_direct && new_path.is_direct() {
            // Spec 7.4: Relay -> Direct: do NOT jump to max bitrate immediately; flush stale narrow-band
            // frames and enter a 3-step guided recovery window for smooth, responsive ramp-up.
            self.in_congestion = false;
            self.post_direct_recovery_steps = 3;
            self.file_soft_start_active = true;
            let mut dec = self.build_decision(
                "恢复 P2P 直连：清理旧路径积压并在稳定窗口后加速平滑回升",
                false,
                false,
            );
            dec.flush_stale_frames = true;
            return Some(dec);
        }

        None
    }

    /// Evaluates network & codec observation (intended every ~500ms, or injected `now` for deterministic tests).
    pub fn evaluate_at(&mut self, obs: &QosObservation, now: Instant) -> Option<AbrDecision> {
        if let Some(path_dec) = self.on_path_changed_at(obs.path_kind, now) {
            self.last_eval = now;
            return Some(path_dec);
        }

        let rtt_growth = if obs.rtt_baseline_ms > 0.0 {
            (obs.rtt_ms - obs.rtt_baseline_ms).max(0.0)
        } else if obs.rtt_ms > 220.0 && obs.send_queue_age_ms > 25.0 {
            obs.rtt_ms - 120.0
        } else {
            0.0
        };

        let extreme_spike = obs.send_queue_age_ms >= 120.0
            || obs.frame_loss_rate >= 0.22
            || obs.packet_loss_rate >= 0.20
            || rtt_growth >= 150.0
            || obs.stalled_ms >= 1200;
        let severe_congestion = extreme_spike
            || obs.send_queue_age_ms > 80.0
            || obs.frame_loss_rate > 0.12
            || obs.packet_loss_rate > 0.08
            || rtt_growth > 80.0
            || obs.stalled_ms >= 800
            || obs.decode_queue_depth >= 4;
        let congested = severe_congestion
            || obs.send_queue_age_ms > 35.0
            || obs.frame_loss_rate > 0.03
            || obs.packet_loss_rate > 0.03
            || rtt_growth > 30.0
            || obs.decode_queue_depth >= 3
            || obs.congestion_events_delta >= 2
            || obs.jitter_ms > 60.0;

        let since_eval = now.saturating_duration_since(self.last_eval);
        let emergency_brake = since_eval >= EMERGENCY_BRAKE_MIN_INTERVAL
            && (extreme_spike
                || (!self.in_congestion && severe_congestion)
                || obs.packet_loss_rate >= 0.15
                || obs.frame_loss_rate >= 0.18
                || rtt_growth >= 120.0
                || obs.send_queue_age_ms >= 100.0);

        if since_eval < NORMAL_EVAL_INTERVAL && !emergency_brake {
            return None;
        }
        self.last_eval = now;
        self.last_loss_rate = obs.packet_loss_rate.max(obs.frame_loss_rate);

        if congested {
            self.stable_since = None;
            self.in_congestion = true;
            self.post_direct_recovery_steps = 0;
            self.file_soft_start_active = true;

            // Even when `adaptive_bitrate == false`, NEVER overwrite user's locked video params,
            // but ALWAYS yield background file transfer & audio and flush stale frames!
            if !self.cfg.adaptive_bitrate {
                let mut dec = self.build_decision(
                    "检测到拥堵（已锁定画质参数）：保持视频参数并暂停文件传输/让路音频",
                    true,
                    severe_congestion,
                );
                dec.file_transfer_budget_kbps = 0;
                dec.flush_stale_frames = true;
                return Some(dec);
            }

            let eff_min_br = self
                .user_override
                .map(|ov| ov.min_bitrate_kbps)
                .unwrap_or(self.min_bitrate_kbps)
                .max(MIN_VIDEO_BITRATE_KBPS);

            let prev_bitrate = self.current_bitrate_kbps;
            let mult_factor = if extreme_spike {
                0.50
            } else if severe_congestion {
                0.65
            } else {
                0.75
            };
            let mut next_bitrate =
                ((self.current_bitrate_kbps as f32 * mult_factor).round() as u32).max(eff_min_br);

            // Fast upper-bound convergence using measured bandwidth estimate and delivered goodput.
            if let Some(bw_est) = obs.bandwidth_estimate_kbps {
                if bw_est.is_finite() && bw_est >= MIN_VIDEO_BITRATE_KBPS as f32 {
                    let cap = ((bw_est * 0.82).round() as u32).max(eff_min_br);
                    next_bitrate = next_bitrate.min(cap);
                }
            }
            if obs.goodput_kbps.is_finite()
                && obs.goodput_kbps >= 40.0
                && (obs.frame_loss_rate > 0.03
                    || obs.packet_loss_rate > 0.03
                    || obs.send_queue_age_ms > 35.0
                    || obs.stalled_ms >= 500)
            {
                let gp_cap = ((obs.goodput_kbps * 0.85).round() as u32).max(eff_min_br);
                next_bitrate = next_bitrate.min(gp_cap);
            }

            self.current_bitrate_kbps = next_bitrate;
            let massive_drop = prev_bitrate > 0 && next_bitrate * 2 < prev_bitrate;

            let mut tier_changed = false;
            if self.user_override.is_some() {
                tier_changed = self.step_down_override_for_bitrate(now, massive_drop);
            } else if self.cfg.adaptive_resolution || self.cfg.adaptive_fps {
                let tier = TIERS[self.current_tier];
                if self.current_bitrate_kbps < tier.min_bitrate_kbps
                    && self.current_tier > 0
                    && (massive_drop
                        || now.duration_since(self.last_tier_change) >= Duration::from_secs(2))
                {
                    if massive_drop {
                        while self.current_tier > 0
                            && self.current_bitrate_kbps
                                < TIERS[self.current_tier].min_bitrate_kbps
                        {
                            self.current_tier -= 1;
                        }
                    } else {
                        self.current_tier -= 1;
                    }
                    self.last_tier_change = now;
                    tier_changed = true;
                }
            }

            let at_floor = self.current_bitrate_kbps == prev_bitrate && !tier_changed;
            let should_flush = severe_congestion || tier_changed || at_floor;
            let mut dec = self.build_decision(
                if at_floor {
                    "低带宽保底档位仍存在拥堵：持续暂停文件与非核心媒体并清理积压帧"
                } else if emergency_brake {
                    "检测到 RTT/丢包突增紧急制动：快速收敛码率、暂停文件传输并清理积压帧"
                } else {
                    "检测到网络拥堵或排队积压：快速降码率并限制文件传输"
                },
                true,
                severe_congestion || at_floor,
            );
            dec.file_transfer_budget_kbps = 0;
            dec.flush_stale_frames = should_flush;
            dec.request_keyframe = tier_changed || (should_flush && obs.waiting_for_idr);
            return Some(dec);
        }

        // Healthy window check: codec & queue headroom
        let pipeline_healthy = obs.encode_ms <= 16.0
            && obs.decode_ms <= 16.0
            && obs.send_queue_age_ms < 15.0
            && !obs.waiting_for_idr
            && obs.stalled_ms == 0;
        if !pipeline_healthy {
            self.stable_since = None;
            return None;
        }

        let in_direct_fast_recovery =
            self.post_direct_recovery_steps > 0 && obs.path_kind.is_direct();
        let required_stable_window = if in_direct_fast_recovery {
            DIRECT_RECOVERY_STABLE_WINDOW
        } else {
            STEADY_RAMP_STABLE_WINDOW
        };

        let stable_start = *self.stable_since.get_or_insert(now);
        if now.duration_since(stable_start) < required_stable_window {
            return None;
        }

        // Reset stability timer immediately after stepping up so we don't increase every 500ms tick
        self.stable_since = Some(now);
        let was_congested = self.in_congestion;
        self.in_congestion = false;

        if !self.cfg.adaptive_bitrate {
            if was_congested || self.file_soft_start_active {
                let dec = self.build_decision(
                    "链路恢复稳定（已锁定画质参数）：平滑恢复背景业务预算",
                    false,
                    false,
                );
                self.file_soft_start_active = false;
                return Some(dec);
            }
            return None;
        }

        let path_max = self.max_bitrate_for_path(obs.path_kind);
        let mut next_bitrate = if in_direct_fast_recovery {
            let min_step = if self.current_bitrate_kbps < 500 {
                120
            } else {
                250
            };
            let target_ceil = self
                .user_override
                .map(|ov| ov.target_bitrate_kbps)
                .unwrap_or(self.cfg.initial_bitrate_kbps.max(self.current_bitrate_kbps))
                .min(path_max);
            ((self.current_bitrate_kbps as f32 * 1.30).round() as u32)
                .max(self.current_bitrate_kbps.saturating_add(min_step))
                .min(target_ceil.max(self.current_bitrate_kbps))
                .min(path_max)
        } else {
            let min_step = if self.current_bitrate_kbps < 1000 {
                25
            } else {
                100
            };
            ((self.current_bitrate_kbps as f32 * 1.10).round() as u32)
                .max(self.current_bitrate_kbps.saturating_add(min_step))
                .min(path_max)
        };

        // Respect transport bandwidth estimate ceiling during ramp-up so we don't overshoot into oscillation.
        if let Some(bw_est) = obs.bandwidth_estimate_kbps {
            if bw_est.is_finite() && bw_est >= MIN_VIDEO_BITRATE_KBPS as f32 {
                let safe_est = ((bw_est * 0.92).round() as u32).max(self.current_bitrate_kbps);
                next_bitrate = next_bitrate.min(safe_est);
            }
        }

        let tier_cooldown = if in_direct_fast_recovery {
            DIRECT_RECOVERY_STABLE_WINDOW
        } else {
            Duration::from_secs(4)
        };

        let mut tier_changed = false;
        if let Some(ov) = &mut self.user_override {
            if (self.cfg.adaptive_resolution || self.cfg.adaptive_fps)
                && now.duration_since(self.last_tier_change) >= tier_cooldown
            {
                if let Some(prev_scale_idx) = Self::step_up_override_scale(*ov) {
                    let mut probe = *ov;
                    probe.scale_idx = prev_scale_idx;
                    let (pw, ph) = Self::scaled_override_dims(probe);
                    let need_br =
                        (Self::min_bitrate_for_dims(pw, ph, ov.current_fps) * 115) / 100;
                    if next_bitrate >= need_br {
                        ov.scale_idx = prev_scale_idx;
                        self.last_tier_change = now;
                        tier_changed = true;
                    }
                } else if let Some(next_fps) = Self::step_up_fps(ov.current_fps, ov.target_fps) {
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
                && now.duration_since(self.last_tier_change) >= tier_cooldown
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

        if in_direct_fast_recovery {
            self.post_direct_recovery_steps = self.post_direct_recovery_steps.saturating_sub(1);
        }

        if next_bitrate > self.current_bitrate_kbps
            || tier_changed
            || was_congested
            || self.file_soft_start_active
        {
            self.current_bitrate_kbps = next_bitrate;
            let reason = if in_direct_fast_recovery {
                "直连路径健康稳定：加速平滑回升码率与文件限速预算"
            } else {
                "链路连续 5s 稳定：温和提升码率档位"
            };
            let mut dec = self.build_decision(reason, false, false);
            dec.request_keyframe = tier_changed;
            // Clear soft-start flag AFTER building this first recovery decision so the NEXT step gets 100% file budget
            self.file_soft_start_active = false;
            return Some(dec);
        }

        None
    }

    /// Fast downshift when host-side keyframe (IDR) short-stream transmission fails or times out
    /// (for example peer `STOP_SENDING(2)` on a constrained/congested link before any ReceiverReport arrives).
    pub fn on_idr_send_failure(&mut self, now: Instant) -> Option<AbrDecision> {
        // Avoid over-reacting to clustered retries within 1.2s, unless we are still above 2 Mbps
        if now.duration_since(self.last_eval) < Duration::from_millis(1200)
            && self.current_bitrate_kbps <= 2000
        {
            return None;
        }
        self.last_eval = now;
        self.stable_since = None;
        self.in_congestion = true;
        self.post_direct_recovery_steps = 0;
        self.file_soft_start_active = true;

        if !self.cfg.adaptive_bitrate {
            let mut dec = self.build_decision(
                "关键帧发送超时（已锁定画质参数）：暂停文件传输与音频并清理积压帧",
                true,
                true,
            );
            dec.file_transfer_budget_kbps = 0;
            dec.flush_stale_frames = true;
            dec.request_keyframe = true;
            return Some(dec);
        }

        let eff_min_br = self
            .user_override
            .map(|ov| ov.min_bitrate_kbps)
            .unwrap_or(self.min_bitrate_kbps)
            .max(MIN_VIDEO_BITRATE_KBPS);

        // Cut bitrate aggressively by 40% down to floor (80 kbps) so the next IDR shrinks quickly
        self.current_bitrate_kbps =
            ((self.current_bitrate_kbps as f32 * 0.60).round() as u32).max(eff_min_br);

        if self.user_override.is_some() {
            let _ = self.step_down_override_for_bitrate(now, true);
        } else if self.cfg.adaptive_resolution || self.cfg.adaptive_fps {
            // Immediately drop down to at most 720p30 (TIER_720P30_IDX) or lower to match current bitrate
            if self.current_tier > TIER_720P30_IDX {
                self.current_tier = TIER_720P30_IDX;
                self.last_tier_change = now;
            }
            while self.current_tier > 0
                && self.current_bitrate_kbps < TIERS[self.current_tier].min_bitrate_kbps
            {
                self.current_tier -= 1;
                self.last_tier_change = now;
            }
        }

        let mut dec = self.build_decision(
            "关键帧发送超时或被对端中断：立即下探分辨率与码率以快速出图",
            true,
            true,
        );
        dec.file_transfer_budget_kbps = 0;
        dec.flush_stale_frames = true;
        dec.request_keyframe = true;
        Some(dec)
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
            ..Default::default()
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
        assert!(cut.degraded);

        // Must stay stable for 5s before ramping up by 10%
        let good = healthy_obs(PathKind::LanDirect);
        assert!(abr.evaluate_at(&good, t0 + Duration::from_secs(2)).is_none());
        let _start_stable = abr.evaluate_at(&good, t0 + Duration::from_secs(3));
        let ramp = abr.evaluate_at(&good, t0 + Duration::from_secs(8)).unwrap();
        assert_eq!(ramp.target_bitrate_kbps, 3300);
        // First recovery step soft-starts file transfer at 50% (3300 / 3 / 2 = 550 kbps)
        assert_eq!(ramp.file_transfer_budget_kbps, 550);
        // Immediate next 500ms tick must NOT ramp again because stability window reset
        assert!(abr
            .evaluate_at(&good, t0 + Duration::from_millis(8500))
            .is_none());

        // Switching Direct -> Relay immediately throttles, flushes stale frames & requests keyframe
        let relay_obs = healthy_obs(PathKind::Relay);
        let relay_dec = abr.evaluate_at(&relay_obs, t0 + Duration::from_secs(9)).unwrap();
        assert!(relay_dec.flush_stale_frames);
        assert!(relay_dec.request_keyframe);
        assert_eq!(relay_dec.target_width, 1280);
        assert!(relay_dec.target_bitrate_kbps <= 1500);
        assert!(relay_dec.disable_still_refine);
    }

    #[test]
    fn direct_relay_roundtrip_and_emergency_rtt_loss_spike_converge_fast_and_recover_smoothly() {
        let cfg = VideoConfigSettings {
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 6000,
            max_bitrate_kbps: 15000,
            ..Default::default()
        };
        let mut abr = AbrController::new(cfg, 1920, 1080, 60, PathKind::Ipv4Direct);
        let t0 = Instant::now();

        // 1. Sudden RTT +200ms & 25% packet loss spike just 200ms after previous eval MUST trigger emergency fast-brake (< 450ms)!
        let mut spike = healthy_obs(PathKind::Ipv4Direct);
        spike.rtt_ms = 210.0;
        spike.rtt_baseline_ms = 10.0;
        spike.packet_loss_rate = 0.25;
        spike.send_queue_age_ms = 130.0;
        let brake = abr
            .evaluate_at(&spike, t0 + Duration::from_millis(200))
            .expect("emergency brake must bypass 450ms throttle on severe RTT/loss spike");
        assert_eq!(brake.target_bitrate_kbps, 3000); // 0.50x immediate cut
        assert_eq!(brake.file_transfer_budget_kbps, 0);
        assert!(brake.flush_stale_frames);

        // 2. Switch Direct -> Relay: immediately caps rate to Relay profile (1500), flushes queue, pauses file transfer
        let relay_dec = abr
            .on_path_changed_at(PathKind::Relay, t0 + Duration::from_millis(600))
            .expect("Direct -> Relay transition decision");
        assert_eq!(relay_dec.target_bitrate_kbps, 1500);
        assert_eq!(relay_dec.file_transfer_budget_kbps, 0);
        assert!(relay_dec.flush_stale_frames);
        assert!(relay_dec.request_keyframe);

        // 3. Holepunch succeeds -> Relay -> Direct: flushes old frames, does NOT jump straight to 15Mbps,
        //    and ramps smoothly within 1.8s guided recovery windows instead of stalling 75s!
        let to_direct = abr
            .on_path_changed_at(PathKind::LanDirect, t0 + Duration::from_secs(1))
            .expect("Relay -> Direct transition decision");
        assert_eq!(to_direct.target_bitrate_kbps, 1500);
        assert!(to_direct.flush_stale_frames);

        let good_direct = healthy_obs(PathKind::LanDirect);
        // After 2s (>= 1.8s guided window, < 5s), first guided ramp-up kicks in (+30% -> 1950 kbps) with soft-start file budget!
        let step1 = abr
            .evaluate_at(&good_direct, t0 + Duration::from_secs(3))
            .expect("guided post-Direct ramp step 1");
        assert_eq!(step1.target_bitrate_kbps, 1950);
        assert_eq!(step1.file_transfer_budget_kbps, (1950 / 3) / 2);

        // Second guided ramp-up at +2s -> full 100% file budget restored and bitrate climbs smoothly
        let step2 = abr
            .evaluate_at(&good_direct, t0 + Duration::from_secs(5))
            .expect("guided post-Direct ramp step 2");
        assert!(step2.target_bitrate_kbps > 1950);
        assert_eq!(step2.file_transfer_budget_kbps, step2.target_bitrate_kbps / 3);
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
        // When adaptive=false, ABR must NEVER overwrite user's locked resolution/FPS/bitrate,
        // yet MUST pause file transfer and flush stale frames under congestion!
        let locked_cong = abr
            .evaluate_at(&bad, t0 + Duration::from_secs(2))
            .expect("locked mode still pauses file transfer during congestion");
        assert_eq!(locked_cong.target_width, 2560);
        assert_eq!(locked_cong.target_height, 1440);
        assert_eq!(locked_cong.target_fps, 30);
        assert_eq!(locked_cong.target_bitrate_kbps, 22_000);
        assert_eq!(locked_cong.file_transfer_budget_kbps, 0);
        assert!(locked_cong.flush_stale_frames);

        let locked_idr = abr
            .on_idr_send_failure(t0 + Duration::from_secs(4))
            .expect("locked mode yields file/audio on IDR failure without altering locked video");
        assert_eq!(locked_idr.target_width, 2560);
        assert_eq!(locked_idr.target_height, 1440);
        assert_eq!(locked_idr.target_fps, 30);
        assert_eq!(locked_idr.target_bitrate_kbps, 22_000);
        assert_eq!(locked_idr.file_transfer_budget_kbps, 0);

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

    #[test]
    fn ultra_low_bandwidth_converges_fast_to_360p5_pauses_audio_and_never_overshoots_file_budget() {
        let cfg = VideoConfigSettings::default();
        let mut abr = AbrController::new(cfg, 3840, 2160, 60, PathKind::Ipv4Direct);
        let t0 = Instant::now();

        // Start with 4K@60 adaptive user override
        let _ = abr.apply_user_override(3840, 2160, 60, 20_000, true);

        // Severe narrow link: 150 kbps goodput, 160 kbps transport estimate, 10% packet loss
        let mut narrow = healthy_obs(PathKind::Ipv4Direct);
        narrow.goodput_kbps = 150.0;
        narrow.bandwidth_estimate_kbps = Some(160.0);
        narrow.packet_loss_rate = 0.10;
        narrow.rtt_ms = 140.0;
        narrow.rtt_baseline_ms = 40.0;

        // Single tick MUST immediately converge near <= 135 kbps & downscale 4K all the way down!
        let dec1 = abr
            .evaluate_at(&narrow, t0 + Duration::from_secs(1))
            .expect("fast convergence decision");
        assert!(
            dec1.target_bitrate_kbps <= 140,
            "expected fast convergence <=140kbps, got {}",
            dec1.target_bitrate_kbps
        );
        assert!(dec1.target_width <= 640 && dec1.target_height <= 360);
        assert!(dec1.target_fps <= 10);
        assert!(dec1.audio_paused);
        assert_eq!(dec1.audio_bitrate_kbps, 0);
        assert_eq!(dec1.file_transfer_budget_kbps, 0);
        assert!(dec1.low_bandwidth_mode);
        assert!(dec1.disable_still_refine);

        // Push all the way to floor (80 kbps / 5 fps) and verify floor congestion STILL returns Some(dec)
        narrow.goodput_kbps = 70.0;
        narrow.bandwidth_estimate_kbps = Some(80.0);
        let dec2 = abr
            .evaluate_at(&narrow, t0 + Duration::from_secs(3))
            .expect("step to floor");
        assert_eq!(dec2.target_bitrate_kbps, 80);
        assert_eq!(dec2.target_fps, 5);
        assert_eq!(dec2.target_width, 640);
        assert_eq!(dec2.target_height, 360);

        let floor_again = abr
            .evaluate_at(&narrow, t0 + Duration::from_secs(5))
            .expect("floor congestion MUST continue returning yield decisions");
        assert_eq!(floor_again.target_bitrate_kbps, 80);
        assert_eq!(floor_again.file_transfer_budget_kbps, 0);
        assert!(floor_again.audio_paused);
        assert!(floor_again.flush_stale_frames);

        // Recovery on 220 kbps link: conservative +25kbps step (not +100kbps!) and file budget stays 0 (<500kbps)!
        let mut stable_narrow = healthy_obs(PathKind::Ipv4Direct);
        stable_narrow.goodput_kbps = 180.0;
        stable_narrow.bandwidth_estimate_kbps = Some(250.0);
        let _ = abr.evaluate_at(&stable_narrow, t0 + Duration::from_secs(6));
        let rec = abr
            .evaluate_at(&stable_narrow, t0 + Duration::from_secs(12))
            .expect("conservative ramp-up after 5s stability");
        assert_eq!(rec.target_bitrate_kbps, 105); // 80 + 25, NOT 80 + 100!
        assert_eq!(rec.file_transfer_budget_kbps, 0);
    }

    #[test]
    fn relay_profile_respects_low_custom_cap_without_artificial_1500_2500_floor() {
        let mut cfg = VideoConfigSettings::default();
        cfg.relay_profile.initial_width = 640;
        cfg.relay_profile.initial_height = 360;
        cfg.relay_profile.initial_fps = 10;
        cfg.relay_profile.initial_bitrate_kbps = 240;
        cfg.relay_profile.max_bitrate_kbps = 400;

        let mut abr = AbrController::new(cfg, 1920, 1080, 60, PathKind::Ipv4Direct);
        let t0 = Instant::now();
        let dec = abr
            .on_path_changed_at(PathKind::Relay, t0 + Duration::from_secs(1))
            .expect("relay switch decision");
        assert_eq!(dec.target_bitrate_kbps, 240);
        assert_eq!(dec.target_width, 640);
        assert_eq!(dec.target_height, 360);
        assert_eq!(dec.target_fps, 10);
        assert_eq!(dec.audio_bitrate_kbps, 16);
        assert!(dec.audio_mono);
        assert_eq!(dec.file_transfer_budget_kbps, 0);

        let ov = abr.apply_user_override(1920, 1080, 60, 8000, true);
        assert_eq!(ov.target_bitrate_kbps, 400);
        assert!(
            ov.target_width <= 960,
            "4K/1080p adaptive override on 400kbps Relay must auto-downscale instead of staying 1080p60, got {}x{}@{}",
            ov.target_width,
            ov.target_height,
            ov.target_fps
        );
    }
}
