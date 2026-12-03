use bytes::Bytes;
use parking_lot::{Condvar, Mutex, RwLock};
use rd_capture::{create_capture_backend, CaptureError, CapturedFrame};
use rd_codec::{create_video_encoder, EncodeRequest, EncoderConfig};
use rd_core::{DisplayRotation, RdError, Result, VideoCodec};
use rd_protocol::pb;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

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

struct PendingOutputQueue {
    latest_config: Mutex<Option<pb::VideoConfig>>,
    frames: Mutex<VecDeque<OutgoingEncodedVideoFrame>>,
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

    fn push_frame(&self, frame: OutgoingEncodedVideoFrame, dropped_counter: &AtomicU64) {
        let mut q = self.frames.lock();
        if frame.is_keyframe {
            if !q.is_empty() {
                dropped_counter.fetch_add(q.len() as u64, Ordering::Relaxed);
                q.clear();
            }
            q.push_back(frame);
        } else if q.len() >= 3 {
            if q.front().is_some_and(|f| f.is_keyframe) {
                // Never evict an unsent IDR keyframe waiting for TX or VideoConfigAck;
                // drop the newest P-frame instead so the initial/recovery IDR reaches the controller.
                dropped_counter.fetch_add(1, Ordering::Relaxed);
            } else {
                // Evict oldest predicted frame so encoder queue never bloats latency
                q.pop_front();
                dropped_counter.fetch_add(1, Ordering::Relaxed);
                q.push_back(frame);
            }
        } else {
            q.push_back(frame);
        }
        drop(q);
        self.notify.notify_one();
    }
}

pub struct HostCaptureEncodeHandle {
    stop: Arc<AtomicBool>,
    raw_slot: Arc<(Mutex<RawFrameSlot>, Condvar)>,
    force_keyframe: Arc<AtomicBool>,
    pending_bitrate: Arc<AtomicU32>,
    pending_display_switch: Arc<Mutex<Option<String>>>,
    target_params: Arc<Mutex<TargetEncoderParams>>,
    reconfigure_needed: Arc<AtomicBool>,
    topology_epoch: Arc<AtomicU32>,
    config_id: Arc<AtomicU32>,
    stats: Arc<RwLock<HostVideoStats>>,
    output: Arc<PendingOutputQueue>,
    dropped_encode_frames: Arc<AtomicU64>,
    capture_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    encode_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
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
        let pending_bitrate = Arc::new(AtomicU32::new(0));
        let pending_display_switch: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let reconfigure_needed = Arc::new(AtomicBool::new(false));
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
            fps: cfg.fps,
            bitrate_kbps: cfg.bitrate_kbps,
            full_range: cfg.full_range,
            allow_hardware: cfg.allow_hardware,
        }));
        let stats = Arc::new(RwLock::new(HostVideoStats {
            active: true,
            codec: cfg.codec.as_str().to_string(),
            width: cfg.width,
            height: cfg.height,
            target_fps: cfg.fps,
            bitrate_kbps: cfg.bitrate_kbps,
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
        let cap_enc_for_cfg = Arc::clone(&encoded_for_config);
        let cap_stats = Arc::clone(&stats);
        let cap_params = Arc::clone(&target_params);
        let cap_reconf = Arc::clone(&reconfigure_needed);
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

                    let fps = cap_params.lock().fps.clamp(5, 240);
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
                            let need_forced_kf = !had_any_frame
                                || cap_fkf.load(Ordering::Acquire)
                                || cap_enc_for_cfg.load(Ordering::Acquire) == 0;
                            if need_forced_kf {
                                let throttle = if !had_any_frame {
                                    Duration::ZERO
                                } else {
                                    Duration::from_millis(80)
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
                            had_any_frame = false;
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
        let mut init_enc_cfg =
            EncoderConfig::new(cfg.codec, init_w, init_h, cfg.fps, cfg.bitrate_kbps);
        init_enc_cfg.full_range = cfg.full_range;
        init_enc_cfg.allow_hardware = cfg.allow_hardware;

        // Encode thread: initialize Media Foundation / COM inside the dedicated thread so CoInitializeEx/CoUninitialize match.
        let (enc_init_tx, enc_init_rx) =
            std::sync::mpsc::sync_channel::<Result<(EncoderConfig, String, bool, Bytes)>>(1);
        let enc_stop = Arc::clone(&stop);
        let enc_slot = Arc::clone(&raw_slot);
        let enc_fkf = Arc::clone(&force_keyframe);
        let enc_bitrate = Arc::clone(&pending_bitrate);
        let enc_params = Arc::clone(&target_params);
        let enc_reconf = Arc::clone(&reconfigure_needed);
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

                while !enc_stop.load(Ordering::Relaxed) {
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

                    // Check target quality or source resolution changes
                    let desired = *enc_params.lock();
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
                        || cur_cfg.target_fps != desired.fps;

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
                        enc_params.lock().codec = cur_cfg.codec;
                        let new_cfg_id = enc_cfg_id.fetch_add(1, Ordering::Relaxed) + 1;
                        enc_for_cfg.store(0, Ordering::Release);
                        enc_fkf.store(true, Ordering::Release);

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

                    let force_kf = enc_fkf.swap(false, Ordering::AcqRel);
                    match encoder.encode_ex(
                        &frame,
                        EncodeRequest {
                            force_keyframe: force_kf,
                            still_refine,
                        },
                    ) {
                        Ok(Some(encoded)) => {
                            // If encoder internally downgraded codec (e.g. HW HEVC -> SW H.264), publish a matching VideoConfig first!
                            if encoded.codec != cur_cfg.codec {
                                cur_cfg = encoder.config();
                                enc_params.lock().codec = encoded.codec;
                                let new_cfg_id = enc_cfg_id.fetch_add(1, Ordering::Relaxed) + 1;
                                enc_for_cfg.store(0, Ordering::Release);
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

                            frame_id_seq += 1;
                            enc_for_cfg.fetch_add(1, Ordering::Release);
                            if force_kf && !encoded.is_keyframe {
                                // Encoder emitted a buffered non-IDR frame; keep keyframe request active until an actual IDR is emitted.
                                enc_fkf.store(true, Ordering::Release);
                            }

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

                            enc_out.push_frame(out_frame, &enc_drop);

                            let mut st = enc_stats.write();
                            st.encoded_frames = frame_id_seq;
                            st.encode_fps = fps_times.len() as f32;
                            st.last_encode_ms = encoded.encode_us as f32 / 1000.0;
                            st.dropped_encode_frames = enc_drop.load(Ordering::Relaxed);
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
            pending_bitrate,
            pending_display_switch,
            target_params,
            reconfigure_needed,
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
        self.force_keyframe.store(true, Ordering::Release);
    }

    pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) {
        self.pending_bitrate
            .store(bitrate_kbps.clamp(300, 120_000), Ordering::Relaxed);
    }

    pub fn set_quality(
        &self,
        max_width: u32,
        max_height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) {
        {
            let mut p = self.target_params.lock();
            p.max_width = max_width;
            p.max_height = max_height;
            p.fps = fps.clamp(5, 240);
            p.bitrate_kbps = bitrate_kbps.clamp(300, 120_000);
        }
        self.pending_bitrate
            .store(bitrate_kbps.clamp(300, 120_000), Ordering::Relaxed);
        self.reconfigure_needed.store(true, Ordering::Relaxed);
        self.force_keyframe.store(true, Ordering::Relaxed);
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
            let frame = self.output.frames.lock().pop_front();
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
