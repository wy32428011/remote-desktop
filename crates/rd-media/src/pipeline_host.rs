use bytes::Bytes;
use parking_lot::{Condvar, Mutex, RwLock};
use rd_capture::{create_capture_backend, CaptureError, CapturedFrame};
use rd_codec::{
    create_video_encoder, EncodeRequest, EncoderConfig, MAX_VIDEO_BITRATE_KBPS,
    MIN_VIDEO_BITRATE_KBPS, STILL_REFINE_MIN_BITRATE_KBPS,
};
use rd_core::{DisplayRotation, RdError, Result, VideoCodec};
use rd_network::stream::{VideoShortStreamTracker, VIDEO_STREAM_RESET_SUPERSEDED};
use rd_protocol::pb;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::tx::{
    ConfigAckGate, VideoTxOptions, VideoTxOutcome, DEFAULT_MAX_DATAGRAM_FRAGS_PER_PFRAME,
};

pub const MIN_PIPELINE_BITRATE_KBPS: u32 = MIN_VIDEO_BITRATE_KBPS;
pub const MAX_PIPELINE_BITRATE_KBPS: u32 = MAX_VIDEO_BITRATE_KBPS;
pub const MIN_PIPELINE_FPS: u32 = 2;
pub const MAX_PIPELINE_FPS: u32 = 240;

#[derive(Debug, Clone)]
pub struct HostVideoPipelineConfig {
    pub capture_backend: String,
    pub display_id: Option<String>,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub full_range: bool,
    pub allow_hardware: bool,
    pub topology_epoch: u32,
    /// Optional shared topology epoch owned by the host session so `DisplayList`, `VideoConfig`,
    /// and `InputOrderGuard` always observe the exact same single source of truth.
    pub shared_topology_epoch: Option<Arc<AtomicU32>>,
}

impl Default for HostVideoPipelineConfig {
    fn default() -> Self {
        Self {
            capture_backend: "dxgi".into(),
            display_id: None,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8_000,
            full_range: false,
            allow_hardware: true,
            topology_epoch: 1,
            shared_topology_epoch: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OutgoingEncodedVideoFrame {
    pub config_id: u32,
    pub frame_id: u64,
    pub capture_timestamp: u64,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub flags: u16,
    pub is_keyframe: bool,
    pub parameter_sets: Bytes,
    pub display_numeric_id: u32,
    pub display_rotation: u32,
    pub topology_epoch: u32,
    pub data: Bytes,
    pub encode_us: u32,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct HostVideoStats {
    pub active: bool,
    pub encoder_name: String,
    pub hardware_encoding: bool,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
    pub encode_fps: f32,
    pub last_encode_ms: f32,
    pub captured_frames: u64,
    pub encoded_frames: u64,
    pub still_refines: u64,
    pub dropped_capture_frames: u64,
    pub dropped_encode_frames: u64,
    pub active_config_id: u32,
}

struct RawFrameSlot {
    item: Option<(CapturedFrame, bool /*still_refine*/, u32 /*rotation*/)>,
    stop: bool,
}

#[derive(Debug, Clone, Copy)]
struct TargetEncoderParams {
    codec: VideoCodec,
    max_width: u32,
    max_height: u32,
    fps: u32,
    bitrate_kbps: u32,
    full_range: bool,
    allow_hardware: bool,
}

#[derive(Debug, Clone, Copy)]
struct HostNetworkFeedback {
    rtt_ms: f32,
    target_bitrate_kbps: u32,
    max_datagram_frags_per_pframe: u16,
    disable_still_refine: bool,
}

struct PendingOutputQueue {
    latest_config: Mutex<Option<pb::VideoConfig>>,
    frames: Mutex<VecDeque<(OutgoingEncodedVideoFrame, Instant)>>,
    notify: Notify,
}

impl PendingOutputQueue {
    fn new() -> Self {
        Self {
            latest_config: Mutex::new(None),
            frames: Mutex::new(VecDeque::with_capacity(4)),
            notify: Notify::new(),
        }
    }

    fn push_config(&self, cfg: pb::VideoConfig) {
        *self.latest_config.lock() = Some(cfg);
        self.notify.notify_one();
    }

    /// Enqueues an encoded frame while preserving reference-chain integrity.
    /// Returns `true` if a P-frame was dropped and broke the reference chain (requiring a recovery IDR).
    fn push_frame(
        &self,
        frame: OutgoingEncodedVideoFrame,
        dropped_counter: &AtomicU64,
        drop_pframes_until_idr: &AtomicBool,
    ) -> bool {
        let mut q = self.frames.lock();
        let mut ref_chain_broken = false;
        if frame.is_keyframe {
            if !q.is_empty() {
                dropped_counter.fetch_add(q.len() as u64, Ordering::Relaxed);
                q.clear();
            }
            drop_pframes_until_idr.store(false, Ordering::Release);
            q.push_back((frame, Instant::now()));
        } else if drop_pframes_until_idr.load(Ordering::Acquire) {
            // Already waiting for a recovery IDR after a prior drop; never queue doomed P-frames.
            dropped_counter.fetch_add(1, Ordering::Relaxed);
        } else if q.len() >= 3 {
            if q.front().is_some_and(|(f, _)| f.is_keyframe) {
                // Preserve an unsent IDR keyframe at front so the controller renders immediately,
                // drop this P-frame, and halt further P-frames until a fresh IDR restores the chain.
                dropped_counter.fetch_add(1, Ordering::Relaxed);
                drop_pframes_until_idr.store(true, Ordering::Release);
                ref_chain_broken = true;
            } else {
                // Dropping any middle P-frame breaks the reference chain: clear stale P-frames and
                // enter drop_pframes_until_idr so we stop transmitting doomed P-frames on narrow links.
                dropped_counter.fetch_add(q.len() as u64 + 1, Ordering::Relaxed);
                q.clear();
                drop_pframes_until_idr.store(true, Ordering::Release);
                ref_chain_broken = true;
            }
        } else {
            q.push_back((frame, Instant::now()));
        }
        drop(q);
        self.notify.notify_one();
        ref_chain_broken
    }

    fn oldest_frame_age_ms(&self) -> f32 {
        self.frames
            .lock()
            .front()
            .map(|(_, ts)| ts.elapsed().as_secs_f32() * 1000.0)
            .unwrap_or(0.0)
    }

    /// Flushes stale queued frames (keeping at most a very fresh unsent IDR < 1s old).
    /// Returns `true` if any frame was evicted.
    fn flush_stale(&self, dropped_counter: &AtomicU64, drop_pframes_until_idr: &AtomicBool) -> bool {
        let mut q = self.frames.lock();
        if q.is_empty() {
            return false;
        }
        let mut flushed = false;
        let fresh_idr = if q.front().is_some_and(|(f, ts)| {
            f.is_keyframe && ts.elapsed() < Duration::from_secs(1)
        }) {
            q.pop_front()
        } else {
            None
        };
        if !q.is_empty() {
            dropped_counter.fetch_add(q.len() as u64, Ordering::Relaxed);
            q.clear();
            flushed = true;
        }
        if let Some(idr) = fresh_idr {
            q.push_back(idr);
            if flushed {
                // Evicted P-frames behind the IDR: keep the IDR but halt further P-frames until next IDR.
                drop_pframes_until_idr.store(true, Ordering::Release);
            }
        } else if flushed {
            drop_pframes_until_idr.store(true, Ordering::Release);
        }
        flushed
    }
}

pub struct HostCaptureEncodeHandle {
    stop: Arc<AtomicBool>,
    raw_slot: Arc<(Mutex<RawFrameSlot>, Condvar)>,
    force_keyframe: Arc<AtomicBool>,
    deferred_keyframe: Arc<AtomicBool>,
    drop_pframes_until_idr: Arc<AtomicBool>,
    last_kf_request_at: Arc<Mutex<Instant>>,
    pending_bitrate: Arc<AtomicU32>,
    pending_display_switch: Arc<Mutex<Option<String>>>,
    target_params: Arc<Mutex<TargetEncoderParams>>,
    disable_still_refine: Arc<AtomicBool>,
    network_feedback: Arc<Mutex<HostNetworkFeedback>>,
    config_ack_gate: Arc<Mutex<Option<Arc<ConfigAckGate>>>>,
    short_stream_tracker: Arc<VideoShortStreamTracker>,
    topology_epoch: Arc<AtomicU32>,
    config_id: Arc<AtomicU32>,
    stats: Arc<RwLock<HostVideoStats>>,
    output: Arc<PendingOutputQueue>,
    dropped_encode_frames: Arc<AtomicU64>,
    capture_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    encode_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

fn trigger_rate_limited_idr(
    force_keyframe: &AtomicBool,
    deferred_keyframe: &AtomicBool,
    last_kf_request_at: &Mutex<Instant>,
    min_cooldown: Duration,
) -> bool {
    let mut last = last_kf_request_at.lock();
    if last.elapsed() < min_cooldown {
        // Never lose a throttled IDR request: remember it so it fires automatically once cooldown expires!
        deferred_keyframe.store(true, Ordering::Release);
        return false;
    }
    *last = Instant::now();
    deferred_keyframe.store(false, Ordering::Release);
    force_keyframe.store(true, Ordering::Release);
    true
}

fn promote_deferred_or_recovery_idr(
    force_keyframe: &AtomicBool,
    deferred_keyframe: &AtomicBool,
    drop_pframes_until_idr: &AtomicBool,
    last_kf_request_at: &Mutex<Instant>,
    min_cooldown: Duration,
) -> bool {
    if force_keyframe.load(Ordering::Acquire) {
        return true;
    }
    if !deferred_keyframe.load(Ordering::Acquire) && !drop_pframes_until_idr.load(Ordering::Acquire)
    {
        return false;
    }
    let mut last = last_kf_request_at.lock();
    if last.elapsed() < min_cooldown {
        return false;
    }
    *last = Instant::now();
    deferred_keyframe.store(false, Ordering::Release);
    force_keyframe.store(true, Ordering::Release);
    true
}

fn recovery_idr_cooldown_for_rtt(rtt_ms: f32) -> Duration {
    let rtt = if rtt_ms.is_finite() && rtt_ms > 0.0 {
        rtt_ms as f64
    } else {
        25.0
    };
    let ms = (rtt * 2.0).clamp(400.0, 2000.0) as u64;
    Duration::from_millis(ms)
}

fn rotation_to_deg(r: DisplayRotation) -> u32 {
    match r {
        DisplayRotation::Deg0 => 0,
        DisplayRotation::Deg90 => 90,
        DisplayRotation::Deg180 => 180,
        DisplayRotation::Deg270 => 270,
    }
}

fn clamp_even_fit(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = src_w.max(64);
    let sh = src_h.max(64);
    if max_w == 0 || max_h == 0 || (sw <= max_w && sh <= max_h) {
        return ((sw & !1).max(64), (sh & !1).max(64));
    }
    let scale = (max_w as f64 / sw as f64).min(max_h as f64 / sh as f64);
    let w = ((sw as f64 * scale).round() as u32 & !1).max(64);
    let h = ((sh as f64 * scale).round() as u32 & !1).max(64);
    (w, h)
}

impl HostCaptureEncodeHandle {
    pub fn start(cfg: HostVideoPipelineConfig) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let raw_slot = Arc::new((
            Mutex::new(RawFrameSlot {
                item: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        let force_keyframe = Arc::new(AtomicBool::new(true));
        let deferred_keyframe = Arc::new(AtomicBool::new(false));
        let drop_pframes_until_idr = Arc::new(AtomicBool::new(false));
        let last_kf_request_at = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(5)));
        let pending_bitrate = Arc::new(AtomicU32::new(0));
        let pending_display_switch: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let reconfigure_needed = Arc::new(AtomicBool::new(false));
        let clamped_init_br = cfg
            .bitrate_kbps
            .clamp(MIN_PIPELINE_BITRATE_KBPS, MAX_PIPELINE_BITRATE_KBPS);
        let clamped_init_fps = cfg.fps.clamp(MIN_PIPELINE_FPS, MAX_PIPELINE_FPS);
        let disable_still_refine = Arc::new(AtomicBool::new(
            clamped_init_br < STILL_REFINE_MIN_BITRATE_KBPS,
        ));
        let network_feedback = Arc::new(Mutex::new(HostNetworkFeedback {
            rtt_ms: 25.0,
            target_bitrate_kbps: clamped_init_br,
            max_datagram_frags_per_pframe: DEFAULT_MAX_DATAGRAM_FRAGS_PER_PFRAME,
            disable_still_refine: clamped_init_br < STILL_REFINE_MIN_BITRATE_KBPS,
        }));
        let config_ack_gate: Arc<Mutex<Option<Arc<ConfigAckGate>>>> = Arc::new(Mutex::new(None));
        let short_stream_tracker = Arc::new(VideoShortStreamTracker::new(2));
        let external_topology_epoch = cfg.shared_topology_epoch.is_some();
        let topology_epoch = cfg
            .shared_topology_epoch
            .unwrap_or_else(|| Arc::new(AtomicU32::new(cfg.topology_epoch.max(1))));
        let initial_config_id = 1u32;
        let config_id = Arc::new(AtomicU32::new(initial_config_id));
        let encoded_for_config = Arc::new(AtomicU64::new(0));
        let dropped_encode_frames = Arc::new(AtomicU64::new(0));
        let target_params = Arc::new(Mutex::new(TargetEncoderParams {
            codec: cfg.codec,
            max_width: cfg.width,
            max_height: cfg.height,
            fps: clamped_init_fps,
            bitrate_kbps: clamped_init_br,
            full_range: cfg.full_range,
            allow_hardware: cfg.allow_hardware,
        }));
        let stats = Arc::new(RwLock::new(HostVideoStats {
            active: true,
            codec: cfg.codec.as_str().to_string(),
            width: cfg.width,
            height: cfg.height,
            target_fps: clamped_init_fps,
            bitrate_kbps: clamped_init_br,
            active_config_id: initial_config_id,
            ..Default::default()
        }));
        let output = Arc::new(PendingOutputQueue::new());

        // Capture thread: initialize DXGI/WGC inside the dedicated thread so SetThreadDesktop/DPI stay thread-confined.
        let (cap_init_tx, cap_init_rx) =
            std::sync::mpsc::sync_channel::<Result<rd_core::DisplayInfo>>(1);
        let cap_backend_name = cfg.capture_backend.clone();
        let cap_display_id = cfg.display_id.clone();
        let cap_stop = Arc::clone(&stop);
        let cap_slot = Arc::clone(&raw_slot);
        let cap_switch = Arc::clone(&pending_display_switch);
        let cap_topo = Arc::clone(&topology_epoch);
        let cap_fkf = Arc::clone(&force_keyframe);
        let cap_deferred_kf = Arc::clone(&deferred_keyframe);
        let cap_drop_until_idr = Arc::clone(&drop_pframes_until_idr);
        let cap_last_kf_req = Arc::clone(&last_kf_request_at);
        let cap_net_fb = Arc::clone(&network_feedback);
        let cap_enc_for_cfg = Arc::clone(&encoded_for_config);
        let cap_stats = Arc::clone(&stats);
        let cap_params = Arc::clone(&target_params);
        let cap_reconf = Arc::clone(&reconfigure_needed);
        let cap_disable_refine = Arc::clone(&disable_still_refine);
        let cap_thread = std::thread::Builder::new()
            .name("rd-host-capture".into())
            .spawn(move || {
                let mut capture = match create_capture_backend(
                    &cap_backend_name,
                    cap_display_id.as_deref(),
                ) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = cap_init_tx.send(Err(RdError::Capture(format!(
                            "初始化主机采集后端 {cap_backend_name} 失败: {e}"
                        ))));
                        return;
                    }
                };
                let init_disp = capture.active_display();
                let mut active_rot = rotation_to_deg(init_disp.rotation);
                let _ = cap_init_tx.send(Ok(init_disp));

                let mut last_dirty = Instant::now();
                let mut last_forced_at = Instant::now() - Duration::from_secs(1);
                let mut had_any_frame = false;
                let mut still_refined = false;
                let mut last_tick = Instant::now();

                while !cap_stop.load(Ordering::Relaxed) {
                    if let Some(new_disp_id) = cap_switch.lock().take() {
                        match capture.switch_display(&new_disp_id) {
                            Ok(()) => {
                                let d = capture.active_display();
                                active_rot = rotation_to_deg(d.rotation);
                                if !external_topology_epoch {
                                    cap_topo.fetch_add(1, Ordering::Relaxed);
                                }
                                cap_enc_for_cfg.store(0, Ordering::Release);
                                cap_reconf.store(true, Ordering::Release);
                                cap_fkf.store(true, Ordering::Release);
                                had_any_frame = false;
                                still_refined = false;
                                last_forced_at = Instant::now() - Duration::from_secs(1);
                                info!(display = %d.id, width = d.width, height = d.height, "host capture switched display");
                            }
                            Err(e) => {
                                warn!(display = %new_disp_id, error = %e, "host switch_display failed");
                            }
                        }
                    }

                    let (fps, cur_br_kbps) = {
                        let p = cap_params.lock();
                        (
                            p.fps.clamp(MIN_PIPELINE_FPS, MAX_PIPELINE_FPS),
                            p.bitrate_kbps,
                        )
                    };
                    let interval = Duration::from_micros((1_000_000 / fps) as u64);

                    match capture.capture_frame() {
                        Ok(Some(frame)) => {
                            had_any_frame = true;
                            last_dirty = Instant::now();
                            still_refined = false;
                            let mut st = cap_stats.write();
                            st.captured_frames += 1;
                            drop(st);

                            let (lock, cv) = &*cap_slot;
                            let mut slot = lock.lock();
                            if slot.item.is_some() {
                                cap_stats.write().dropped_capture_frames += 1;
                            }
                            slot.item = Some((frame, false, active_rot));
                            cv.notify_one();
                        }
                        Ok(None) => {
                            let rtt_ms = cap_net_fb.lock().rtt_ms;
                            let promoted = promote_deferred_or_recovery_idr(
                                &cap_fkf,
                                &cap_deferred_kf,
                                &cap_drop_until_idr,
                                &cap_last_kf_req,
                                recovery_idr_cooldown_for_rtt(rtt_ms),
                            );
                            let need_forced_kf = !had_any_frame
                                || promoted
                                || cap_fkf.load(Ordering::Acquire)
                                || cap_enc_for_cfg.load(Ordering::Acquire) == 0;
                            if need_forced_kf {
                                let throttle = if !had_any_frame {
                                    Duration::ZERO
                                } else {
                                    Duration::from_millis(120)
                                };
                                if last_forced_at.elapsed() >= throttle {
                                    if let Ok(Some(frame)) = capture.capture_forced() {
                                        had_any_frame = true;
                                        last_forced_at = Instant::now();
                                        last_dirty = Instant::now();
                                        still_refined = false;
                                        let (lock, cv) = &*cap_slot;
                                        let mut slot = lock.lock();
                                        if slot.item.is_none() || cap_fkf.load(Ordering::Acquire) {
                                            slot.item = Some((frame, false, active_rot));
                                            cv.notify_one();
                                        }
                                        cap_stats.write().captured_frames += 1;
                                    }
                                }
                            } else if !still_refined
                                && last_dirty.elapsed() >= Duration::from_millis(150)
                                && !cap_disable_refine.load(Ordering::Acquire)
                                && cur_br_kbps >= STILL_REFINE_MIN_BITRATE_KBPS
                            {
                                if let Ok(Some(frame)) = capture.capture_forced() {
                                    still_refined = true;
                                    let (lock, cv) = &*cap_slot;
                                    let mut slot = lock.lock();
                                    if slot.item.is_none() {
                                        slot.item = Some((frame, true, active_rot));
                                        cv.notify_one();
                                    }
                                    let mut st = cap_stats.write();
                                    st.captured_frames += 1;
                                    st.still_refines += 1;
                                }
                            }
                        }
                        Err(CaptureError::AccessLost)
                        | Err(CaptureError::ResolutionChanged)
                        | Err(CaptureError::DeviceReset) => {
                            warn!("capture surface invalidated; attempting re-initialize");
                            if capture.initialize().is_ok() {
                                active_rot = rotation_to_deg(capture.active_display().rotation);
                                cap_enc_for_cfg.store(0, Ordering::Release);
                                cap_reconf.store(true, Ordering::Release);
                                cap_fkf.store(true, Ordering::Release);
                                had_any_frame = false;
                                still_refined = false;
                            } else {
                                std::thread::sleep(Duration::from_millis(80));
                            }
                        }
                        Err(CaptureError::ProtectedOrLocked) => {
                            cap_fkf.store(true, Ordering::Release);
                            if !had_any_frame || last_forced_at.elapsed() >= Duration::from_secs(1) {
                                if let Ok(Some(frame)) = capture.capture_forced() {
                                    had_any_frame = true;
                                    last_forced_at = Instant::now();
                                    let (lock, cv) = &*cap_slot;
                                    let mut slot = lock.lock();
                                    if slot.item.is_none() {
                                        slot.item = Some((frame, false, active_rot));
                                        cv.notify_one();
                                    }
                                    cap_stats.write().captured_frames += 1;
                                }
                            }
                            std::thread::sleep(Duration::from_millis(120));
                        }
                        Err(e) => {
                            warn!(error = %e, "capture_frame error");
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }

                    let elapsed = last_tick.elapsed();
                    if elapsed < interval {
                        std::thread::sleep(interval - elapsed);
                    }
                    last_tick = Instant::now();
                }

                capture.stop();
                let (lock, cv) = &*cap_slot;
                lock.lock().stop = true;
                cv.notify_all();
            })?;

        let active_disp = match cap_init_rx.recv_timeout(Duration::from_secs(6)) {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = cap_thread.join();
                return Err(e);
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                return Err(RdError::Capture("主机采集后端初始化超时".into()));
            }
        };

        let (init_w, init_h) = clamp_even_fit(
            active_disp.width,
            active_disp.height,
            cfg.width,
            cfg.height,
        );
        let mut init_enc_cfg = EncoderConfig::new(
            cfg.codec,
            init_w,
            init_h,
            clamped_init_fps,
            clamped_init_br,
        );
        init_enc_cfg.full_range = cfg.full_range;
        init_enc_cfg.allow_hardware = cfg.allow_hardware;

        // Encode thread: initialize Media Foundation / COM inside the dedicated thread so CoInitializeEx/CoUninitialize match.
        let (enc_init_tx, enc_init_rx) =
            std::sync::mpsc::sync_channel::<Result<(EncoderConfig, String, bool, Bytes)>>(1);
        let enc_stop = Arc::clone(&stop);
        let enc_slot = Arc::clone(&raw_slot);
        let enc_fkf = Arc::clone(&force_keyframe);
        let enc_deferred_kf = Arc::clone(&deferred_keyframe);
        let enc_drop_until_idr = Arc::clone(&drop_pframes_until_idr);
        let enc_last_kf_req = Arc::clone(&last_kf_request_at);
        let enc_bitrate = Arc::clone(&pending_bitrate);
        let enc_params = Arc::clone(&target_params);
        let enc_reconf = Arc::clone(&reconfigure_needed);
        let enc_disable_refine = Arc::clone(&disable_still_refine);
        let enc_net_fb = Arc::clone(&network_feedback);
        let enc_ack_gate = Arc::clone(&config_ack_gate);
        let enc_tracker = Arc::clone(&short_stream_tracker);
        let enc_topo = Arc::clone(&topology_epoch);
        let enc_cfg_id = Arc::clone(&config_id);
        let enc_for_cfg = Arc::clone(&encoded_for_config);
        let enc_stats = Arc::clone(&stats);
        let enc_out = Arc::clone(&output);
        let enc_drop = Arc::clone(&dropped_encode_frames);

        let enc_thread = std::thread::Builder::new()
            .name("rd-host-encode".into())
            .spawn(move || {
                let mut encoder = match create_video_encoder(init_enc_cfg) {
                    Ok(e) => e,
                    Err(err) => {
                        let _ = enc_init_tx.send(Err(err));
                        return;
                    }
                };
                let mut cur_cfg = encoder.config();
                let init_allow_refine = !enc_disable_refine.load(Ordering::Acquire)
                    && cur_cfg.bitrate_kbps >= STILL_REFINE_MIN_BITRATE_KBPS;
                encoder.set_still_refine_enabled(init_allow_refine);
                {
                    // Synchronize desired codec with the actual activated encoder codec
                    // so a fallback (e.g. AV1->HEVC or HEVC->H264) never triggers an infinite reconfigure loop.
                    enc_params.lock().codec = cur_cfg.codec;
                }
                let _ = enc_init_tx.send(Ok((
                    cur_cfg,
                    encoder.encoder_name().to_string(),
                    encoder.is_hardware(),
                    encoder.current_parameter_sets(),
                )));

                let mut frame_id_seq = 0u64;
                let mut fps_times: VecDeque<Instant> = VecDeque::with_capacity(160);
                let mut last_unacked_reemit_at = Instant::now();

                while !enc_stop.load(Ordering::Relaxed) {
                    let rtt_ms_now = enc_net_fb.lock().rtt_ms;
                    let cooldown_now = recovery_idr_cooldown_for_rtt(rtt_ms_now);
                    // Check whether any tracked background P-frame short stream timed out since last cycle.
                    if enc_tracker.take_timed_out_pframes() > 0 {
                        enc_drop_until_idr.store(true, Ordering::Release);
                        trigger_rate_limited_idr(
                            &enc_fkf,
                            &enc_deferred_kf,
                            &enc_last_kf_req,
                            cooldown_now,
                        );
                    } else {
                        let _ = promote_deferred_or_recovery_idr(
                            &enc_fkf,
                            &enc_deferred_kf,
                            &enc_drop_until_idr,
                            &enc_last_kf_req,
                            cooldown_now,
                        );
                    }

                    let next_item = {
                        let (lock, cv) = &*enc_slot;
                        let mut slot = lock.lock();
                        while slot.item.is_none() && !slot.stop && !enc_stop.load(Ordering::Relaxed)
                        {
                            let _ = cv.wait_for(&mut slot, Duration::from_millis(50));
                        }
                        if slot.stop || enc_stop.load(Ordering::Relaxed) {
                            None
                        } else {
                            slot.item.take()
                        }
                    };

                    let Some((frame, still_refine, rotation_deg)) = next_item else {
                        continue;
                    };

                    // Check dynamic bitrate change without full reset
                    let new_br = enc_bitrate.swap(0, Ordering::Relaxed);
                    if new_br > 0 && new_br != cur_cfg.bitrate_kbps {
                        if let Err(e) = encoder.set_bitrate(new_br) {
                            debug!(error = %e, "set_bitrate failed");
                        } else {
                            cur_cfg.bitrate_kbps = new_br;
                            enc_stats.write().bitrate_kbps = new_br;
                        }
                    }

                    // Keep still_refine gate synchronized with live ABR/congestion flag and bitrate.
                    let allow_refine = !enc_disable_refine.load(Ordering::Acquire)
                        && cur_cfg.bitrate_kbps >= STILL_REFINE_MIN_BITRATE_KBPS;
                    if encoder.still_refine_enabled() != allow_refine {
                        encoder.set_still_refine_enabled(allow_refine);
                    }

                    // Check target quality or source resolution changes.
                    // Decoupled from capture FPS: pure FPS/bitrate adjustments NEVER tear down/reconfigure MFT!
                    let desired = *enc_params.lock();
                    if cur_cfg.target_fps != desired.fps {
                        cur_cfg.target_fps = desired.fps;
                        enc_stats.write().target_fps = desired.fps;
                    }
                    let (target_w, target_h) = clamp_even_fit(
                        frame.width,
                        frame.height,
                        desired.max_width,
                        desired.max_height,
                    );
                    let need_reconf = enc_reconf.swap(false, Ordering::Acquire)
                        || cur_cfg.codec != desired.codec
                        || cur_cfg.width != target_w
                        || cur_cfg.height != target_h
                        || cur_cfg.full_range != desired.full_range;

                    if need_reconf {
                        let mut new_enc_cfg = EncoderConfig::new(
                            desired.codec,
                            target_w,
                            target_h,
                            desired.fps,
                            desired.bitrate_kbps,
                        );
                        new_enc_cfg.full_range = desired.full_range;
                        new_enc_cfg.allow_hardware = desired.allow_hardware;

                        let reconf_res: Result<()> = if cur_cfg.codec == desired.codec {
                            encoder.reconfigure(new_enc_cfg)
                        } else {
                            match create_video_encoder(new_enc_cfg) {
                                Ok(new_enc) => {
                                    encoder = new_enc;
                                    Ok(())
                                }
                                Err(e) => Err(e),
                            }
                        };

                        if let Err(e) = reconf_res {
                            warn!(error = %e, "encoder reconfigure failed; recreating");
                            if let Ok(new_enc) = create_video_encoder(new_enc_cfg) {
                                encoder = new_enc;
                            }
                        }
                        cur_cfg = encoder.config();
                        let allow_refine_post = !enc_disable_refine.load(Ordering::Acquire)
                            && cur_cfg.bitrate_kbps >= STILL_REFINE_MIN_BITRATE_KBPS;
                        encoder.set_still_refine_enabled(allow_refine_post);
                        enc_params.lock().codec = cur_cfg.codec;
                        let new_cfg_id = enc_cfg_id.fetch_add(1, Ordering::Relaxed) + 1;
                        enc_for_cfg.store(0, Ordering::Release);
                        enc_drop_until_idr.store(false, Ordering::Release);
                        enc_deferred_kf.store(false, Ordering::Release);
                        enc_fkf.store(true, Ordering::Release);
                        last_unacked_reemit_at = Instant::now();
                        if let Some(gate) = enc_ack_gate.lock().as_ref() {
                            gate.mark_config_sent(new_cfg_id);
                        }

                        let vcfg = pb::VideoConfig {
                            config_id: new_cfg_id,
                            codec: cur_cfg.codec.as_str().to_string(),
                            profile: "main".into(),
                            width: cur_cfg.width,
                            height: cur_cfg.height,
                            fps: cur_cfg.target_fps,
                            bitrate_kbps: cur_cfg.bitrate_kbps,
                            surface: "nv12".into(),
                            hardware: encoder.is_hardware(),
                            full_range: cur_cfg.full_range,
                            hdr: false,
                            parameter_sets: encoder.current_parameter_sets().to_vec(),
                            display_numeric_id: frame.display_numeric_id,
                            display_rotation: rotation_deg,
                            topology_epoch: enc_topo.load(Ordering::Relaxed),
                        };
                        enc_out.push_config(vcfg);

                        let mut st = enc_stats.write();
                        st.encoder_name = encoder.encoder_name().to_string();
                        st.hardware_encoding = encoder.is_hardware();
                        st.codec = cur_cfg.codec.as_str().to_string();
                        st.width = cur_cfg.width;
                        st.height = cur_cfg.height;
                        st.target_fps = cur_cfg.target_fps;
                        st.bitrate_kbps = cur_cfg.bitrate_kbps;
                        st.active_config_id = new_cfg_id;
                    }

                    // Before encoding a P-frame, pause if ConfigAckGate hasn't acked the active config yet
                    // (after its initial IDR was emitted) so we never advance frame_id_seq and create a gap!
                    let cfg_id_cur = enc_cfg_id.load(Ordering::Relaxed);
                    let pending_kf = enc_fkf.load(Ordering::Acquire);
                    if !pending_kf && enc_for_cfg.load(Ordering::Acquire) > 0 {
                        let waiting_ack = enc_ack_gate
                            .lock()
                            .as_ref()
                            .is_some_and(|g| !g.is_acked(cfg_id_cur));
                        if waiting_ack {
                            // Watchdog: if `VideoConfigAck` has not arrived for >= 1500ms (e.g. control
                            // packet delay during reconnect/switch), re-publish `VideoConfig` & force IDR.
                            if last_unacked_reemit_at.elapsed() >= Duration::from_millis(1500) {
                                last_unacked_reemit_at = Instant::now();
                                let vcfg = pb::VideoConfig {
                                    config_id: cfg_id_cur,
                                    codec: cur_cfg.codec.as_str().to_string(),
                                    profile: "main".into(),
                                    width: cur_cfg.width,
                                    height: cur_cfg.height,
                                    fps: cur_cfg.target_fps,
                                    bitrate_kbps: cur_cfg.bitrate_kbps,
                                    surface: "nv12".into(),
                                    hardware: encoder.is_hardware(),
                                    full_range: cur_cfg.full_range,
                                    hdr: false,
                                    parameter_sets: encoder.current_parameter_sets().to_vec(),
                                    display_numeric_id: frame.display_numeric_id,
                                    display_rotation: rotation_deg,
                                    topology_epoch: enc_topo.load(Ordering::Relaxed),
                                };
                                enc_out.push_config(vcfg);
                                enc_fkf.store(true, Ordering::Release);
                            } else {
                                continue;
                            }
                        } else if enc_drop_until_idr.load(Ordering::Acquire) {
                            let rtt_ms = enc_net_fb.lock().rtt_ms;
                            if !trigger_rate_limited_idr(
                                &enc_fkf,
                                &enc_deferred_kf,
                                &enc_last_kf_req,
                                recovery_idr_cooldown_for_rtt(rtt_ms),
                            ) {
                                // Still inside recovery IDR cooldown: skip encoding doomed P-frames.
                                continue;
                            }
                        }
                    }

                    let force_kf = enc_fkf.swap(false, Ordering::AcqRel);
                    let effective_still_refine = still_refine && allow_refine;
                    match encoder.encode_ex(
                        &frame,
                        EncodeRequest {
                            force_keyframe: force_kf,
                            still_refine: effective_still_refine,
                        },
                    ) {
                        Ok(Some(first_encoded)) => {
                            let mut batch = Vec::with_capacity(4);
                            batch.push(first_encoded);
                            // Drain any buffered outputs from async/sync MFT immediately to prevent +N frame lag.
                            for _ in 0..3 {
                                match encoder.drain_pending() {
                                    Ok(Some(extra)) => batch.push(extra),
                                    _ => break,
                                }
                            }

                            let mut saw_idr_in_batch = false;
                            for encoded in batch {
                                // If encoder internally downgraded codec (e.g. HW HEVC -> SW H.264), publish a matching VideoConfig first!
                                if encoded.codec != cur_cfg.codec {
                                    cur_cfg = encoder.config();
                                    enc_params.lock().codec = encoded.codec;
                                    let new_cfg_id =
                                        enc_cfg_id.fetch_add(1, Ordering::Relaxed) + 1;
                                    enc_for_cfg.store(0, Ordering::Release);
                                    if let Some(gate) = enc_ack_gate.lock().as_ref() {
                                        gate.mark_config_sent(new_cfg_id);
                                    }
                                    let vcfg = pb::VideoConfig {
                                        config_id: new_cfg_id,
                                        codec: encoded.codec.as_str().to_string(),
                                        profile: "main".into(),
                                        width: encoded.width,
                                        height: encoded.height,
                                        fps: cur_cfg.target_fps,
                                        bitrate_kbps: cur_cfg.bitrate_kbps,
                                        surface: "nv12".into(),
                                        hardware: encoder.is_hardware(),
                                        full_range: cur_cfg.full_range,
                                        hdr: false,
                                        parameter_sets: encoded.parameter_sets.to_vec(),
                                        display_numeric_id: frame.display_numeric_id,
                                        display_rotation: rotation_deg,
                                        topology_epoch: enc_topo.load(Ordering::Relaxed),
                                    };
                                    enc_out.push_config(vcfg);
                                    let mut st = enc_stats.write();
                                    st.encoder_name = encoder.encoder_name().to_string();
                                    st.hardware_encoding = encoder.is_hardware();
                                    st.codec = encoded.codec.as_str().to_string();
                                    st.active_config_id = new_cfg_id;
                                }

                                if encoded.is_keyframe {
                                    saw_idr_in_batch = true;
                                    enc_drop_until_idr.store(false, Ordering::Release);
                                    enc_deferred_kf.store(false, Ordering::Release);
                                } else if enc_drop_until_idr.load(Ordering::Acquire) {
                                    // Drop buffered P-frames while waiting for a fresh IDR without advancing frame_id_seq.
                                    enc_drop.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }

                                frame_id_seq += 1;
                                enc_for_cfg.fetch_add(1, Ordering::Release);

                                let now = Instant::now();
                                fps_times.push_back(now);
                                while fps_times
                                    .front()
                                    .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1))
                                {
                                    fps_times.pop_front();
                                }

                                let cfg_id_now = enc_cfg_id.load(Ordering::Relaxed);
                                let topo_now = enc_topo.load(Ordering::Relaxed);
                                let out_frame = OutgoingEncodedVideoFrame {
                                    config_id: cfg_id_now,
                                    frame_id: frame_id_seq,
                                    capture_timestamp: encoded.capture_ts_us,
                                    codec: encoded.codec,
                                    width: encoded.width,
                                    height: encoded.height,
                                    flags: encoded.wire_flags(),
                                    is_keyframe: encoded.is_keyframe,
                                    parameter_sets: if encoded.parameter_sets.is_empty() {
                                        encoder.current_parameter_sets()
                                    } else {
                                        encoded.parameter_sets.clone()
                                    },
                                    display_numeric_id: frame.display_numeric_id,
                                    display_rotation: rotation_deg,
                                    topology_epoch: topo_now,
                                    data: encoded.data,
                                    encode_us: encoded.encode_us,
                                };

                                let broke_chain = enc_out.push_frame(
                                    out_frame,
                                    &enc_drop,
                                    &enc_drop_until_idr,
                                );
                                if broke_chain {
                                    let rtt_ms = enc_net_fb.lock().rtt_ms;
                                    trigger_rate_limited_idr(
                                        &enc_fkf,
                                        &enc_deferred_kf,
                                        &enc_last_kf_req,
                                        recovery_idr_cooldown_for_rtt(rtt_ms),
                                    );
                                }

                                let mut st = enc_stats.write();
                                st.encoded_frames = frame_id_seq;
                                st.encode_fps = fps_times.len() as f32;
                                st.last_encode_ms = encoded.encode_us as f32 / 1000.0;
                                st.dropped_encode_frames = enc_drop.load(Ordering::Relaxed);
                            }

                            if force_kf && !saw_idr_in_batch {
                                // Encoder emitted buffered non-IDR frames; keep keyframe request active until actual IDR arrives.
                                enc_fkf.store(true, Ordering::Release);
                            }
                        }
                        Ok(None) => {
                            if force_kf {
                                enc_fkf.store(true, Ordering::Release);
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "host encode failed; forcing keyframe");
                            enc_fkf.store(true, Ordering::Release);
                        }
                    }
                }
                enc_stats.write().active = false;
            })?;

        let (eff_cfg, enc_name, enc_hw, init_ps) =
            match enc_init_rx.recv_timeout(Duration::from_secs(6)) {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    stop.store(true, Ordering::Relaxed);
                    let _ = cap_thread.join();
                    let _ = enc_thread.join();
                    return Err(e);
                }
                Err(_) => {
                    stop.store(true, Ordering::Relaxed);
                    return Err(RdError::Codec("主机视频编码器初始化超时".into()));
                }
            };

        let init_video_cfg = pb::VideoConfig {
            config_id: initial_config_id,
            codec: eff_cfg.codec.as_str().to_string(),
            profile: "main".into(),
            width: eff_cfg.width,
            height: eff_cfg.height,
            fps: eff_cfg.target_fps,
            bitrate_kbps: eff_cfg.bitrate_kbps,
            surface: "nv12".into(),
            hardware: enc_hw,
            full_range: eff_cfg.full_range,
            hdr: false,
            parameter_sets: init_ps.to_vec(),
            display_numeric_id: active_disp.numeric_id,
            display_rotation: rotation_to_deg(active_disp.rotation),
            topology_epoch: topology_epoch.load(Ordering::Relaxed),
        };
        {
            let mut st = stats.write();
            st.encoder_name = enc_name;
            st.hardware_encoding = enc_hw;
            st.codec = eff_cfg.codec.as_str().to_string();
            st.width = eff_cfg.width;
            st.height = eff_cfg.height;
            st.target_fps = eff_cfg.target_fps;
            st.bitrate_kbps = eff_cfg.bitrate_kbps;
        }
        output.push_config(init_video_cfg);

        Ok(Self {
            stop,
            raw_slot,
            force_keyframe,
            deferred_keyframe,
            drop_pframes_until_idr,
            last_kf_request_at,
            pending_bitrate,
            pending_display_switch,
            target_params,
            disable_still_refine,
            network_feedback,
            config_ack_gate,
            short_stream_tracker,
            topology_epoch,
            config_id,
            stats,
            output,
            dropped_encode_frames,
            capture_thread: Mutex::new(Some(cap_thread)),
            encode_thread: Mutex::new(Some(enc_thread)),
        })
    }

    pub fn request_keyframe(&self) {
        *self.last_kf_request_at.lock() = Instant::now();
        self.deferred_keyframe.store(false, Ordering::Release);
        self.force_keyframe.store(true, Ordering::Release);
    }

    /// Rate-limited keyframe request helper (returns `true` if a new IDR was scheduled immediately;
    /// if throttled, automatically defers and guarantees delivery as soon as `min_cooldown` expires).
    pub fn request_keyframe_rate_limited(&self, min_cooldown: Duration) -> bool {
        trigger_rate_limited_idr(
            &self.force_keyframe,
            &self.deferred_keyframe,
            &self.last_kf_request_at,
            min_cooldown,
        )
    }

    /// Dynamically updates encoder target bitrate (`80..=120_000` kbps) without MFT rebuild,
    /// AND synchronizes `target_params.bitrate_kbps` so future reconfigures never revert to stale high bitrates.
    pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) {
        let clamped = bitrate_kbps.clamp(MIN_PIPELINE_BITRATE_KBPS, MAX_PIPELINE_BITRATE_KBPS);
        {
            let mut p = self.target_params.lock();
            p.bitrate_kbps = clamped;
        }
        self.network_feedback.lock().target_bitrate_kbps = clamped;
        self.pending_bitrate.store(clamped, Ordering::Relaxed);
    }

    /// Dynamically updates capture pacing FPS (`2..=240`) without tearing down/reconfiguring MFT,
    /// emitting a new `VideoConfig`, or forcing an IDR burst.
    pub fn set_fps(&self, fps: u32) {
        let clamped = fps.clamp(MIN_PIPELINE_FPS, MAX_PIPELINE_FPS);
        self.target_params.lock().fps = clamped;
        self.stats.write().target_fps = clamped;
    }

    /// Updates quality targets cleanly:
    /// - FPS & bitrate adjust live with ZERO MFT reconfigure / `VideoConfig` / IDR overhead.
    /// - Encoder reconfigure + new `VideoConfig` + IDR trigger ONLY when the clamped encode
    ///   resolution (or codec/full_range) actually changes.
    pub fn set_quality(
        &self,
        max_width: u32,
        max_height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) {
        let clamped_fps = fps.clamp(MIN_PIPELINE_FPS, MAX_PIPELINE_FPS);
        let clamped_br = bitrate_kbps.clamp(MIN_PIPELINE_BITRATE_KBPS, MAX_PIPELINE_BITRATE_KBPS);
        {
            let mut p = self.target_params.lock();
            p.max_width = max_width;
            p.max_height = max_height;
            p.fps = clamped_fps;
            p.bitrate_kbps = clamped_br;
        }
        self.network_feedback.lock().target_bitrate_kbps = clamped_br;
        self.pending_bitrate.store(clamped_br, Ordering::Relaxed);
        self.stats.write().target_fps = clamped_fps;
    }

    /// Explicitly enables/disables static-screen `still_refine` frames (e.g. disabled by ABR under congestion/low bandwidth).
    pub fn set_still_refine_disabled(&self, disabled: bool) {
        self.disable_still_refine.store(disabled, Ordering::Release);
        self.network_feedback.lock().disable_still_refine = disabled;
    }

    /// Feeds live path RTT, bitrate target, dynamic datagram fragment cap, and `still_refine` gate
    /// into both the capture/encode pipeline and TX options (`tx_options()`).
    pub fn set_network_feedback(
        &self,
        rtt_ms: f32,
        target_bitrate_kbps: u32,
        max_datagram_frags: u16,
        disable_still_refine: bool,
    ) {
        let clamped_br =
            target_bitrate_kbps.clamp(MIN_PIPELINE_BITRATE_KBPS, MAX_PIPELINE_BITRATE_KBPS);
        let clamped_frags = max_datagram_frags.clamp(1, DEFAULT_MAX_DATAGRAM_FRAGS_PER_PFRAME);
        let effective_disable_refine =
            disable_still_refine || clamped_br < STILL_REFINE_MIN_BITRATE_KBPS;
        self.disable_still_refine
            .store(effective_disable_refine, Ordering::Release);
        let mut fb = self.network_feedback.lock();
        fb.rtt_ms = if rtt_ms.is_finite() && rtt_ms > 0.0 {
            rtt_ms
        } else {
            25.0
        };
        fb.target_bitrate_kbps = clamped_br;
        fb.max_datagram_frags_per_pframe = clamped_frags;
        fb.disable_still_refine = effective_disable_refine;
    }

    /// Builds current `VideoTxOptions` from live network feedback for `send_encoded_frame_hybrid_tracked`.
    pub fn tx_options(&self) -> VideoTxOptions {
        let fb = *self.network_feedback.lock();
        VideoTxOptions {
            rtt_ms: fb.rtt_ms,
            target_bitrate_kbps: fb.target_bitrate_kbps,
            max_datagram_frags_per_pframe: fb.max_datagram_frags_per_pframe,
            await_idr_peer_ack: false,
        }
    }

    /// Attaches the session's `ConfigAckGate` so the encoder pauses predicted P-frames while
    /// awaiting `VIDEO_CONFIG_ACK`, preventing `frame_id` gaps on config transitions.
    pub fn set_config_ack_gate(&self, gate: Arc<ConfigAckGate>) {
        *self.config_ack_gate.lock() = Some(gate);
    }

    /// Returns the shared `VideoShortStreamTracker` for `send_encoded_frame_hybrid_tracked`.
    pub fn short_stream_tracker(&self) -> Arc<VideoShortStreamTracker> {
        Arc::clone(&self.short_stream_tracker)
    }

    /// Flushes stale raw/encoded queued frames, cancels obsolete in-flight P-frame short streams,
    /// and schedules a rate-limited recovery IDR when needed.
    pub fn flush_stale_frames(&self) {
        {
            let (lock, _) = &*self.raw_slot;
            lock.lock().item = None;
        }
        let cancelled = self
            .short_stream_tracker
            .cancel_pending_pframes(VIDEO_STREAM_RESET_SUPERSEDED);
        let flushed = self
            .output
            .flush_stale(&self.dropped_encode_frames, &self.drop_pframes_until_idr);
        if flushed || cancelled > 0 {
            self.drop_pframes_until_idr.store(true, Ordering::Release);
            let rtt_ms = self.network_feedback.lock().rtt_ms;
            trigger_rate_limited_idr(
                &self.force_keyframe,
                &self.deferred_keyframe,
                &self.last_kf_request_at,
                recovery_idr_cooldown_for_rtt(rtt_ms),
            );
        }
    }

    /// Real send-queue age (ms): max of oldest queued encoded frame and oldest unacked in-flight
    /// video short stream, for Host ABR `QosObservation.send_queue_age_ms`.
    pub fn send_queue_age_ms(&self) -> f32 {
        let q_age = self.output.oldest_frame_age_ms();
        let stream_age = self.short_stream_tracker.oldest_in_flight_age_ms();
        q_age.max(stream_age)
    }

    /// Signals that a transmitted P-frame (or IDR stream) was dropped/aborted on the wire; halts
    /// further doomed P-frames and guarantees a rate-limited (or deferred-after-cooldown) recovery IDR.
    pub fn notify_tx_ref_chain_broken(&self) {
        self.drop_pframes_until_idr.store(true, Ordering::Release);
        let rtt_ms = self.network_feedback.lock().rtt_ms;
        trigger_rate_limited_idr(
            &self.force_keyframe,
            &self.deferred_keyframe,
            &self.last_kf_request_at,
            recovery_idr_cooldown_for_rtt(rtt_ms),
        );
    }

    /// Convenience hook to feed `send_encoded_frame_hybrid_tracked` results back into the pipeline.
    pub fn on_tx_outcome(&self, outcome: VideoTxOutcome) {
        if outcome == VideoTxOutcome::DroppedRefChain
            || self.short_stream_tracker.take_timed_out_pframes() > 0
        {
            self.notify_tx_ref_chain_broken();
        }
    }

    pub fn is_dropping_pframes_until_idr(&self) -> bool {
        self.drop_pframes_until_idr.load(Ordering::Acquire)
    }

    pub fn switch_display(&self, display_id: String) {
        *self.pending_display_switch.lock() = Some(display_id);
    }

    pub fn active_config_id(&self) -> u32 {
        self.config_id.load(Ordering::Relaxed)
    }

    pub fn topology_epoch(&self) -> u32 {
        self.topology_epoch.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> HostVideoStats {
        let mut st = self.stats.read().clone();
        st.dropped_encode_frames = self.dropped_encode_frames.load(Ordering::Relaxed);
        st
    }

    /// Waits for either a new `VideoConfig` or the next encoded video frame.
    pub async fn next_output(
        &self,
    ) -> (Option<pb::VideoConfig>, Option<OutgoingEncodedVideoFrame>) {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return (None, None);
            }
            let cfg = self.output.latest_config.lock().take();
            let frame = self.output.frames.lock().pop_front().map(|(f, _)| f);
            if cfg.is_some() || frame.is_some() {
                return (cfg, frame);
            }
            tokio::select! {
                _ = self.output.notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.short_stream_tracker
            .cancel_all(VIDEO_STREAM_RESET_SUPERSEDED);
        {
            let (lock, cv) = &*self.raw_slot;
            lock.lock().stop = true;
            cv.notify_all();
        }
        self.output.notify.notify_waiters();
        if let Some(h) = self.capture_thread.lock().take() {
            let _ = h.join();
        }
        if let Some(h) = self.encode_thread.lock().take() {
            let _ = h.join();
        }
    }
}

impl Drop for HostCaptureEncodeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_protocol::VIDEO_FLAG_KEYFRAME;

    fn mk_out_frame(frame_id: u64, is_keyframe: bool) -> OutgoingEncodedVideoFrame {
        OutgoingEncodedVideoFrame {
            config_id: 1,
            frame_id,
            capture_timestamp: frame_id * 33_000,
            codec: VideoCodec::H264,
            width: 640,
            height: 360,
            flags: if is_keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
            is_keyframe,
            parameter_sets: Bytes::new(),
            display_numeric_id: 0,
            display_rotation: 0,
            topology_epoch: 1,
            data: Bytes::from_static(&[0, 0, 0, 1, 0x41]),
            encode_us: 1000,
        }
    }

    #[test]
    fn pending_output_queue_overflow_halts_doomed_pframes_until_fresh_idr() {
        let q = PendingOutputQueue::new();
        let dropped = AtomicU64::new(0);
        let drop_until_idr = AtomicBool::new(false);

        // Fill queue with 3 P-frames
        assert!(!q.push_frame(mk_out_frame(2, false), &dropped, &drop_until_idr));
        assert!(!q.push_frame(mk_out_frame(3, false), &dropped, &drop_until_idr));
        assert!(!q.push_frame(mk_out_frame(4, false), &dropped, &drop_until_idr));
        assert!(!drop_until_idr.load(Ordering::Acquire));

        // 4th P-frame overflows -> clears stale P-frames, signals ref-chain break, halts further P-frames
        assert!(q.push_frame(mk_out_frame(5, false), &dropped, &drop_until_idr));
        assert!(drop_until_idr.load(Ordering::Acquire));
        assert!(q.frames.lock().is_empty());

        // Subsequent P-frame #6 is immediately halted without re-triggering break
        assert!(!q.push_frame(mk_out_frame(6, false), &dropped, &drop_until_idr));
        assert!(q.frames.lock().is_empty());

        // Fresh IDR #7 clears drop_pframes_until_idr and enqueues cleanly
        assert!(!q.push_frame(mk_out_frame(7, true), &dropped, &drop_until_idr));
        assert!(!drop_until_idr.load(Ordering::Acquire));
        assert_eq!(q.frames.lock().len(), 1);
        assert_eq!(q.frames.lock().front().unwrap().0.frame_id, 7);
    }
}
