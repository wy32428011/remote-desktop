use parking_lot::Mutex;
use rd_audio::{check_datagram_audio_support, ControllerAudioPlayer};
use rd_clipboard::ClipboardSyncManager;
use rd_core::{
    unix_ms, DisplayInfo, QualityPresetId, RdError, ResolutionPreset, Result, SessionPermissions,
    VideoQualityLevel,
};
use rd_file_transfer::{
    prepare_incoming_receive, recv_file_stream, send_file_stream, IncomingTransferPlan,
    TransferProgress,
};
use rd_media::{DecodedReadyFrame, VideoRxConfig, VideoRxPipeline};
use rd_network::{stream, EndpointConnectTarget, PeerConnection, RecvStream, SendStream};
use rd_protocol::{
    pb, read_control_frame, ChannelId, ControlFrame, MessageType, PointerMotionDatagram,
    MAX_CLIPBOARD_BYTES, PROTOCOL_VERSION,
};
use rd_render::{NativeDisplayFit, NativeViewportConfig, NativeViewportHandle, RenderFrameInput, ViewportInputEvent};
use rd_storage::SessionHistoryRow;
use rd_telemetry::PathKind;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::events::SessionEvent;
use crate::node::SharedNodeCore;
use crate::state::{
    ConnectOptions, SessionFsmState, SessionRole, TransferUiItem,
};
use crate::wire::{caps_to_proto, display_from_proto, perms_from_proto, perms_to_proto};

pub struct ActiveControllerHandle {
    pub session_id: String,
    pub peer_id: String,
    pub session_epoch: Arc<AtomicU32>,
    pub stop: Arc<AtomicBool>,
    pub manual_disconnect: Arc<AtomicBool>,
    pub ctrl_tx: Mutex<mpsc::Sender<ControlFrame>>,
    pub input_tx: Mutex<mpsc::Sender<ViewportInputEvent>>,
    pub viewport: Mutex<Option<NativeViewportHandle>>,
    pub audio_player: Mutex<Option<ControllerAudioPlayer>>,
    pub conn: Mutex<Option<PeerConnection>>,
    pub pending_outgoing_files: Arc<Mutex<HashMap<u64, PathBuf>>>,
    pub pending_incoming_files: Arc<Mutex<HashMap<u64, pb::FileOffer>>>,
    pub active_incoming_plans: Arc<Mutex<HashMap<u64, IncomingTransferPlan>>>,
    pub received_frame_count: Arc<AtomicU64>,
    pub last_received_frame_id: Arc<AtomicU64>,
}

impl ActiveControllerHandle {
    pub fn send_control(&self, cf: ControlFrame) {
        let tx = self.ctrl_tx.lock().clone();
        let _ = tx.try_send(cf);
    }

    pub fn disconnect(&self) {
        self.manual_disconnect.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        let epoch = self.session_epoch.load(Ordering::Relaxed);
        if let Ok(cf) = ControlFrame::from_proto(
            MessageType::SessionStop,
            0,
            epoch,
            &pb::SessionStop {
                session_id: self.session_id.clone(),
                reason: "控制端主动断开连接".into(),
                revoke_resume: true,
            },
        ) {
            self.send_control(cf);
        }
        if let Some(vp) = self.viewport.lock().take() {
            vp.close();
        }
        if let Some(ap) = self.audio_player.lock().take() {
            ap.stop();
        }
        if let Some(conn) = self.conn.lock().take() {
            conn.close(0, b"controller disconnect");
        }
    }
}

fn quality_preset_from_str(s: &str) -> QualityPresetId {
    match s.trim().to_ascii_lowercase().as_str() {
        "ultra_low" => QualityPresetId::UltraLowBandwidth,
        "smooth" => QualityPresetId::Smooth,
        "balanced" => QualityPresetId::Balanced,
        "2k60" => QualityPresetId::Uhd2k60,
        "2k144" => QualityPresetId::HighRefresh144,
        "4k60" => QualityPresetId::Uhd4k60,
        "4k120" => QualityPresetId::Uhd4k120,
        _ => QualityPresetId::Hd60,
    }
}

struct ResolvedVideoTargets {
    resolution_mode: String,
    quality_level: String,
    /// `0` means host native resolution.
    wire_width: u32,
    /// `0` means host native resolution.
    wire_height: u32,
    /// Effective concrete width used for bitrate sizing & initial window hint.
    effective_width: u32,
    effective_height: u32,
    target_fps: u32,
    target_bitrate_kbps: u32,
    adaptive: bool,
    has_explicit_override: bool,
}

fn resolve_connect_video_targets(
    opts: &ConnectOptions,
    host_w: u32,
    host_h: u32,
    cfg_snap: &rd_core::AppConfig,
) -> ResolvedVideoTargets {
    let has_independent = opts.resolution_mode.is_some()
        || opts.quality_level.is_some()
        || opts.target_width.is_some()
        || opts.target_height.is_some()
        || opts.target_fps.is_some()
        || opts.target_bitrate_kbps.is_some()
        || opts.adaptive_bitrate.is_some();

    let adaptive = opts
        .adaptive_bitrate
        .unwrap_or(cfg_snap.video.adaptive_bitrate);

    if has_independent {
        let res_mode_str = opts
            .resolution_mode
            .as_deref()
            .unwrap_or(&cfg_snap.video.resolution_mode);
        let res_preset = ResolutionPreset::from_str_opt(res_mode_str);
        let (preset_w, preset_h) = res_preset.dimensions();

        let wire_w = opts.target_width.unwrap_or(preset_w);
        let wire_h = opts.target_height.unwrap_or(preset_h);
        let eff_w = if wire_w == 0 {
            host_w.clamp(640, 3840)
        } else {
            wire_w.min(host_w.max(640)).clamp(320, 3840)
        };
        let eff_h = if wire_h == 0 {
            host_h.clamp(360, 2160)
        } else {
            wire_h.min(host_h.max(360)).clamp(240, 2160)
        };

        let fps = opts.target_fps.unwrap_or(cfg_snap.video.fps).clamp(15, 240);
        let qual_str = opts
            .quality_level
            .as_deref()
            .unwrap_or(&cfg_snap.video.quality_level);
        let qual_lvl = VideoQualityLevel::from_str_opt(qual_str);
        let (_, rec_max_kbps) = qual_lvl.bitrate_for(eff_w, eff_h, fps);
        let target_br = opts
            .target_bitrate_kbps
            .filter(|&v| v > 0)
            .unwrap_or(rec_max_kbps)
            .clamp(400, 100_000);

        return ResolvedVideoTargets {
            resolution_mode: res_preset.as_str().to_string(),
            quality_level: qual_lvl.as_str().to_string(),
            wire_width: wire_w,
            wire_height: wire_h,
            effective_width: eff_w,
            effective_height: eff_h,
            target_fps: fps,
            target_bitrate_kbps: target_br,
            adaptive,
            has_explicit_override: true,
        };
    }

    let (w, h, fps, _, max_kbps) = quality_preset_from_str(&opts.quality_preset).target_spec();
    let res_mode = match h {
        2160 => "2160p",
        1440 => "1440p",
        1080 => "1080p",
        720 => "720p",
        540 => "540p",
        _ => "native",
    };
    let qual_lvl = if max_kbps <= 3000 {
        "low"
    } else if max_kbps <= 7000 {
        "standard"
    } else if max_kbps <= 18000 {
        "high"
    } else {
        "ultra"
    };
    ResolvedVideoTargets {
        resolution_mode: res_mode.to_string(),
        quality_level: qual_lvl.to_string(),
        wire_width: w,
        wire_height: h,
        effective_width: w.min(host_w.max(640)),
        effective_height: h.min(host_h.max(360)),
        target_fps: fps,
        target_bitrate_kbps: max_kbps.min(cfg_snap.video.max_bitrate_kbps.max(max_kbps)),
        adaptive,
        has_explicit_override: false,
    }
}

fn parse_target(opts: &ConnectOptions) -> Result<EndpointConnectTarget> {
    let relays: Vec<rd_network::RelayUrl> = opts
        .relay_urls
        .iter()
        .filter_map(|u| u.parse().ok())
        .collect();
    let addrs: Vec<SocketAddr> = opts
        .direct_addrs
        .iter()
        .filter_map(|a| a.parse().ok())
        .collect();
    EndpointConnectTarget::parse(&opts.endpoint_id, &relays, &addrs)
}

fn viewport_input_to_proto(
    ev: &ViewportInputEvent,
    seq_fallback: u64,
    default_disp: u32,
    default_topo: u32,
) -> Option<pb::InputEvent> {
    match ev {
        ViewportInputEvent::Key {
            scancode,
            extended,
            pressed,
        } => Some(pb::InputEvent {
            pointer_seq: seq_fallback,
            topology_epoch: default_topo,
            display_numeric_id: default_disp,
            kind: Some(pb::input_event::Kind::Key(pb::KeyEvent {
                scancode: *scancode as u32,
                extended: *extended,
                pressed: *pressed,
            })),
        }),
        ViewportInputEvent::MouseButton {
            button,
            pressed,
            display_numeric_id,
            x_norm,
            y_norm,
            pointer_seq,
            topology_epoch,
        } => Some(pb::InputEvent {
            pointer_seq: *pointer_seq,
            topology_epoch: *topology_epoch,
            display_numeric_id: *display_numeric_id,
            kind: Some(pb::input_event::Kind::MouseButton(pb::MouseButtonEvent {
                button: *button,
                pressed: *pressed,
                x_norm: *x_norm,
                y_norm: *y_norm,
                has_coords: true,
            })),
        }),
        ViewportInputEvent::MouseMoveRel { dx, dy } => Some(pb::InputEvent {
            pointer_seq: seq_fallback,
            topology_epoch: default_topo,
            display_numeric_id: default_disp,
            kind: Some(pb::input_event::Kind::MouseRel(pb::MouseRelativeMove {
                dx: *dx,
                dy: *dy,
            })),
        }),
        ViewportInputEvent::MouseWheel { dx, dy } => Some(pb::InputEvent {
            pointer_seq: seq_fallback,
            topology_epoch: default_topo,
            display_numeric_id: default_disp,
            kind: Some(pb::input_event::Kind::MouseWheel(pb::MouseWheelEvent {
                dx: *dx as i32,
                dy: *dy as i32,
            })),
        }),
        ViewportInputEvent::UnicodeText(text) => Some(pb::InputEvent {
            pointer_seq: seq_fallback,
            topology_epoch: default_topo,
            display_numeric_id: default_disp,
            kind: Some(pb::input_event::Kind::UnicodeText(pb::UnicodeTextEvent {
                text: text.clone(),
            })),
        }),
        ViewportInputEvent::SystemShortcut(sc) => Some(pb::InputEvent {
            pointer_seq: seq_fallback,
            topology_epoch: default_topo,
            display_numeric_id: default_disp,
            kind: Some(pb::input_event::Kind::SystemShortcut(
                pb::SystemShortcutEvent { shortcut: *sc },
            )),
        }),
        _ => None,
    }
}

pub type FrameHook = Arc<dyn Fn(&DecodedReadyFrame) + Send + Sync>;

pub async fn run_controller_session(
    core: Arc<SharedNodeCore>,
    opts: ConnectOptions,
    on_frame_for_test: Option<FrameHook>,
) -> Result<Arc<ActiveControllerHandle>> {
    let target = parse_target(&opts)?;
    let cfg_snap = core.config.read().clone();
    let local_id = core
        .local_identity
        .read()
        .clone()
        .ok_or_else(|| RdError::Network("本地网络节点尚未启动".into()))?;

    core.set_session_state(
        SessionFsmState::Connecting,
        SessionRole::Controller,
        "",
        0,
        &opts.endpoint_id,
        "",
        SessionPermissions::default(),
        Vec::new(),
        0,
        false,
        "连接中...",
    );

    let last_rx_frame_id = Arc::new(AtomicU64::new(0));
    let received_frame_count = Arc::new(AtomicU64::new(0));

    let manual_disconnect = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let session_epoch_arc = Arc::new(AtomicU32::new(0));
    let (dummy_ctrl_tx, _) = mpsc::channel(64);
    let (dummy_in_tx, _) = mpsc::channel(128);

    let active_handle = Arc::new(ActiveControllerHandle {
        session_id: String::new(),
        peer_id: opts.endpoint_id.clone(),
        session_epoch: Arc::clone(&session_epoch_arc),
        stop: Arc::clone(&stop),
        manual_disconnect: Arc::clone(&manual_disconnect),
        ctrl_tx: Mutex::new(dummy_ctrl_tx.clone()),
        input_tx: Mutex::new(dummy_in_tx),
        viewport: Mutex::new(None),
        audio_player: Mutex::new(None),
        conn: Mutex::new(None),
        pending_outgoing_files: Arc::new(Mutex::new(HashMap::new())),
        pending_incoming_files: Arc::new(Mutex::new(HashMap::new())),
        active_incoming_plans: Arc::new(Mutex::new(HashMap::new())),
        received_frame_count: Arc::clone(&received_frame_count),
        last_received_frame_id: Arc::clone(&last_rx_frame_id),
    });

    // 1. Establish initial connection & complete AuthResult BEFORE spawning viewport and sending SessionStart,
    // so the Win32 D3D11 viewport is live and ready before the host starts emitting VideoConfig / IDR frames.
    let first_conn = core.network.connect(target.clone()).await?;
    let (
        mut ctrl_send,
        ctrl_recv,
        auth_ok,
        host_hello,
        displays,
    ) = perform_controller_auth_handshake(
        &core,
        &first_conn,
        &local_id,
        &opts,
        None,
    )
    .await?;

    let session_id = auth_ok.session_id.clone();
    let mut epoch = auth_ok.session_epoch;
    session_epoch_arc.store(epoch, Ordering::Release);
    let mut resume_token = auth_ok.resume_token.clone();
    let prev_session_id = session_id.clone();

    let mut granted = auth_ok
        .granted_permissions
        .as_ref()
        .map(perms_from_proto)
        .unwrap_or_default();

    let mut active_disp_num = host_hello.active_display_numeric_id;
    let init_w = displays
        .iter()
        .find(|d| d.numeric_id == active_disp_num)
        .map(|d| d.width)
        .unwrap_or(1920);
    let init_h = displays
        .iter()
        .find(|d| d.numeric_id == active_disp_num)
        .map(|d| d.height)
        .unwrap_or(1080);

    let resolved_video = resolve_connect_video_targets(&opts, init_w, init_h, &cfg_snap);

    let (input_tx, input_rx) = mpsc::channel::<ViewportInputEvent>(256);
    *active_handle.input_tx.lock() = input_tx.clone();

    let kf_trigger = Arc::new(AtomicBool::new(false));
    let mut viewport_opt: Option<NativeViewportHandle> = None;
    if !opts.headless_viewport {
        let in_tx_cb = input_tx.clone();
        let kf_cb = Arc::clone(&kf_trigger);
        let stop_cb = Arc::clone(&manual_disconnect);
        let title = if host_hello.device_name.is_empty() {
            format!("RemoteDesktop — {}", &opts.endpoint_id[..opts.endpoint_id.len().min(10)])
        } else {
            format!("RemoteDesktop — {}", host_hello.device_name)
        };
        let vp = NativeViewportHandle::spawn(
            NativeViewportConfig {
                title,
                initial_width: resolved_video.effective_width.clamp(640, 3840),
                initial_height: resolved_video.effective_height.clamp(360, 2160),
                display_numeric_id: active_disp_num,
                topology_epoch: 1,
                view_only: granted.is_view_only(),
                cas_sharpening: opts.cas_sharpening,
                fit_mode: NativeDisplayFit::Fit,
                borderless_fullscreen: false,
            },
            Arc::new(move |ev| {
                let _ = in_tx_cb.try_send(ev);
            }),
            Arc::new(move || {
                kf_cb.store(true, Ordering::Relaxed);
            }),
            Arc::new(move || {
                stop_cb.store(true, Ordering::Relaxed);
            }),
        )?;
        viewport_opt = Some(vp);
    }

    // 2. Now that NativeViewport is live, send SessionStart so host emits VideoConfig(1) & IDR immediately.
    if let Err(e) = send_controller_session_start(
        &mut ctrl_send,
        &auth_ok,
        &host_hello,
        &cfg_snap,
        &resolved_video,
        None,
    )
    .await
    {
        if let Some(vp) = viewport_opt.take() {
            vp.close();
        }
        first_conn.close(16, b"session start send failed");
        return Err(e);
    }

    {
        let mut snap = core.snapshot.write();
        snap.resolution_mode = resolved_video.resolution_mode.clone();
        snap.quality_level = resolved_video.quality_level.clone();
        snap.target_width = resolved_video.wire_width;
        snap.target_height = resolved_video.wire_height;
        snap.target_fps = resolved_video.target_fps;
        snap.target_bitrate_kbps = resolved_video.target_bitrate_kbps;
        snap.adaptive_bitrate = resolved_video.adaptive;
        snap.cas_sharpening = opts.cas_sharpening.clamp(0.0, 1.0);
    }

    // Optional audio player (spawned asynchronously so WASAPI init never blocks VideoConfigAck / first frame!)
    let audio_player_opt: Option<ControllerAudioPlayer> = None;
    let audio_status = if granted.receive_audio
        && !opts.headless_viewport
        && !core.headless_audio.load(Ordering::Relaxed)
    {
        "音频初始化中...".to_string()
    } else {
        "未开启".to_string()
    };
    let audio_available = false;

    // Store mutable handle into `SharedNodeCore`
    let handle_box = Arc::new(ActiveControllerHandle {
        session_id: session_id.clone(),
        peer_id: opts.endpoint_id.clone(),
        session_epoch: Arc::clone(&session_epoch_arc),
        stop: Arc::clone(&stop),
        manual_disconnect: Arc::clone(&manual_disconnect),
        ctrl_tx: Mutex::new(dummy_ctrl_tx.clone()),
        input_tx: Mutex::new(input_tx),
        viewport: Mutex::new(viewport_opt),
        audio_player: Mutex::new(audio_player_opt),
        conn: Mutex::new(Some(first_conn.clone())),
        pending_outgoing_files: Arc::clone(&active_handle.pending_outgoing_files),
        pending_incoming_files: Arc::clone(&active_handle.pending_incoming_files),
        active_incoming_plans: Arc::clone(&active_handle.active_incoming_plans),
        received_frame_count: Arc::clone(&received_frame_count),
        last_received_frame_id: Arc::clone(&last_rx_frame_id),
    });
    *core.controller_handle.lock() = Some(Arc::clone(&handle_box));

    if granted.receive_audio && !opts.headless_viewport && !core.headless_audio.load(Ordering::Relaxed)
    {
        let aud_conn = first_conn.clone();
        let aud_handle = Arc::clone(&handle_box);
        let aud_core = Arc::clone(&core);
        let aud_sid = session_id.clone();
        let frame_dur_ms = cfg_snap.audio.frame_duration_ms;
        tokio::spawn(async move {
            if let Err(msg) = check_datagram_audio_support(&aud_conn) {
                let mut snap = aud_core.snapshot.write();
                if snap.session_id == aud_sid {
                    snap.audio_available = false;
                    snap.audio_status = msg.clone();
                }
                drop(snap);
                aud_core.emit(SessionEvent::AudioNotice {
                    available: false,
                    message: msg,
                });
                return;
            }
            let res = tokio::task::spawn_blocking(move || {
                ControllerAudioPlayer::start(frame_dur_ms, epoch)
            })
            .await;
            match res {
                Ok(Ok(player)) => {
                    if aud_handle.stop.load(Ordering::Relaxed) {
                        player.stop();
                        return;
                    }
                    *aud_handle.audio_player.lock() = Some(player);
                    let mut snap = aud_core.snapshot.write();
                    if snap.session_id == aud_sid {
                        snap.audio_available = true;
                        snap.audio_status = "Opus 48kHz 播放中".into();
                    }
                }
                Ok(Err(rd_audio::AudioAvailability::DeviceUnavailable(msg)))
                | Ok(Err(rd_audio::AudioAvailability::DisabledNoDatagram(msg))) => {
                    let mut snap = aud_core.snapshot.write();
                    if snap.session_id == aud_sid {
                        snap.audio_available = false;
                        snap.audio_status = msg.clone();
                    }
                    drop(snap);
                    aud_core.emit(SessionEvent::AudioNotice {
                        available: false,
                        message: msg,
                    });
                }
                _ => {}
            }
        });
    }
    core.set_session_state(
        SessionFsmState::Active,
        SessionRole::Controller,
        &session_id,
        epoch,
        &opts.endpoint_id,
        &host_hello.device_name,
        granted,
        displays.clone(),
        active_disp_num,
        audio_available,
        &audio_status,
    );

    // Spawn supervisor task maintaining active session + up to 30s seamless resume reconnect
    let sup_core = Arc::clone(&core);
    let sup_handle = Arc::clone(&handle_box);
    let sup_opts = opts.clone();
    let sup_cfg = cfg_snap.clone();
    let sup_local = local_id.clone();
    let sup_target = target;
    let sup_displays = displays;
    let sup_kf_trigger = kf_trigger;
    let sup_on_frame = on_frame_for_test;

    tokio::spawn(async move {
        let input_rx_shared = Arc::new(tokio::sync::Mutex::new(input_rx));
        let mut cur_conn = first_conn;
        let mut cur_send = ctrl_send;
        let mut cur_recv = ctrl_recv;
        let mut cur_displays = sup_displays;
        let mut cur_host_name = host_hello.device_name;
        let clipboard_mgr = Arc::new(ClipboardSyncManager::default());
        clipboard_mgr.seed_initial_sequence();
        let started_at_ms = unix_ms() as i64;
        let started_instant = Instant::now();
        let mut final_path_label;

        loop {
            sup_core.telemetry.reset_session();
            sup_core.telemetry.update_with(|s| {
                s.session_id = session_id.clone();
                s.session_epoch = epoch;
            });
            sup_core.set_session_state(
                SessionFsmState::Active,
                SessionRole::Controller,
                &session_id,
                epoch,
                &sup_opts.endpoint_id,
                &cur_host_name,
                granted,
                cur_displays.clone(),
                active_disp_num,
                audio_available,
                &audio_status,
            );

            let drop_reason = drive_single_controller_connection(
                Arc::clone(&sup_core),
                Arc::clone(&sup_handle),
                cur_conn.clone(),
                cur_send,
                cur_recv,
                epoch,
                &session_id,
                &mut granted,
                &mut cur_displays,
                &mut active_disp_num,
                Arc::clone(&input_rx_shared),
                Arc::clone(&sup_kf_trigger),
                Arc::clone(&clipboard_mgr),
                sup_on_frame.clone(),
            )
            .await;

            final_path_label = sup_core
                .network
                .get_metrics(&cur_conn)
                .active_path_kind
                .label()
                .to_string();

            if sup_handle.manual_disconnect.load(Ordering::Relaxed)
                || sup_handle.stop.load(Ordering::Relaxed)
                || !sup_cfg.network.reconnect_enabled
                || resume_token.is_empty()
            {
                break;
            }

            // Attempt seamless reconnect within 30s window
            info!(reason = %drop_reason, session_id = %session_id, "connection dropped; entering 30s SessionResume reconnect loop");
            sup_core.set_session_state(
                SessionFsmState::Reconnecting,
                SessionRole::Controller,
                &session_id,
                epoch,
                &sup_opts.endpoint_id,
                &cur_host_name,
                granted,
                cur_displays.clone(),
                active_disp_num,
                audio_available,
                "30s 断线重连中...",
            );

            let deadline =
                Instant::now() + Duration::from_millis(sup_cfg.network.reconnect_window_ms.min(30_000));
            let mut reconnected = None;
            while Instant::now() < deadline && !sup_handle.manual_disconnect.load(Ordering::Relaxed) {
                if let Ok(new_conn) = sup_core.network.connect(sup_target.clone()).await {
                    let resume_info = (
                        prev_session_id.as_str(),
                        resume_token.as_str(),
                        sup_handle.last_received_frame_id.load(Ordering::Relaxed),
                    );
                    match perform_controller_auth_handshake(
                        &sup_core,
                        &new_conn,
                        &sup_local,
                        &sup_opts,
                        Some(resume_info),
                    )
                    .await
                    {
                        Ok((mut s, r, ar, hh, disps)) => {
                            let resume_resolved =
                                resolve_connect_video_targets(&sup_opts, init_w, init_h, &sup_cfg);
                            match send_controller_session_start(
                                &mut s,
                                &ar,
                                &hh,
                                &sup_cfg,
                                &resume_resolved,
                                Some(resume_info),
                            )
                            .await
                            {
                                Ok(()) => {
                                    reconnected = Some((new_conn, s, r, ar, hh, disps));
                                    break;
                                }
                                Err(e) => {
                                    warn!(error = %e, "SessionResume send_start failed");
                                    new_conn.close(20, b"resume start failed");
                                }
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "SessionResume handshake attempt failed");
                            new_conn.close(20, b"resume failed");
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(900)).await;
            }

            let Some((new_conn, new_send, new_recv, new_auth, new_hh, new_disps)) = reconnected
            else {
                break;
            };

            // Verify monotonic epoch bump!
            if new_auth.session_epoch <= epoch {
                warn!(
                    old = epoch,
                    new = new_auth.session_epoch,
                    "host returned non-monotonic epoch on resume; aborting"
                );
                new_conn.close(21, b"non-monotonic epoch");
                break;
            }
            epoch = new_auth.session_epoch;
            sup_handle.session_epoch.store(epoch, Ordering::Release);
            resume_token = new_auth.resume_token;
            if let Some(p) = new_auth.granted_permissions.as_ref() {
                granted = perms_from_proto(p);
            }
            cur_host_name = new_hh.device_name;
            cur_displays = new_disps;
            *sup_handle.conn.lock() = Some(new_conn.clone());
            if let Some(ap) = sup_handle.audio_player.lock().as_ref() {
                ap.set_epoch(epoch);
            }
            if let Some(vp) = sup_handle.viewport.lock().as_ref() {
                vp.clear_for_new_config(active_disp_num, 1);
            }
            cur_conn = new_conn;
            cur_send = new_send;
            cur_recv = new_recv;
        }

        // Cleanup
        sup_handle.stop.store(true, Ordering::Relaxed);
        if let Some(vp) = sup_handle.viewport.lock().take() {
            vp.close();
        }
        if let Some(ap) = sup_handle.audio_player.lock().take() {
            ap.stop();
        }
        if let Some(c) = sup_handle.conn.lock().take() {
            c.close(0, b"session ended");
        }
        if sup_core
            .controller_handle
            .lock()
            .as_ref()
            .is_some_and(|h| h.session_id == session_id)
        {
            *sup_core.controller_handle.lock() = None;
        }

        let _ = sup_core.storage.record_session_history(&SessionHistoryRow {
            id: 0,
            session_id: session_id.clone(),
            peer_id: sup_opts.endpoint_id.clone(),
            peer_name: cur_host_name,
            direction: "outbound".into(),
            path_kind: final_path_label,
            started_at: started_at_ms,
            duration_ms: started_instant.elapsed().as_millis() as i64,
            result: "closed".into(),
        });

        sup_core.set_session_state(
            SessionFsmState::Closed,
            SessionRole::None,
            &session_id,
            epoch,
            &sup_opts.endpoint_id,
            "",
            SessionPermissions::default(),
            Vec::new(),
            0,
            false,
            "会话已关闭",
        );
    });

    Ok(handle_box)
}

async fn perform_controller_auth_handshake(
    _core: &SharedNodeCore,
    conn: &PeerConnection,
    local_id: &rd_core::DeviceIdentity,
    opts: &ConnectOptions,
    resume_info: Option<(&str, &str, u64)>,
) -> Result<(
    SendStream,
    RecvStream,
    pb::AuthResult,
    pb::HostHello,
    Vec<DisplayInfo>,
)> {
    let (mut ctrl_send, mut ctrl_recv) = conn
        .open_channel_bi(ChannelId::SessionControl, 0)
        .await?;

    let client_hello = pb::ClientHello {
        protocol_version: PROTOCOL_VERSION as u32,
        client_endpoint_id: local_id.endpoint_id.clone(),
        device_name: local_id.device_name.clone(),
        platform: local_id.platform.clone(),
        role: "controller".into(),
        capabilities: Some(caps_to_proto(&local_id.capabilities)),
    };
    stream::send_control(
        &mut ctrl_send,
        &ControlFrame::from_proto(MessageType::ClientHello, 1, 0, &client_hello)?,
    )
    .await?;

    let hh_frame = read_control_frame(&mut ctrl_recv, |_, mt, _, _| {
        if mt != MessageType::HostHello {
            return Err(RdError::Protocol("期望 HostHello".into()));
        }
        Ok(())
    })
    .await?;
    let host_hello: pb::HostHello = hh_frame.decode_proto()?;
    let displays: Vec<DisplayInfo> = host_hello.displays.iter().map(display_from_proto).collect();

    let (auth_method, prev_sid, res_tok) = if let Some((sid, tok, _)) = resume_info {
        ("resume".to_string(), sid.to_string(), tok.to_string())
    } else {
        (opts.auth_method.clone(), String::new(), String::new())
    };
    let auth_req = pb::AuthRequest {
        auth_method,
        invite_id: opts.invite_id.clone(),
        invite_token: opts.invite_token.clone(),
        password: opts.password.clone(),
        resume_token: res_tok,
        previous_session_id: prev_sid,
        requested_preset: opts.requested_preset.clone(),
        requested_permissions: opts.requested_permissions.as_ref().map(perms_to_proto),
    };
    stream::send_control(
        &mut ctrl_send,
        &ControlFrame::from_proto(MessageType::AuthRequest, 2, 0, &auth_req)?,
    )
    .await?;

    let ar_frame = tokio::time::timeout(
        Duration::from_secs(48),
        read_control_frame(&mut ctrl_recv, |_, mt, _, _| {
            if mt != MessageType::AuthResult {
                return Err(RdError::Protocol("期望 AuthResult".into()));
            }
            Ok(())
        }),
    )
    .await
    .map_err(|_| RdError::Timeout("等待对端认证结果超时".into()))??;
    let auth_res: pb::AuthResult = ar_frame.decode_proto()?;
    if !auth_res.accepted {
        return Err(RdError::Auth(auth_res.reason));
    }

    Ok((ctrl_send, ctrl_recv, auth_res, host_hello, displays))
}

async fn send_controller_session_start(
    ctrl_send: &mut SendStream,
    auth_res: &pb::AuthResult,
    host_hello: &pb::HostHello,
    cfg_snap: &rd_core::AppConfig,
    resolved: &ResolvedVideoTargets,
    resume_info: Option<(&str, &str, u64)>,
) -> Result<()> {
    let epoch = auth_res.session_epoch;
    if let Some((sid, tok, last_fid)) = resume_info {
        let msg = pb::SessionResume {
            session_id: sid.into(),
            resume_token: tok.into(),
            last_received_frame_id: last_fid,
        };
        stream::send_control(
            ctrl_send,
            &ControlFrame::from_proto(MessageType::SessionResume, 3, epoch, &msg)?,
        )
        .await?;
    } else {
        let msg = pb::SessionStart {
            session_id: auth_res.session_id.clone(),
            preferred_display_numeric_id: host_hello.active_display_numeric_id,
            requested_width: resolved.wire_width,
            requested_height: resolved.wire_height,
            requested_fps: resolved.target_fps,
            requested_bitrate_kbps: resolved.target_bitrate_kbps,
            prefer_view_only: auth_res
                .granted_permissions
                .as_ref()
                .map(|p| !p.control_mouse && !p.control_keyboard)
                .unwrap_or(false),
            audio_config: Some(pb::AudioConfig {
                enabled: cfg_snap.audio.enabled,
                microphone_enabled: false,
                codec: "opus".into(),
                sample_rate: 48_000,
                channels: 2,
                frame_duration_ms: cfg_snap.audio.frame_duration_ms,
                bitrate_kbps: 64,
            }),
        };
        stream::send_control(
            ctrl_send,
            &ControlFrame::from_proto(MessageType::SessionStart, 3, epoch, &msg)?,
        )
        .await?;

        // Immediately propagate explicit independent video targets & ABR toggle so the host
        // AbrController applies the exact user choice (especially `adaptive = false` or native 2K/4K).
        if resolved.has_explicit_override || !resolved.adaptive {
            let sq = pb::SetQuality {
                preset_id: format!(
                    "{}:{}:{}fps",
                    resolved.resolution_mode, resolved.quality_level, resolved.target_fps
                ),
                max_width: resolved.wire_width,
                max_height: resolved.wire_height,
                target_fps: resolved.target_fps,
                max_bitrate_kbps: resolved.target_bitrate_kbps,
                adaptive: resolved.adaptive,
            };
            stream::send_control(
                ctrl_send,
                &ControlFrame::from_proto(MessageType::SetQuality, 4, epoch, &sq)?,
            )
            .await?;
        }
    }
    Ok(())
}

async fn send_reliable_input_frame(
    conn: &PeerConnection,
    kb: &mut SendStream,
    session_epoch: u32,
    cf: &ControlFrame,
) -> bool {
    if stream::send_control(kb, cf).await.is_ok() {
        return true;
    }
    warn!("Channel 1 input stream write failed; attempting to reopen");
    match conn
        .open_channel_uni(ChannelId::KeyboardButton, session_epoch)
        .await
    {
        Ok(new_s) => {
            *kb = new_s;
            stream::send_control(kb, cf).await.is_ok()
        }
        Err(e) => {
            warn!(error = %e, "reopening Channel 1 input stream failed");
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_single_controller_connection(
    core: Arc<SharedNodeCore>,
    handle: Arc<ActiveControllerHandle>,
    conn: PeerConnection,
    mut ctrl_send: SendStream,
    mut ctrl_recv: RecvStream,
    session_epoch: u32,
    session_id: &str,
    granted: &mut SessionPermissions,
    displays: &mut Vec<DisplayInfo>,
    active_disp_num: &mut u32,
    input_rx_shared: Arc<tokio::sync::Mutex<mpsc::Receiver<ViewportInputEvent>>>,
    kf_trigger: Arc<AtomicBool>,
    clipboard_mgr: Arc<ClipboardSyncManager>,
    on_frame_for_test: Option<FrameHook>,
) -> String {
    let conn_stop = Arc::new(AtomicBool::new(false));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlFrame>(128);
    *handle.ctrl_tx.lock() = ctrl_tx.clone();

    let rx_pipe = Arc::new(Mutex::new(VideoRxPipeline::new(VideoRxConfig::default())));
    rx_pipe.lock().set_session_epoch(session_epoch);

    let path_watcher = core.network.watch_paths(&conn);
    let topo_epoch = Arc::new(AtomicU32::new(1));
    let disp_num_arc = Arc::new(AtomicU32::new(*active_disp_num));

    // Control Writer Task
    let cw_stop = Arc::clone(&conn_stop);
    let cw_task = tokio::spawn(async move {
        while let Some(cf) = ctrl_rx.recv().await {
            if cw_stop.load(Ordering::Relaxed) {
                break;
            }
            if stream::send_control(&mut ctrl_send, &cf).await.is_err() {
                cw_stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    });

    // Reliable Input Sender Task (Channel 1 persistent uni stream with auto-reopen + Channel 2 Datagram)
    let in_stop = Arc::clone(&conn_stop);
    let in_conn = conn.clone();
    let in_disp = Arc::clone(&disp_num_arc);
    let in_topo = Arc::clone(&topo_epoch);
    let in_rx = Arc::clone(&input_rx_shared);
    let in_path_rx = path_watcher.receiver();
    let in_task = tokio::spawn(async move {
        let mut kb_send = match in_conn
            .open_channel_uni(ChannelId::KeyboardButton, session_epoch)
            .await
        {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "failed to open Channel 1 reliable input stream");
                in_stop.store(true, Ordering::Relaxed);
                return;
            }
        };
        let mut fallback_seq = 1u64;
        let mut last_abs_stream_fallback = Instant::now() - Duration::from_secs(1);
        let mut rx_guard = in_rx.lock().await;
        while !in_stop.load(Ordering::Relaxed) {
            let ev_opt = tokio::select! {
                ev = rx_guard.recv() => ev,
                _ = tokio::time::sleep(Duration::from_millis(80)) => continue,
            };
            let Some(ev) = ev_opt else { break };
            fallback_seq += 1;

            match ev {
                ViewportInputEvent::MouseMoveAbs {
                    display_numeric_id,
                    x_norm,
                    y_norm,
                    pointer_seq,
                    topology_epoch,
                } => {
                    let ps = in_path_rx.borrow().clone();
                    let prefer_reliable = ps.active_path_kind == PathKind::Relay
                        || ps.packet_loss_rate > 0.02
                        || in_conn.max_datagram_size().is_none();

                    let sent_dg = if prefer_reliable {
                        false
                    } else {
                        let dg = PointerMotionDatagram {
                            session_epoch,
                            pointer_seq,
                            topology_epoch,
                            display_numeric_id,
                            x_norm,
                            y_norm,
                        };
                        in_conn.send_datagram(dg.encode()).is_ok()
                    };

                    if !sent_dg
                        && last_abs_stream_fallback.elapsed() >= Duration::from_millis(16)
                    {
                        last_abs_stream_fallback = Instant::now();
                        let msg = pb::InputEvent {
                            pointer_seq,
                            topology_epoch,
                            display_numeric_id,
                            kind: Some(pb::input_event::Kind::MouseAbs(pb::MouseAbsoluteMove {
                                x_norm,
                                y_norm,
                            })),
                        };
                        if let Ok(cf) = ControlFrame::from_proto(
                            MessageType::InputEvent,
                            pointer_seq,
                            session_epoch,
                            &msg,
                        ) {
                            if !send_reliable_input_frame(&in_conn, &mut kb_send, session_epoch, &cf).await {
                                break;
                            }
                        }
                    }
                }
                ViewportInputEvent::ReleaseAllInputs(reason) => {
                    if let Ok(cf) = ControlFrame::from_proto(
                        MessageType::InputReset,
                        fallback_seq,
                        session_epoch,
                        &pb::InputReset { reason },
                    ) {
                        let _ = send_reliable_input_frame(&in_conn, &mut kb_send, session_epoch, &cf).await;
                    }
                }
                other => {
                    if let Some(msg) = viewport_input_to_proto(
                        &other,
                        fallback_seq,
                        in_disp.load(Ordering::Relaxed),
                        in_topo.load(Ordering::Relaxed),
                    ) {
                        if let Ok(cf) = ControlFrame::from_proto(
                            MessageType::InputEvent,
                            fallback_seq,
                            session_epoch,
                            &msg,
                        ) {
                            if !send_reliable_input_frame(&in_conn, &mut kb_send, session_epoch, &cf).await {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    // Helper for processing decoded ready frames (either Native D3D11 Viewport or headless test callback)
    let dispatch_video_frame = {
        let handle_v = Arc::clone(&handle);
        let core_v = Arc::clone(&core);
        let kf_v = Arc::clone(&kf_trigger);
        let test_cb = on_frame_for_test.clone();
        move |frame: DecodedReadyFrame| {
            handle_v
                .received_frame_count
                .fetch_add(1, Ordering::Relaxed);
            handle_v
                .last_received_frame_id
                .store(frame.frame_id, Ordering::Relaxed);

            if let Some(cb) = &test_cb {
                (cb)(&frame);
            }

            if let Some(vp) = handle_v.viewport.lock().as_ref() {
                let need_kf = vp.push_frame(RenderFrameInput {
                    config_id: frame.config_id,
                    codec: frame.codec,
                    width: frame.width,
                    height: frame.height,
                    frame_id: frame.frame_id,
                    capture_ts_us: frame.capture_timestamp,
                    is_keyframe: frame.is_keyframe,
                    full_range: frame.full_range,
                    payload: frame.payload,
                });
                if need_kf {
                    kf_v.store(true, Ordering::Relaxed);
                }
                let st = vp.stats();
                if st.decoded_frames > 0 && st.decode_ms > 0.0 {
                    core_v.telemetry.record_decode_ms(st.decode_ms, st.render_ms);
                }
                core_v.telemetry.update_with(|t| {
                    t.render_fps = st.render_fps;
                    t.render_ms = Some(st.render_ms);
                    t.decode_queue_depth = st.decode_queue_depth;
                    t.frames_decoded = st.decoded_frames;
                    t.frames_dropped = st.dropped_frames;
                    t.codec_name = if st.codec.is_empty() {
                        frame.codec.as_str().to_string()
                    } else {
                        st.codec.clone()
                    };
                    t.width = frame.width;
                    t.height = frame.height;
                    t.hardware_accelerated = st.zero_copy_gpu;
                });
            } else {
                core_v.telemetry.update_with(|t| {
                    t.frames_decoded += 1;
                    t.width = frame.width;
                    t.height = frame.height;
                    t.codec_name = frame.codec.as_str().to_string();
                });
            }
        }
    };

    // Datagram RX task (Channel 3 Video P-frames + Channel 4 Audio Opus packets)
    let dg_stop = Arc::clone(&conn_stop);
    let dg_conn = conn.clone();
    let dg_rx_pipe = Arc::clone(&rx_pipe);
    let dg_ctrl_tx = ctrl_tx.clone();
    let dg_handle = Arc::clone(&handle);
    let dg_dispatch = dispatch_video_frame.clone();
    let dg_task = tokio::spawn(async move {
        while !dg_stop.load(Ordering::Relaxed) {
            let Ok(raw) = dg_conn.read_datagram().await else {
                break;
            };
            if raw.len() < 2 {
                continue;
            }
            if raw[1] == ChannelId::Audio as u8 {
                if let Some(ap) = dg_handle.audio_player.lock().as_ref() {
                    ap.push_datagram(&raw);
                }
                continue;
            }
            if raw[1] == ChannelId::Video as u8 {
                let out = dg_rx_pipe.lock().on_incoming_packet(&raw, false);
                if let Some(rkf) = out.request_keyframe {
                    if let Ok(cf) = ControlFrame::from_proto(
                        MessageType::RequestKeyframe,
                        0,
                        session_epoch,
                        &rkf,
                    ) {
                        let _ = dg_ctrl_tx.try_send(cf);
                    }
                }
                if let Some(frame) = out.frame {
                    (dg_dispatch)(frame);
                }
            }
        }
    });

    // Uni stream RX task (Channel 3 IDR/fallback Video short stream + Channel 5 Clipboard + Channel 6 FileTransfer)
    let uni_stop = Arc::clone(&conn_stop);
    let uni_conn = conn.clone();
    let uni_rx_pipe = Arc::clone(&rx_pipe);
    let uni_ctrl_tx = ctrl_tx.clone();
    let uni_dispatch = dispatch_video_frame;
    let uni_core = Arc::clone(&core);
    let uni_clip = Arc::clone(&clipboard_mgr);
    let uni_handle = Arc::clone(&handle);
    let uni_perms_snap = *granted;
    let uni_task = tokio::spawn(async move {
        while !uni_stop.load(Ordering::Relaxed) {
            let (uhdr, recv) = match uni_conn.accept_uni_with_header().await {
                Ok(v) => v,
                Err(_) => break,
            };
            if uhdr.session_epoch != session_epoch {
                continue;
            }
            match uhdr.channel {
                ChannelId::Video => {
                    let rx_p = Arc::clone(&uni_rx_pipe);
                    let ct = uni_ctrl_tx.clone();
                    let disp_fn = uni_dispatch.clone();
                    tokio::spawn(async move {
                        if let Ok(pkt) =
                            rd_network::stream::recv_video_short_stream(recv, 4 * 1024 * 1024, Duration::from_secs(6))
                                .await
                        {
                            let out = rx_p.lock().on_incoming_packet(&pkt, true);
                            if let Some(rkf) = out.request_keyframe {
                                if let Ok(cf) = ControlFrame::from_proto(
                                    MessageType::RequestKeyframe,
                                    0,
                                    session_epoch,
                                    &rkf,
                                ) {
                                    let _ = ct.try_send(cf);
                                }
                            }
                            if let Some(frame) = out.frame {
                                (disp_fn)(frame);
                            }
                        }
                    });
                }
                ChannelId::Clipboard => {
                    let max_b = uni_core
                        .config
                        .read()
                        .clipboard
                        .max_text_bytes
                        .min(MAX_CLIPBOARD_BYTES);
                    let clip_c = Arc::clone(&uni_clip);
                    let core_c = Arc::clone(&uni_core);
                    tokio::spawn(async move {
                        let perms_now = core_c.snapshot.read().permissions;
                        let mut r = recv;
                        let _ = clip_c
                            .apply_incoming_stream_dynamic(&mut r, &perms_now, max_b)
                            .await;
                    });
                }
                ChannelId::FileTransfer => {
                    let h_c = Arc::clone(&uni_handle);
                    let core_c = Arc::clone(&uni_core);
                    let stop_c = Arc::clone(&uni_stop);
                    let rem_c = uni_handle.peer_id.clone();
                    tokio::spawn(async move {
                        let _ = uni_perms_snap;
                        let mut r = recv;
                        let mut id_buf = [0u8; 8];
                        if tokio::io::AsyncReadExt::read_exact(&mut r, &mut id_buf)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        let tid = u64::from_be_bytes(id_buf);
                        let plan = h_c.active_incoming_plans.lock().remove(&tid);
                        if let Some(plan) = plan {
                            let prefix = tokio::io::AsyncReadExt::chain(&id_buf[..], r);
                            let _ = recv_file_stream(
                                prefix,
                                &plan,
                                Some(&core_c.storage),
                                &rem_c,
                                &stop_c,
                                |p| {
                                    core_c.record_transfer_item(TransferUiItem {
                                        transfer_id: p.transfer_id,
                                        file_name: p.file_name.clone(),
                                        direction: "download".into(),
                                        transferred_bytes: p.transferred_bytes,
                                        total_bytes: p.total_bytes,
                                        rate_bytes_per_sec: p.rate_bytes_per_sec,
                                        status: if p.completed {
                                            "completed".into()
                                        } else {
                                            "receiving".into()
                                        },
                                        blake3_verified: p.completed,
                                        error: None,
                                    });
                                },
                            )
                            .await;
                        }
                    });
                }
                _ => {}
            }
        }
    });

    // Periodic Ping / ReceiverReport / PathWatch / Local Clipboard poll task
    let tick_stop = Arc::clone(&conn_stop);
    let tick_core = Arc::clone(&core);
    let tick_handle = Arc::clone(&handle);
    let tick_conn = conn.clone();
    let tick_ctrl = ctrl_tx.clone();
    let tick_rx_pipe = Arc::clone(&rx_pipe);
    let tick_kf = Arc::clone(&kf_trigger);
    let tick_clip = Arc::clone(&clipboard_mgr);
    let tick_task = tokio::spawn(async move {
        let mut ping_seq = 0u64;
        let mut last_path = PathKind::Unknown;
        let mut last_ping_at = Instant::now();
        while !tick_stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if tick_stop.load(Ordering::Relaxed) || tick_handle.manual_disconnect.load(Ordering::Relaxed) {
                tick_stop.store(true, Ordering::Relaxed);
                break;
            }
            let ps = path_watcher.latest();
            tick_core.telemetry.set_path(
                ps.active_path_kind,
                ps.selected_remote_addr.clone(),
                ps.selected_relay_url.clone(),
            );
            if let Some(rtt) = ps.selected_rtt_ms {
                tick_core.telemetry.record_rtt_ms(rtt);
            }
            tick_core.telemetry.update_with(|t| {
                t.connected = true;
                t.relay_traffic_ratio = ps.relay_traffic_ratio;
            });
            if ps.active_path_kind != last_path {
                last_path = ps.active_path_kind;
                if let Some(vp) = tick_handle.viewport.lock().as_ref() {
                    vp.set_path_badge(ps.active_path_kind.label());
                }
                tick_core.emit(SessionEvent::PathUpdated(ps.clone()));
            }

            if tick_kf.swap(false, Ordering::Relaxed) {
                if let Ok(cf) = ControlFrame::from_proto(
                    MessageType::RequestKeyframe,
                    0,
                    session_epoch,
                    &pb::RequestKeyframe {
                        config_id: 0,
                        reason: "viewport_request".into(),
                    },
                ) {
                    let _ = tick_ctrl.try_send(cf);
                }
            }

            let (vp_stats, rx_stats, maybe_rep) = {
                let vp_stats = tick_handle.viewport.lock().as_ref().map(|v| v.stats());
                let (rfps, dec_ms, qdepth) = vp_stats
                    .as_ref()
                    .map(|s| (s.render_fps as f64, s.decode_ms as f64, s.decode_queue_depth))
                    .unwrap_or((60.0, 1.0, 0));
                let mut rxp = tick_rx_pipe.lock();
                if let Some(kf) = rxp.tick() {
                    if let Ok(cf) = ControlFrame::from_proto(
                        MessageType::RequestKeyframe,
                        0,
                        session_epoch,
                        &kf,
                    ) {
                        let _ = tick_ctrl.try_send(cf);
                    }
                }
                let est_e2e_ms = ps.selected_rtt_ms.unwrap_or(0.0) as f64 * 0.5 + dec_ms;
                let rep = rxp.maybe_build_receiver_report(
                    rfps,
                    dec_ms,
                    qdepth,
                    est_e2e_ms,
                    ps.packet_loss_rate as f64,
                );
                let rxs = rxp.stats();
                (vp_stats, rxs, rep)
            };

            // Continuously synchronize live decode/render/RX metrics into TelemetryHub every 250ms
            // so FPS, bitrate, and decoded_frames stay accurate even between frame bursts.
            if let Some(st) = &vp_stats {
                if st.decoded_frames > 0 && (st.decode_ms > 0.0 || st.render_ms > 0.0) {
                    tick_core.telemetry.record_decode_ms(st.decode_ms, st.render_ms);
                }
            }
            tick_core.telemetry.update_with(|t| {
                t.rx_fps = rx_stats.rx_fps as f32;
                t.bitrate_kbps = rx_stats.goodput_kbps.round() as u32;
                t.frame_loss_rate = rx_stats.frame_loss_rate as f32;
                t.packet_loss_rate = ps.packet_loss_rate;
                if let Some(st) = &vp_stats {
                    t.render_fps = st.render_fps;
                    if st.decoded_frames > 0 {
                        t.render_ms = Some(st.render_ms);
                    }
                    t.decode_queue_depth = st.decode_queue_depth;
                    t.frames_decoded = st.decoded_frames;
                    t.frames_dropped = st.dropped_frames
                        + rx_stats.dropped_incomplete_frames
                        + rx_stats.dropped_ref_chain_frames;
                    t.hardware_accelerated = st.zero_copy_gpu;
                    if !st.codec.is_empty() {
                        t.codec_name = st.codec.clone();
                    }
                    if st.width > 0 {
                        t.width = st.width;
                    }
                    if st.height > 0 {
                        t.height = st.height;
                    }
                } else {
                    t.render_fps = rx_stats.rx_fps as f32;
                    t.frames_dropped =
                        rx_stats.dropped_incomplete_frames + rx_stats.dropped_ref_chain_frames;
                }
            });
            if let Some(rep) = maybe_rep {
                if let Ok(cf) =
                    ControlFrame::from_proto(MessageType::ReceiverReport, 0, session_epoch, &rep)
                {
                    let _ = tick_ctrl.try_send(cf);
                }
            }

            if last_ping_at.elapsed() >= Duration::from_secs(2) {
                last_ping_at = Instant::now();
                ping_seq += 1;
                if let Ok(cf) = ControlFrame::from_proto(
                    MessageType::Ping,
                    ping_seq,
                    session_epoch,
                    &pb::Ping {
                        timestamp_us: rd_core::monotonic_us(),
                        sequence: ping_seq,
                    },
                ) {
                    let _ = tick_ctrl.try_send(cf);
                }
            }

            // Local clipboard poll on controller -> push to host if permitted
            let perms_now = tick_core.snapshot.read().permissions;
            let max_b = tick_core
                .config
                .read()
                .clipboard
                .max_text_bytes
                .min(MAX_CLIPBOARD_BYTES);
            if let Ok(Some(ch)) = tick_clip.poll_local_change(&perms_now, max_b) {
                let upd = pb::ClipboardUpdate {
                    transfer_id: ch.transfer_id,
                    mime: "text/plain; charset=utf-8".into(),
                    byte_length: ch.utf8_bytes.len() as u64,
                    blake3_hash: ch.blake3_hash.to_vec(),
                };
                if let Ok(cf) = ControlFrame::from_proto(
                    MessageType::ClipboardUpdate,
                    ch.transfer_id,
                    session_epoch,
                    &upd,
                ) {
                    if tick_ctrl.send(cf).await.is_ok() {
                        if let Ok(mut uni) = tick_conn.raw().open_uni().await {
                            let _ = rd_protocol::write_clipboard_stream(
                                &mut uni,
                                session_epoch,
                                ch.transfer_id,
                                &ch.utf8_bytes,
                                max_b,
                            )
                            .await;
                            let _ = uni.finish();
                        }
                    }
                }
            }
        }
    });

    // Control Reader loop (this task drives connection lifetime and handles VideoConfig / DisplayList / FileOffer / Stop)
    let mut exit_reason = "stream closed".to_string();
    while !conn_stop.load(Ordering::Relaxed) {
        let cf = match read_control_frame(&mut ctrl_recv, |_, _, _, ep| {
            if ep != session_epoch {
                return Err(RdError::Protocol("控制流会话代数不匹配".into()));
            }
            Ok(())
        })
        .await
        {
            Ok(f) => f,
            Err(e) => {
                exit_reason = e.to_string();
                break;
            }
        };

        match cf.message_type {
            MessageType::VideoConfig => {
                if let Ok(vcfg) = cf.decode_proto::<pb::VideoConfig>() {
                    disp_num_arc.store(vcfg.display_numeric_id, Ordering::Relaxed);
                    topo_epoch.store(vcfg.topology_epoch.max(1), Ordering::Relaxed);
                    if let Some(vp) = handle.viewport.lock().as_ref() {
                        vp.clear_for_new_config(
                            vcfg.display_numeric_id,
                            vcfg.topology_epoch.max(1),
                        );
                    }
                    let ack = rx_pipe.lock().apply_video_config(
                        vcfg.clone(),
                        session_epoch,
                        if handle.viewport.lock().is_some() {
                            "D3D11VA Zero-Copy"
                        } else {
                            "Headless Rx"
                        },
                        handle.viewport.lock().is_some(),
                    );
                    if let Ok(ack_cf) = ControlFrame::from_proto(
                        MessageType::VideoConfigAck,
                        cf.request_id,
                        session_epoch,
                        &ack,
                    ) {
                        let _ = ctrl_tx.send(ack_cf).await;
                    }
                }
            }
            MessageType::DisplayList => {
                if let Ok(dl) = cf.decode_proto::<pb::DisplayList>() {
                    *displays = dl.displays.iter().map(display_from_proto).collect();
                    *active_disp_num = dl.active_display_numeric_id;
                    let epoch_val = dl.topology_epoch.max(1);
                    disp_num_arc.store(*active_disp_num, Ordering::Relaxed);
                    topo_epoch.store(epoch_val, Ordering::Relaxed);
                    if let Some(vp) = handle.viewport.lock().as_ref() {
                        vp.set_display_topology(*active_disp_num, epoch_val);
                    }
                    let mut snap = core.snapshot.write();
                    snap.displays = displays.clone();
                    snap.active_display_numeric_id = *active_disp_num;
                    snap.topology_epoch = epoch_val;
                }
            }
            MessageType::Error => {
                if let Ok(err_msg) = cf.decode_proto::<pb::ErrorMessage>() {
                    warn!(
                        code = err_msg.code,
                        fatal = err_msg.fatal,
                        message = %err_msg.message,
                        "host reported remote error/warning"
                    );
                    core.emit(SessionEvent::Notice {
                        level: if err_msg.fatal { "error" } else { "warn" }.into(),
                        message: err_msg.message.clone(),
                    });
                    if err_msg.fatal {
                        exit_reason = err_msg.message;
                        break;
                    }
                }
            }
            MessageType::Pong => {
                if let Ok(pong) = cf.decode_proto::<pb::Pong>() {
                    let now_us = rd_core::monotonic_us();
                    let rtt_ms = now_us.saturating_sub(pong.ping_timestamp_us) as f32 / 1000.0;
                    if rtt_ms.is_finite() && rtt_ms < 10_000.0 {
                        core.telemetry.record_rtt_ms(rtt_ms);
                    }
                }
            }
            MessageType::FileAccept => {
                if let Ok(acc) = cf.decode_proto::<pb::FileAccept>() {
                    if acc.accepted {
                        if let Some(src_path) = handle.pending_outgoing_files.lock().remove(&acc.transfer_id) {
                            let conn_f = conn.clone();
                            let lim_f = Arc::clone(&core.file_limiter);
                            let stop_f = Arc::clone(&conn_stop);
                            let core_f = Arc::clone(&core);
                            let total_b = std::fs::metadata(&src_path).map(|m| m.len()).unwrap_or(0);
                            let fname = src_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("file")
                                .to_string();
                            tokio::spawn(async move {
                                let res = send_file_stream(
                                    &conn_f,
                                    session_epoch,
                                    &src_path,
                                    acc.transfer_id,
                                    acc.resume_offset,
                                    total_b,
                                    &lim_f,
                                    &stop_f,
                                    |p: TransferProgress| {
                                        core_f.record_transfer_item(TransferUiItem {
                                            transfer_id: p.transfer_id,
                                            file_name: p.file_name.clone(),
                                            direction: "upload".into(),
                                            transferred_bytes: p.transferred_bytes,
                                            total_bytes: p.total_bytes,
                                            rate_bytes_per_sec: p.rate_bytes_per_sec,
                                            status: if p.completed {
                                                "completed".into()
                                            } else {
                                                "sending".into()
                                            },
                                            blake3_verified: p.completed,
                                            error: None,
                                        });
                                    },
                                )
                                .await;
                                if let Err(e) = res {
                                    core_f.record_transfer_item(TransferUiItem {
                                        transfer_id: acc.transfer_id,
                                        file_name: fname,
                                        direction: "upload".into(),
                                        transferred_bytes: acc.resume_offset,
                                        total_bytes: total_b,
                                        rate_bytes_per_sec: 0,
                                        status: "error".into(),
                                        blake3_verified: false,
                                        error: Some(e.to_string()),
                                    });
                                }
                            });
                        }
                    }
                }
            }
            MessageType::FileOffer => {
                if let Ok(offer) = cf.decode_proto::<pb::FileOffer>() {
                    if !granted.file_download {
                        continue;
                    }
                    let base_dir = core.receive_dir();
                    if let Ok(plan) = prepare_incoming_receive(
                        &base_dir,
                        Some(&core.storage),
                        &handle.peer_id,
                        &offer,
                        4 * 1024 * 1024 * 1024,
                    ) {
                        let resume_offset = plan.resume_offset;
                        handle.active_incoming_plans.lock().insert(offer.transfer_id, plan);
                        let acc = pb::FileAccept {
                            transfer_id: offer.transfer_id,
                            accepted: true,
                            resume_offset,
                            reason: String::new(),
                        };
                        if let Ok(out) = ControlFrame::from_proto(
                            MessageType::FileAccept,
                            cf.request_id,
                            session_epoch,
                            &acc,
                        ) {
                            let _ = ctrl_tx.send(out).await;
                        }
                    }
                }
            }
            MessageType::AuthResult => {
                if let Ok(ar) = cf.decode_proto::<pb::AuthResult>() {
                    if let Some(p) = ar.granted_permissions.as_ref() {
                        *granted = perms_from_proto(p);
                        if let Some(vp) = handle.viewport.lock().as_ref() {
                            vp.set_view_only(granted.is_view_only());
                        }
                        if let Some(ap) = handle.audio_player.lock().as_ref() {
                            ap.set_muted(!granted.receive_audio);
                        }
                        {
                            let mut snap = core.snapshot.write();
                            snap.permissions = *granted;
                            snap.view_only = granted.is_view_only();
                            snap.clipboard_enabled =
                                granted.clipboard_read || granted.clipboard_write;
                        }
                        core.emit(SessionEvent::PermissionsUpdated {
                            session_id: session_id.to_string(),
                            permissions: *granted,
                        });
                    }
                }
            }
            MessageType::SessionStop => {
                if let Ok(st) = cf.decode_proto::<pb::SessionStop>() {
                    exit_reason = st.reason;
                    if st.revoke_resume {
                        handle.manual_disconnect.store(true, Ordering::Relaxed);
                    }
                }
                break;
            }
            _ => {}
        }
    }

    conn_stop.store(true, Ordering::Relaxed);
    in_task.abort();
    dg_task.abort();
    uni_task.abort();
    tick_task.abort();
    cw_task.abort();
    exit_reason
}
