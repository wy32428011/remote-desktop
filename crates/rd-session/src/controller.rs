use parking_lot::{Mutex, RwLock};
use rand::Rng;
use rd_audio::{check_datagram_audio_support, ControllerAudioPlayer};
use rd_clipboard::{
    build_clipboard_update_frame, send_clipboard_stream_paced, ClipboardSyncManager,
    ClipboardTransferPolicy,
};
use rd_core::{
    unix_ms, DegradationPolicy, DisplayInfo, QualityPresetId, RdError, ResolutionPreset, Result,
    SessionPermissions, VideoQualityLevel, MAX_VIDEO_BITRATE_KBPS, MAX_VIDEO_FPS,
    MIN_VIDEO_BITRATE_KBPS, MIN_VIDEO_FPS,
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
use rd_render::{
    NativeDisplayFit, NativeViewportConfig, NativeViewportHandle, RenderFrameInput,
    ViewportInputEvent,
};
use rd_storage::SessionHistoryRow;
use rd_telemetry::PathKind;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tracing::{info, warn};
use rd_security::zeroize::{Zeroize, Zeroizing};

use crate::events::SessionEvent;
use crate::input_queue::{adaptive_motion_interval, ControllerInputBus, ControllerInputRx};
use crate::node::SharedNodeCore;
use crate::state::{
    ActiveMediaPreference, ConnectOptions, SessionFsmState, SessionRole, SessionSnapshot,
    TransferUiItem,
};
use crate::wire::{caps_to_proto, display_from_proto, perms_from_proto, perms_to_proto};

enum FallbackCredential {
    None,
    /// Unattended access password held only in zeroizing memory for the session's lifetime;
    /// cleared immediately on manual disconnect, permanent auth rejection, or session teardown.
    UnattendedPassword(Zeroizing<String>),
    /// In-session one-time reconnect password (from `"password"` mode): consumed and zeroized
    /// immediately upon a single fallback re-authentication if `ResumeToken` expires.
    OneTimePassword(Zeroizing<String>),
    /// Explicitly trusted unattended device (no password material required).
    TrustedDevice,
}

pub(crate) struct ReconnectAuthVault {
    resume_token: Zeroizing<String>,
    fallback: FallbackCredential,
}

impl ReconnectAuthVault {
    fn new(auth_method: &str, password: Zeroizing<String>, initial_resume_token: &str) -> Self {
        let method = auth_method.trim().to_ascii_lowercase();
        let fallback = match method.as_str() {
            "unattended" if !password.is_empty() => FallbackCredential::UnattendedPassword(password),
            "password" if !password.is_empty() => FallbackCredential::OneTimePassword(password),
            "trusted" => FallbackCredential::TrustedDevice,
            _ => FallbackCredential::None,
        };
        Self {
            resume_token: Zeroizing::new(initial_resume_token.to_string()),
            fallback,
        }
    }

    fn resume_token_clone(&self) -> Option<Zeroizing<String>> {
        if self.resume_token.is_empty() {
            None
        } else {
            Some(self.resume_token.clone())
        }
    }

    fn set_resume_token(&mut self, token: &str) {
        self.resume_token.zeroize();
        self.resume_token = Zeroizing::new(token.to_string());
    }

    fn clear_resume_token(&mut self) {
        self.resume_token.zeroize();
    }

    fn has_fallback(&self) -> bool {
        !matches!(self.fallback, FallbackCredential::None)
    }

    fn has_any_recovery_material(&self) -> bool {
        !self.resume_token.is_empty() || self.has_fallback()
    }

    fn has_secret_password(&self) -> bool {
        matches!(
            self.fallback,
            FallbackCredential::UnattendedPassword(ref p)
                | FallbackCredential::OneTimePassword(ref p)
                if !p.is_empty()
        )
    }

    fn peek_fallback(&self) -> Option<(&'static str, Zeroizing<String>)> {
        match &self.fallback {
            FallbackCredential::UnattendedPassword(p) => Some(("unattended", p.clone())),
            FallbackCredential::OneTimePassword(p) => Some(("password", p.clone())),
            FallbackCredential::TrustedDevice => Some(("trusted", Zeroizing::new(String::new()))),
            FallbackCredential::None => None,
        }
    }

    fn consume_if_one_time(&mut self) {
        if matches!(self.fallback, FallbackCredential::OneTimePassword(_)) {
            self.fallback = FallbackCredential::None;
        }
    }

    fn zeroize_all(&mut self) {
        self.resume_token.zeroize();
        self.fallback = FallbackCredential::None;
    }
}

impl Drop for ReconnectAuthVault {
    fn drop(&mut self) {
        self.zeroize_all();
    }
}

/// Computes jittered exponential backoff for automatic session reconnection:
/// - `attempt == 0`: immediate fast reconnect (`0ms`, or server `retry_after_hint_ms` if rate-limited)
/// - `attempt == 1`: ~500ms (±20% jitter)
/// - `attempt == 2`: ~1000ms (±20% jitter)
/// - `attempt == 3`: ~2000ms (±20% jitter)
/// - `attempt == 4`: ~4000ms (±20% jitter)
/// - `attempt >= 5`: capped at ~8000ms (±20% jitter)
pub(crate) fn compute_reconnect_backoff(attempt: u32, retry_after_hint_ms: u32) -> Duration {
    let hint = retry_after_hint_ms.min(15_000) as u64;
    if attempt == 0 {
        return Duration::from_millis(hint);
    }
    let shift = attempt.saturating_sub(1).min(4);
    let base_ms = 500u64.saturating_mul(1u64 << shift).min(8_000);
    let jitter_pct: i64 = rand::thread_rng().gen_range(-20..=20);
    let jittered_ms = ((base_ms as i64) * (100 + jitter_pct) / 100).max(100) as u64;
    Duration::from_millis(jittered_ms.max(hint))
}

pub struct ActiveControllerHandle {
    pub session_id: String,
    pub current_session_id: RwLock<String>,
    pub peer_id: String,
    pub session_epoch: Arc<AtomicU32>,
    pub stop: Arc<AtomicBool>,
    pub manual_disconnect: Arc<AtomicBool>,
    pub permanent_reject: AtomicBool,
    pub stop_notify: Arc<Notify>,
    pub(crate) auth_vault: Mutex<ReconnectAuthVault>,
    pub ctrl_tx: Mutex<mpsc::Sender<ControlFrame>>,
    pub input_bus: Mutex<ControllerInputBus>,
    pub media_pref: Arc<Mutex<ActiveMediaPreference>>,
    pub low_bandwidth_mode: Arc<AtomicBool>,
    pub degraded_mode: Arc<AtomicBool>,
    pub local_view_only: AtomicBool,
    pub host_audio_muted: AtomicBool,
    pub audio_unavailable_reason: Mutex<Option<String>>,
    pub viewport: Mutex<Option<NativeViewportHandle>>,
    pub audio_player: Mutex<Option<ControllerAudioPlayer>>,
    pub conn: Mutex<Option<PeerConnection>>,
    pub pending_outgoing_files: Arc<Mutex<HashMap<u64, PathBuf>>>,
    pub pending_incoming_files: Arc<Mutex<HashMap<u64, pb::FileOffer>>>,
    pub active_incoming_plans: Arc<Mutex<HashMap<u64, IncomingTransferPlan>>>,
    pub received_frame_count: Arc<AtomicU64>,
    pub last_received_frame_id: Arc<AtomicU64>,
}

fn close_controller_conn(core: &SharedNodeCore, conn: &PeerConnection, code: u32, reason: &str) {
    if code != 0 {
        conn.close(code, reason.as_bytes());
    }
    core.network.disconnect(conn, reason);
}

/// Translates host-centric `SessionPermissions` into local clipboard read/write flags for the Controller:
/// - Controller reading its own clipboard to push to Host requires `host_perms.clipboard_write` (write to Host).
/// - Controller applying an incoming Host clipboard update locally requires `host_perms.clipboard_read` (read from Host).
pub(crate) fn controller_clipboard_perms(host_perms: &SessionPermissions) -> SessionPermissions {
    let mut local = *host_perms;
    local.clipboard_read = host_perms.clipboard_write;
    local.clipboard_write = host_perms.clipboard_read;
    local
}

pub(crate) fn apply_controller_audio_snapshot(
    snap: &mut SessionSnapshot,
    permitted: bool,
    user_enabled: bool,
    audio_paused: bool,
    host_audio_muted: bool,
    has_player: bool,
    unavailable_reason: Option<&str>,
) {
    snap.audio_user_enabled = user_enabled;
    snap.audio_paused = audio_paused;
    if !permitted {
        snap.audio_available = false;
        snap.audio_status = "未授权".into();
    } else if !user_enabled {
        snap.audio_available = false;
        snap.audio_status = "已手动关闭音频（省流）".into();
    } else if audio_paused {
        snap.audio_available = false;
        snap.audio_status = "弱网保护已自动暂停音频".into();
    } else if host_audio_muted {
        snap.audio_available = false;
        snap.audio_status = "音频已暂停".into();
    } else if has_player {
        snap.audio_available = true;
        snap.audio_status = format!("Opus {}kbps 播放中", snap.audio_bitrate_kbps.clamp(12, 64));
    } else {
        snap.audio_available = false;
        if let Some(reason) = unavailable_reason {
            snap.audio_status = reason.to_string();
        } else if matches!(
            snap.audio_status.as_str(),
            "已手动关闭音频（省流）" | "弱网保护已自动暂停音频" | "音频已暂停" | "未授权"
        ) {
            snap.audio_status = "音频初始化中...".into();
        }
    }
}

impl ActiveControllerHandle {
    pub fn active_session_id(&self) -> String {
        let cur = self.current_session_id.read().clone();
        if cur.is_empty() {
            self.session_id.clone()
        } else {
            cur
        }
    }

    pub fn clear_reconnect_secrets(&self) {
        self.auth_vault.lock().zeroize_all();
    }

    pub fn has_in_memory_fallback_secret_for_test(&self) -> bool {
        self.auth_vault.lock().has_secret_password()
    }

    pub fn send_control(&self, cf: ControlFrame) {
        let tx = self.ctrl_tx.lock().clone();
        let _ = tx.try_send(cf);
    }

    pub fn disconnect(&self, core: &SharedNodeCore) {
        self.manual_disconnect.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        self.clear_reconnect_secrets();
        self.stop_notify.notify_waiters();
        let epoch = self.session_epoch.load(Ordering::Relaxed);
        let sid = self.active_session_id();
        if let Ok(cf) = ControlFrame::from_proto(
            MessageType::SessionStop,
            0,
            epoch,
            &pb::SessionStop {
                session_id: sid,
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
            core.network.disconnect(&conn, "controller disconnect");
        }
    }
}

fn quality_preset_from_str(s: &str) -> QualityPresetId {
    QualityPresetId::from_str_opt(s).unwrap_or(QualityPresetId::Hd60)
}

struct ResolvedVideoTargets {
    preset_id: String,
    resolution_mode: String,
    quality_level: String,
    degradation_policy: DegradationPolicy,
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
        || opts.adaptive_bitrate.is_some()
        || opts.degradation_policy.is_some();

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
            host_w.clamp(320, 3840)
        } else {
            wire_w.min(host_w.max(320)).clamp(320, 3840)
        };
        let eff_h = if wire_h == 0 {
            host_h.clamp(240, 2160)
        } else {
            wire_h.min(host_h.max(240)).clamp(240, 2160)
        };

        let fps = opts
            .target_fps
            .unwrap_or(cfg_snap.video.fps)
            .clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS);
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
            .clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);

        let degradation_policy = opts
            .degradation_policy
            .as_deref()
            .map(DegradationPolicy::from_str_opt)
            .unwrap_or_else(|| {
                if qual_lvl == VideoQualityLevel::ControlFirst || target_br <= 300 {
                    DegradationPolicy::ControlFirst
                } else if target_br <= 600 {
                    DegradationPolicy::LowBandwidth
                } else {
                    cfg_snap.video.degradation_policy
                }
            });

        return ResolvedVideoTargets {
            preset_id: format!("{}:{}:{}fps", res_preset.as_str(), qual_lvl.as_str(), fps),
            resolution_mode: res_preset.as_str().to_string(),
            quality_level: qual_lvl.as_str().to_string(),
            degradation_policy,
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

    let preset_id = quality_preset_from_str(&opts.quality_preset);
    let (w, h, fps, _, max_kbps) = preset_id.target_spec();
    let res_mode = match h {
        2160 => "2160p",
        1440 => "1440p",
        1080 => "1080p",
        720 => "720p",
        540 => "540p",
        480 => "480p",
        360 => "360p",
        _ => "native",
    };
    let qual_lvl = if max_kbps <= 450 {
        "control_first"
    } else if max_kbps <= 3000 {
        "low"
    } else if max_kbps <= 7000 {
        "standard"
    } else if max_kbps <= 18000 {
        "high"
    } else {
        "ultra"
    };
    let policy = opts
        .degradation_policy
        .as_deref()
        .map(DegradationPolicy::from_str_opt)
        .unwrap_or_else(|| preset_id.degradation_policy());
    ResolvedVideoTargets {
        preset_id: preset_id.as_str().to_string(),
        resolution_mode: res_mode.to_string(),
        quality_level: qual_lvl.to_string(),
        degradation_policy: policy,
        wire_width: w,
        wire_height: h,
        effective_width: w.min(host_w.max(320)),
        effective_height: h.min(host_h.max(240)),
        target_fps: fps.clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS),
        target_bitrate_kbps: max_kbps
            .min(cfg_snap.video.max_bitrate_kbps.max(max_kbps))
            .clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS),
        adaptive,
        has_explicit_override: matches!(
            preset_id,
            QualityPresetId::ControlFirst
                | QualityPresetId::LowBandwidth
                | QualityPresetId::UltraLowBandwidth
        ),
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
    mut opts: ConnectOptions,
    on_frame_for_test: Option<FrameHook>,
) -> Result<Arc<ActiveControllerHandle>> {
    // Immediately move sensitive credentials out of `ConnectOptions` into `Zeroizing` memory
    // so subsequent clones of `opts` never carry plaintext passwords or one-time invite tokens.
    let init_password = Zeroizing::new(opts.password.clone());
    opts.password.zeroize();
    let mut init_invite_token = Zeroizing::new(opts.invite_token.clone());
    opts.invite_token.zeroize();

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
    let stop_notify = Arc::new(Notify::new());
    let session_epoch_arc = Arc::new(AtomicU32::new(0));
    let (dummy_ctrl_tx, _) = mpsc::channel(64);
    let media_pref = Arc::new(Mutex::new(ActiveMediaPreference::default()));
    let low_bw_arc = Arc::new(AtomicBool::new(false));
    let degraded_arc = Arc::new(AtomicBool::new(false));
    let pending_outgoing_files = Arc::new(Mutex::new(HashMap::new()));
    let pending_incoming_files = Arc::new(Mutex::new(HashMap::new()));
    let active_incoming_plans = Arc::new(Mutex::new(HashMap::new()));

    // 1. Establish initial connection & complete AuthResult BEFORE spawning viewport and sending SessionStart,
    // so the Win32 D3D11 viewport is live and ready before the host starts emitting VideoConfig / IDR frames.
    let first_conn = core.network.connect(target.clone()).await?;
    let init_creds = HandshakeCreds::Initial {
        auth_method: &opts.auth_method,
        invite_id: &opts.invite_id,
        invite_token: &init_invite_token,
        password: &init_password,
        requested_preset: &opts.requested_preset,
        requested_permissions: opts.requested_permissions,
    };
    let (mut ctrl_send, ctrl_recv, mut auth_ok, host_hello, displays) =
        match perform_controller_auth_handshake(&first_conn, &local_id, &opts.endpoint_id, init_creds)
            .await
        {
            Ok(v) => {
                // One-time invite token has been redeemed; scrub immediately from memory.
                init_invite_token.zeroize();
                v
            }
            Err(fail) => {
                init_invite_token.zeroize();
                core.network
                    .disconnect(&first_conn, "auth handshake failed");
                return Err(fail.err);
            }
        };

    let initial_session_id = auth_ok.session_id.clone();
    let mut epoch = auth_ok.session_epoch;
    session_epoch_arc.store(epoch, Ordering::Release);
    let auth_vault = ReconnectAuthVault::new(
        &opts.auth_method,
        init_password,
        &auth_ok.resume_token,
    );
    auth_ok.resume_token.zeroize();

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
    {
        let mut pref = media_pref.lock();
        pref.preset_id = resolved_video.preset_id.clone();
        pref.max_width = resolved_video.wire_width;
        pref.max_height = resolved_video.wire_height;
        pref.target_fps = resolved_video.target_fps;
        pref.max_bitrate_kbps = resolved_video.target_bitrate_kbps;
        pref.adaptive = resolved_video.adaptive;
        pref.degradation_policy = resolved_video.degradation_policy.as_str().to_string();
        pref.audio_user_enabled = cfg_snap.audio.enabled;
    }

    let lim_for_input = Arc::clone(&core.file_limiter);
    let (input_bus, input_rx) = ControllerInputBus::new(
        256,
        Some(Arc::new(move || {
            lim_for_input.notify_realtime_activity();
        })),
    );

    let kf_trigger = Arc::new(AtomicBool::new(false));
    let mut viewport_opt: Option<NativeViewportHandle> = None;
    if !opts.headless_viewport {
        let bus_cb = input_bus.clone();
        let kf_cb = Arc::clone(&kf_trigger);
        let stop_cb = Arc::clone(&manual_disconnect);
        let notify_cb = Arc::clone(&stop_notify);
        let title = if host_hello.device_name.is_empty() {
            format!("RemoteDesktop — {}", &opts.endpoint_id[..opts.endpoint_id.len().min(10)])
        } else {
            format!("RemoteDesktop — {}", host_hello.device_name)
        };
        let vp = match NativeViewportHandle::spawn(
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
                let _ = bus_cb.push(ev);
            }),
            Arc::new(move || {
                kf_cb.store(true, Ordering::Relaxed);
            }),
            Arc::new(move || {
                stop_cb.store(true, Ordering::Release);
                notify_cb.notify_waiters();
            }),
        ) {
            Ok(vp) => vp,
            Err(e) => {
                core.network
                    .disconnect(&first_conn, "viewport spawn failed");
                return Err(e);
            }
        };
        vp.set_logical_display_size(init_w, init_h);
        viewport_opt = Some(vp);
    }

    // 2. Now that NativeViewport is live, send SessionStart so host emits VideoConfig(1) & IDR immediately.
    let init_pref_snap = media_pref.lock().clone();
    if let Err(e) = send_controller_session_start(
        &mut ctrl_send,
        &auth_ok,
        &host_hello,
        &cfg_snap,
        &resolved_video,
        &init_pref_snap,
        None,
        false,
    )
    .await
    {
        if let Some(vp) = viewport_opt.take() {
            vp.close();
        }
        close_controller_conn(&core, &first_conn, 16, "session start send failed");
        return Err(e);
    }

    {
        let mut snap = core.snapshot.write();
        snap.quality_preset = resolved_video.preset_id.clone();
        snap.resolution_mode = resolved_video.resolution_mode.clone();
        snap.quality_level = resolved_video.quality_level.clone();
        snap.target_width = resolved_video.wire_width;
        snap.target_height = resolved_video.wire_height;
        snap.target_fps = resolved_video.target_fps;
        snap.target_bitrate_kbps = resolved_video.target_bitrate_kbps;
        snap.adaptive_bitrate = resolved_video.adaptive;
        snap.degradation_policy = resolved_video.degradation_policy.as_str().to_string();
        snap.audio_user_enabled = cfg_snap.audio.enabled;
        snap.effective_width = resolved_video.effective_width;
        snap.effective_height = resolved_video.effective_height;
        snap.effective_fps = resolved_video.target_fps;
        snap.effective_bitrate_kbps = resolved_video.target_bitrate_kbps;
        snap.cas_sharpening = opts.cas_sharpening.clamp(0.0, 1.0);
    }

    // Optional audio player (spawned asynchronously so WASAPI init never blocks VideoConfigAck / first frame!)
    let audio_player_opt: Option<ControllerAudioPlayer> = None;
    let will_init_audio = granted.receive_audio
        && !opts.headless_viewport
        && !core.headless_audio.load(Ordering::Relaxed);
    let audio_status = if will_init_audio {
        "音频初始化中...".to_string()
    } else if !granted.receive_audio {
        "未授权".to_string()
    } else {
        "未开启".to_string()
    };
    let init_audio_unavail = if granted.receive_audio && !will_init_audio {
        Some("未开启".to_string())
    } else {
        None
    };
    let audio_available = false;

    // Store mutable handle into `SharedNodeCore`
    let handle_box = Arc::new(ActiveControllerHandle {
        session_id: initial_session_id.clone(),
        current_session_id: RwLock::new(initial_session_id.clone()),
        peer_id: opts.endpoint_id.clone(),
        session_epoch: Arc::clone(&session_epoch_arc),
        stop: Arc::clone(&stop),
        manual_disconnect: Arc::clone(&manual_disconnect),
        permanent_reject: AtomicBool::new(false),
        stop_notify: Arc::clone(&stop_notify),
        auth_vault: Mutex::new(auth_vault),
        ctrl_tx: Mutex::new(dummy_ctrl_tx),
        input_bus: Mutex::new(input_bus),
        media_pref: Arc::clone(&media_pref),
        low_bandwidth_mode: Arc::clone(&low_bw_arc),
        degraded_mode: Arc::clone(&degraded_arc),
        local_view_only: AtomicBool::new(false),
        host_audio_muted: AtomicBool::new(false),
        audio_unavailable_reason: Mutex::new(init_audio_unavail),
        viewport: Mutex::new(viewport_opt),
        audio_player: Mutex::new(audio_player_opt),
        conn: Mutex::new(Some(first_conn.clone())),
        pending_outgoing_files,
        pending_incoming_files,
        active_incoming_plans,
        received_frame_count: Arc::clone(&received_frame_count),
        last_received_frame_id: Arc::clone(&last_rx_frame_id),
    });
    *core.controller_handle.lock() = Some(Arc::clone(&handle_box));

    if will_init_audio {
        let aud_conn = first_conn.clone();
        let aud_handle = Arc::clone(&handle_box);
        let aud_core = Arc::clone(&core);
        let frame_dur_ms = cfg_snap.audio.frame_duration_ms;
        tokio::spawn(async move {
            if let Err(msg) = check_datagram_audio_support(&aud_conn) {
                *aud_handle.audio_unavailable_reason.lock() = Some(msg.clone());
                let active_sid = aud_handle.active_session_id();
                let mut snap = aud_core.snapshot.write();
                if snap.session_id == active_sid {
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
            let init_ep = aud_handle.session_epoch.load(Ordering::Relaxed);
            let res = tokio::task::spawn_blocking(move || {
                ControllerAudioPlayer::start(frame_dur_ms, init_ep)
            })
            .await;
            match res {
                Ok(Ok(player)) => {
                    if aud_handle.stop.load(Ordering::Relaxed) {
                        player.stop();
                        return;
                    }
                    player.set_epoch(aud_handle.session_epoch.load(Ordering::Relaxed));
                    let user_enabled = aud_handle.media_pref.lock().audio_user_enabled;
                    let (permitted, paused_by_qos) = {
                        let s = aud_core.snapshot.read();
                        (s.permissions.receive_audio, s.audio_paused)
                    };
                    let host_muted = aud_handle.host_audio_muted.load(Ordering::Relaxed);
                    player.set_muted(!permitted || !user_enabled || paused_by_qos || host_muted);
                    *aud_handle.audio_unavailable_reason.lock() = None;
                    *aud_handle.audio_player.lock() = Some(player);
                    let active_sid = aud_handle.active_session_id();
                    let mut snap = aud_core.snapshot.write();
                    if snap.session_id == active_sid {
                        apply_controller_audio_snapshot(
                            &mut snap,
                            permitted,
                            user_enabled,
                            paused_by_qos,
                            host_muted,
                            true,
                            None,
                        );
                    }
                }
                Ok(Err(rd_audio::AudioAvailability::DeviceUnavailable(msg)))
                | Ok(Err(rd_audio::AudioAvailability::DisabledNoDatagram(msg))) => {
                    *aud_handle.audio_unavailable_reason.lock() = Some(msg.clone());
                    let active_sid = aud_handle.active_session_id();
                    let mut snap = aud_core.snapshot.write();
                    if snap.session_id == active_sid {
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
        &initial_session_id,
        epoch,
        &opts.endpoint_id,
        &host_hello.device_name,
        granted,
        displays.clone(),
        active_disp_num,
        audio_available,
        &audio_status,
    );

    // Spawn supervisor task maintaining active session + seamless jittered-backoff auto-reconnect
    let sup_core = Arc::clone(&core);
    let sup_handle = Arc::clone(&handle_box);
    let sup_opts = opts;
    let sup_local = local_id;
    let sup_target = target;
    let sup_displays = displays;
    let sup_kf_trigger = kf_trigger;
    let sup_on_frame = on_frame_for_test;

    tokio::spawn(async move {
        let input_rx_shared = Arc::new(tokio::sync::Mutex::new(input_rx));
        let mut cur_session_id = initial_session_id;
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
                s.session_id = cur_session_id.clone();
                s.session_epoch = epoch;
            });
            sup_core.set_session_state(
                SessionFsmState::Active,
                SessionRole::Controller,
                &cur_session_id,
                epoch,
                &sup_opts.endpoint_id,
                &cur_host_name,
                granted,
                cur_displays.clone(),
                active_disp_num,
                audio_available,
                &audio_status,
            );
            // Reconcile local view_only & live audio state after `set_session_state` so reconnects
            // or async audio resolution are never clobbered by initial placeholders.
            {
                let local_vo = sup_handle.local_view_only.load(Ordering::Relaxed);
                let user_enabled = sup_handle.media_pref.lock().audio_user_enabled;
                let host_muted = sup_handle.host_audio_muted.load(Ordering::Relaxed);
                let has_player = sup_handle.audio_player.lock().is_some();
                let unavailable = sup_handle.audio_unavailable_reason.lock().clone();
                let mut snap = sup_core.snapshot.write();
                snap.view_only = local_vo || granted.is_view_only();
                let paused_by_qos = snap.audio_paused;
                apply_controller_audio_snapshot(
                    &mut snap,
                    granted.receive_audio,
                    user_enabled,
                    paused_by_qos,
                    host_muted,
                    has_player,
                    unavailable.as_deref(),
                );
            }

            let drop_reason = drive_single_controller_connection(
                Arc::clone(&sup_core),
                Arc::clone(&sup_handle),
                cur_conn.clone(),
                cur_send,
                cur_recv,
                epoch,
                &cur_session_id,
                &mut granted,
                &mut cur_displays,
                &mut active_disp_num,
                sup_opts.headless_viewport,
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
            // Always close and remove the dropped connection from `NetworkEngine::state.connections`
            // before exiting or attempting seamless reconnect.
            sup_core.network.disconnect(&cur_conn, "connection ended");
            *sup_handle.conn.lock() = None;
            // Drain any stale discrete/motion events accumulated during link stall/teardown.
            input_rx_shared.lock().await.clear_stale_events();

            let live_cfg = sup_core.config.read().clone();
            let viewport_closed_by_user = !sup_opts.headless_viewport
                && !sup_handle
                    .viewport
                    .lock()
                    .as_ref()
                    .is_some_and(|vp| vp.is_open());
            if viewport_closed_by_user {
                sup_handle.manual_disconnect.store(true, Ordering::Release);
            }

            let can_attempt_reconnect = !sup_handle.manual_disconnect.load(Ordering::Relaxed)
                && !sup_handle.stop.load(Ordering::Relaxed)
                && !sup_handle.permanent_reject.load(Ordering::Relaxed)
                && live_cfg.network.reconnect_enabled
                && sup_handle.auth_vault.lock().has_any_recovery_material();

            if !can_attempt_reconnect {
                break;
            }

            // Keep NativeViewportHandle ALIVE across reconnects and update badge for instant user visibility.
            if let Some(vp) = sup_handle.viewport.lock().as_ref() {
                vp.set_path_badge("断线重连中...");
            }

            let window_ms = sup_opts
                .reconnect_window_ms
                .unwrap_or(live_cfg.network.reconnect_window_ms)
                .clamp(2_000, 300_000);
            let max_attempts = sup_opts.max_reconnect_attempts.unwrap_or(32).max(1);
            info!(
                reason = %drop_reason,
                session_id = %cur_session_id,
                window_ms,
                max_attempts,
                "connection dropped unexpectedly; entering SessionFsmState::Reconnecting loop"
            );
            sup_core.set_session_state(
                SessionFsmState::Reconnecting,
                SessionRole::Controller,
                &cur_session_id,
                epoch,
                &sup_opts.endpoint_id,
                &cur_host_name,
                granted,
                cur_displays.clone(),
                active_disp_num,
                audio_available,
                "断线自动重连中...",
            );

            struct ReconnectedSession {
                conn: PeerConnection,
                send: SendStream,
                recv: RecvStream,
                auth: pb::AuthResult,
                host_hello: pb::HostHello,
                displays: Vec<DisplayInfo>,
                is_resumed: bool,
            }

            let deadline = Instant::now() + Duration::from_millis(window_ms);
            let mut attempt = 0u32;
            let mut retry_after_hint_ms = 0u32;
            let mut reconnected: Option<ReconnectedSession> = None;

            while Instant::now() < deadline && attempt < max_attempts {
                if should_abort_reconnect(&sup_handle, sup_opts.headless_viewport) {
                    break;
                }
                if !sup_handle.auth_vault.lock().has_any_recovery_material() {
                    break;
                }

                let backoff = compute_reconnect_backoff(attempt, retry_after_hint_ms);
                retry_after_hint_ms = 0;
                if !backoff.is_zero() {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    let wait_for = backoff.min(rem);
                    if !wait_for.is_zero()
                        && sleep_unless_reconnect_cancelled(
                            wait_for,
                            &sup_handle,
                            sup_opts.headless_viewport,
                        )
                        .await
                    {
                        break;
                    }
                }
                if Instant::now() >= deadline
                    || should_abort_reconnect(&sup_handle, sup_opts.headless_viewport)
                {
                    break;
                }

                attempt = attempt.saturating_add(1);
                sup_core.snapshot.write().reconnect_attempt = attempt;
                // Trigger immediate NIC topology health inspection so Wi-Fi/wired switches or
                // offline->online recoveries rebind sockets right away without waiting for the 3s timer.
                let _ = sup_core.network.check_health_once().await;

                let rem_dial = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(6))
                    .max(Duration::from_millis(600));

                // Stage A: Prioritize fast `ResumeToken` recovery if still available.
                let maybe_resume_tok = sup_handle.auth_vault.lock().resume_token_clone();
                if let Some(res_tok) = maybe_resume_tok {
                    if let Ok(Ok(new_conn)) =
                        tokio::time::timeout(rem_dial, sup_core.network.connect(sup_target.clone()))
                            .await
                    {
                        if should_abort_reconnect(&sup_handle, sup_opts.headless_viewport) {
                            sup_core
                                .network
                                .disconnect(&new_conn, "manual disconnect during resume");
                            break;
                        }
                        let last_fid = sup_handle.last_received_frame_id.load(Ordering::Relaxed);
                        let creds = HandshakeCreds::Resume {
                            prev_session_id: &cur_session_id,
                            resume_token: &res_tok,
                        };
                        match perform_controller_auth_handshake(
                            &new_conn,
                            &sup_local,
                            &sup_opts.endpoint_id,
                            creds,
                        )
                        .await
                        {
                            Ok((mut s, r, mut ar, hh, disps)) => {
                                // Persist rotated resume_token immediately BEFORE `send_controller_session_start`
                                // so a transient drop during SessionResume never loses the newly rotated token!
                                sup_handle.auth_vault.lock().set_resume_token(&ar.resume_token);
                                let resume_wire_tok = Zeroizing::new(ar.resume_token.clone());
                                ar.resume_token.zeroize();

                                let disp_w = disps
                                    .iter()
                                    .find(|d| d.numeric_id == hh.active_display_numeric_id)
                                    .map(|d| d.width)
                                    .unwrap_or(init_w);
                                let disp_h = disps
                                    .iter()
                                    .find(|d| d.numeric_id == hh.active_display_numeric_id)
                                    .map(|d| d.height)
                                    .unwrap_or(init_h);
                                let resume_resolved = resolve_connect_video_targets(
                                    &sup_opts, disp_w, disp_h, &live_cfg,
                                );
                                let resume_pref = sup_handle.media_pref.lock().clone();
                                match send_controller_session_start(
                                    &mut s,
                                    &ar,
                                    &hh,
                                    &live_cfg,
                                    &resume_resolved,
                                    &resume_pref,
                                    Some((
                                        cur_session_id.as_str(),
                                        resume_wire_tok.as_str(),
                                        last_fid,
                                    )),
                                    true,
                                )
                                .await
                                {
                                    Ok(()) => {
                                        reconnected = Some(ReconnectedSession {
                                            conn: new_conn,
                                            send: s,
                                            recv: r,
                                            auth: ar,
                                            host_hello: hh,
                                            displays: disps,
                                            is_resumed: true,
                                        });
                                        break;
                                    }
                                    Err(e) => {
                                        warn!(error = %e, attempt, "SessionResume send_start failed");
                                        close_controller_conn(
                                            &sup_core,
                                            &new_conn,
                                            20,
                                            "resume start failed",
                                        );
                                        continue;
                                    }
                                }
                            }
                            Err(fail) => {
                                warn!(
                                    error = %fail.err,
                                    attempt,
                                    rejected_by_host = fail.rejected_by_host,
                                    "SessionResume handshake failed"
                                );
                                close_controller_conn(&sup_core, &new_conn, 20, "resume failed");
                                retry_after_hint_ms = fail.retry_after_ms;
                                if fail.rejected_by_host && fail.retry_after_ms == 0 {
                                    // Host explicitly rejected the ResumeToken (expired, revoked, or host restarted).
                                    sup_handle.auth_vault.lock().clear_resume_token();
                                } else if fail.rejected_by_host
                                    && !fail.err.to_string().contains("频繁")
                                {
                                    // ResumeToken rejected with backoff hint (e.g. token expired/invalid); drop stale token
                                    // so Stage B fallback credential (if present) can re-authenticate cleanly.
                                    sup_handle.auth_vault.lock().clear_resume_token();
                                } else {
                                    // Pure network/timeout failure: keep ResumeToken for next backoff attempt.
                                    continue;
                                }
                            }
                        }
                    } else {
                        if attempt >= 2 {
                            let _ = sup_core.network.notify_network_change().await;
                        }
                        continue;
                    }
                }

                // Stage B: If `ResumeToken` expired or host lost in-memory state, seamlessly fall back
                // to zeroizing in-session one-time password / unattended password / trusted auth!
                let maybe_fallback = sup_handle.auth_vault.lock().peek_fallback();
                let Some((fb_method, fb_password)) = maybe_fallback else {
                    if sup_handle.auth_vault.lock().resume_token_clone().is_none() {
                        break;
                    }
                    continue;
                };

                if retry_after_hint_ms > 0 {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    let cool = Duration::from_millis(retry_after_hint_ms as u64).min(rem);
                    retry_after_hint_ms = 0;
                    if !cool.is_zero()
                        && sleep_unless_reconnect_cancelled(
                            cool,
                            &sup_handle,
                            sup_opts.headless_viewport,
                        )
                        .await
                    {
                        break;
                    }
                }
                if Instant::now() >= deadline
                    || should_abort_reconnect(&sup_handle, sup_opts.headless_viewport)
                {
                    break;
                }

                let rem_dial2 = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(6))
                    .max(Duration::from_millis(600));
                if let Ok(Ok(new_conn)) =
                    tokio::time::timeout(rem_dial2, sup_core.network.connect(sup_target.clone()))
                        .await
                {
                    if should_abort_reconnect(&sup_handle, sup_opts.headless_viewport) {
                        sup_core
                            .network
                            .disconnect(&new_conn, "manual disconnect during fallback re-auth");
                        break;
                    }
                    let fb_creds = HandshakeCreds::Fallback {
                        auth_method: fb_method,
                        password: &fb_password,
                        requested_preset: &sup_opts.requested_preset,
                        requested_permissions: Some(granted),
                    };
                    match perform_controller_auth_handshake(
                        &new_conn,
                        &sup_local,
                        &sup_opts.endpoint_id,
                        fb_creds,
                    )
                    .await
                    {
                        Ok((mut s, r, mut ar, hh, disps)) => {
                            {
                                let mut vault = sup_handle.auth_vault.lock();
                                // One-time session password is zeroized immediately after consumption!
                                vault.consume_if_one_time();
                                vault.set_resume_token(&ar.resume_token);
                            }
                            ar.resume_token.zeroize();

                            let disp_w = disps
                                .iter()
                                .find(|d| d.numeric_id == hh.active_display_numeric_id)
                                .map(|d| d.width)
                                .unwrap_or(init_w);
                            let disp_h = disps
                                .iter()
                                .find(|d| d.numeric_id == hh.active_display_numeric_id)
                                .map(|d| d.height)
                                .unwrap_or(init_h);
                            let fb_resolved =
                                resolve_connect_video_targets(&sup_opts, disp_w, disp_h, &live_cfg);
                            let fb_pref = sup_handle.media_pref.lock().clone();
                            match send_controller_session_start(
                                &mut s,
                                &ar,
                                &hh,
                                &live_cfg,
                                &fb_resolved,
                                &fb_pref,
                                None,
                                true,
                            )
                            .await
                            {
                                Ok(()) => {
                                    reconnected = Some(ReconnectedSession {
                                        conn: new_conn,
                                        send: s,
                                        recv: r,
                                        auth: ar,
                                        host_hello: hh,
                                        displays: disps,
                                        is_resumed: false,
                                    });
                                    break;
                                }
                                Err(e) => {
                                    warn!(error = %e, attempt, "fallback SessionStart send failed");
                                    close_controller_conn(
                                        &sup_core,
                                        &new_conn,
                                        20,
                                        "fallback start failed",
                                    );
                                }
                            }
                        }
                        Err(fail) => {
                            warn!(
                                error = %fail.err,
                                attempt,
                                rejected_by_host = fail.rejected_by_host,
                                "fallback re-authentication attempt failed"
                            );
                            close_controller_conn(&sup_core, &new_conn, 20, "fallback auth failed");
                            retry_after_hint_ms = fail.retry_after_ms;
                            if fail.rejected_by_host && !fail.err.to_string().contains("频繁") {
                                // Host permanently rejected the fallback credential (wrong password,
                                // unattended disabled, or blocked): scrub memory secrets and stop!
                                sup_handle.permanent_reject.store(true, Ordering::Release);
                                sup_handle.clear_reconnect_secrets();
                                break;
                            }
                        }
                    }
                } else if attempt >= 2 {
                    let _ = sup_core.network.notify_network_change().await;
                }
            }

            let Some(ReconnectedSession {
                conn: new_conn,
                send: new_send,
                recv: new_recv,
                auth: new_auth,
                host_hello: new_hh,
                displays: new_disps,
                is_resumed,
            }) = reconnected
            else {
                break;
            };

            // Verify monotonic epoch bump for in-process SessionResume, or valid epoch >= 1 for fresh re-auth!
            if (is_resumed && new_auth.session_epoch <= epoch) || new_auth.session_epoch == 0 {
                warn!(
                    old = epoch,
                    new = new_auth.session_epoch,
                    is_resumed,
                    "host returned invalid/non-monotonic epoch on reconnect; aborting"
                );
                close_controller_conn(&sup_core, &new_conn, 21, "non-monotonic epoch");
                break;
            }
            cur_session_id = new_auth.session_id.clone();
            *sup_handle.current_session_id.write() = cur_session_id.clone();
            epoch = new_auth.session_epoch;
            sup_handle.session_epoch.store(epoch, Ordering::Release);
            if let Some(p) = new_auth.granted_permissions.as_ref() {
                granted = perms_from_proto(p);
            }
            cur_host_name = new_hh.device_name;
            active_disp_num = new_hh.active_display_numeric_id;
            cur_displays = new_disps;
            *sup_handle.conn.lock() = Some(new_conn.clone());

            // Drain any inputs queued while reconnecting & reset audio jitter/sequence + viewport state
            input_rx_shared.lock().await.clear_stale_events();
            let effective_vo =
                sup_handle.local_view_only.load(Ordering::Relaxed) || granted.is_view_only();
            let user_audio_on = sup_handle.media_pref.lock().audio_user_enabled;
            let host_muted = sup_handle.host_audio_muted.load(Ordering::Relaxed);
            let paused_by_qos = sup_core.snapshot.read().audio_paused;
            if let Some(ap) = sup_handle.audio_player.lock().as_ref() {
                ap.set_epoch(epoch);
                let dgram_ok = check_datagram_audio_support(&new_conn).is_ok();
                ap.set_muted(
                    !dgram_ok || !granted.receive_audio || !user_audio_on || paused_by_qos || host_muted,
                );
            }
            let new_path_badge = sup_core
                .network
                .get_metrics(&new_conn)
                .active_path_kind
                .label();
            if let Some(vp) = sup_handle.viewport.lock().as_ref() {
                vp.set_view_only(effective_vo);
                vp.clear_for_new_config(active_disp_num, 1);
                if let Some(active_d) = cur_displays
                    .iter()
                    .find(|d| d.numeric_id == active_disp_num)
                    .or_else(|| cur_displays.first())
                {
                    vp.set_logical_display_size(active_d.width, active_d.height);
                }
                vp.set_path_badge(new_path_badge);
            }
            // Immediately request fresh IDR keyframe so video recovers with zero delay
            sup_kf_trigger.store(true, Ordering::Release);
            cur_conn = new_conn;
            cur_send = new_send;
            cur_recv = new_recv;
        }

        // Cleanup & zeroize all in-memory reconnect credentials
        sup_handle.stop.store(true, Ordering::Release);
        sup_handle.clear_reconnect_secrets();
        if let Some(vp) = sup_handle.viewport.lock().take() {
            vp.close();
        }
        if let Some(ap) = sup_handle.audio_player.lock().take() {
            ap.stop();
        }
        if let Some(c) = sup_handle.conn.lock().take() {
            sup_core.network.disconnect(&c, "session ended");
        }
        sup_core.network.disconnect(&cur_conn, "session ended");
        {
            let mut slot = sup_core.controller_handle.lock();
            if slot.as_ref().is_some_and(|h| Arc::ptr_eq(h, &sup_handle)) {
                *slot = None;
            }
        }

        let _ = sup_core.storage.record_session_history(&SessionHistoryRow {
            id: 0,
            session_id: cur_session_id.clone(),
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
            &cur_session_id,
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

fn should_abort_reconnect(handle: &ActiveControllerHandle, headless_viewport: bool) -> bool {
    if handle.manual_disconnect.load(Ordering::Relaxed)
        || handle.stop.load(Ordering::Relaxed)
        || handle.permanent_reject.load(Ordering::Relaxed)
    {
        return true;
    }
    if !headless_viewport
        && !handle
            .viewport
            .lock()
            .as_ref()
            .is_some_and(|vp| vp.is_open())
    {
        handle.manual_disconnect.store(true, Ordering::Release);
        return true;
    }
    false
}

/// Sleeps up to `duration`, returning `true` immediately if the user manually disconnects
/// or closes the native viewport window during the backoff interval.
async fn sleep_unless_reconnect_cancelled(
    duration: Duration,
    handle: &ActiveControllerHandle,
    headless_viewport: bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        if should_abort_reconnect(handle, headless_viewport) {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(Duration::from_millis(100));
        tokio::select! {
            _ = handle.stop_notify.notified() => {
                if should_abort_reconnect(handle, headless_viewport) {
                    return true;
                }
            }
            _ = tokio::time::sleep(step) => {}
        }
    }
}

enum HandshakeCreds<'a> {
    Initial {
        auth_method: &'a str,
        invite_id: &'a str,
        invite_token: &'a str,
        password: &'a str,
        requested_preset: &'a str,
        requested_permissions: Option<SessionPermissions>,
    },
    Resume {
        prev_session_id: &'a str,
        resume_token: &'a str,
    },
    Fallback {
        auth_method: &'a str,
        password: &'a str,
        requested_preset: &'a str,
        requested_permissions: Option<SessionPermissions>,
    },
}

struct HandshakeFailure {
    err: RdError,
    retry_after_ms: u32,
    rejected_by_host: bool,
}

impl From<RdError> for HandshakeFailure {
    fn from(err: RdError) -> Self {
        Self {
            err,
            retry_after_ms: 0,
            rejected_by_host: false,
        }
    }
}

async fn perform_controller_auth_handshake(
    conn: &PeerConnection,
    local_id: &rd_core::DeviceIdentity,
    expected_host_id: &str,
    creds: HandshakeCreds<'_>,
) -> std::result::Result<
    (
        SendStream,
        RecvStream,
        pb::AuthResult,
        pb::HostHello,
        Vec<DisplayInfo>,
    ),
    HandshakeFailure,
> {
    let remote_tls_id = conn.remote_endpoint_id();
    if !expected_host_id.is_empty() && remote_tls_id != expected_host_id {
        return Err(HandshakeFailure {
            err: RdError::Security("对端 TLS EndpointId 与目标主机不匹配".into()),
            retry_after_ms: 0,
            rejected_by_host: true,
        });
    }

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

    let hh_frame = tokio::time::timeout(
        Duration::from_secs(10),
        read_control_frame(&mut ctrl_recv, |_, mt, _, _| {
            if mt != MessageType::HostHello {
                return Err(RdError::Protocol("期望 HostHello".into()));
            }
            Ok(())
        }),
    )
    .await
    .map_err(|_| RdError::Timeout("等待 HostHello 超时".into()))??;
    let host_hello: pb::HostHello = hh_frame.decode_proto()?;
    if host_hello.protocol_version != PROTOCOL_VERSION as u32
        || (!host_hello.host_endpoint_id.is_empty() && host_hello.host_endpoint_id != remote_tls_id)
    {
        return Err(HandshakeFailure {
            err: RdError::Security("HostHello 协议版本或主机身份校验失败".into()),
            retry_after_ms: 0,
            rejected_by_host: true,
        });
    }
    let displays: Vec<DisplayInfo> = host_hello
        .displays
        .iter()
        .take(32)
        .map(display_from_proto)
        .collect();

    let (mut auth_req, auth_timeout) = match creds {
        HandshakeCreds::Initial {
            auth_method,
            invite_id,
            invite_token,
            password,
            requested_preset,
            requested_permissions,
        } => (
            pb::AuthRequest {
                auth_method: auth_method.to_string(),
                invite_id: invite_id.to_string(),
                invite_token: invite_token.to_string(),
                password: password.to_string(),
                resume_token: String::new(),
                previous_session_id: String::new(),
                requested_preset: requested_preset.to_string(),
                requested_permissions: requested_permissions.as_ref().map(perms_to_proto),
            },
            Duration::from_secs(48),
        ),
        HandshakeCreds::Resume {
            prev_session_id,
            resume_token,
        } => (
            pb::AuthRequest {
                auth_method: "resume".into(),
                invite_id: String::new(),
                invite_token: String::new(),
                password: String::new(),
                resume_token: resume_token.to_string(),
                previous_session_id: prev_session_id.to_string(),
                requested_preset: String::new(),
                requested_permissions: None,
            },
            Duration::from_secs(8),
        ),
        HandshakeCreds::Fallback {
            auth_method,
            password,
            requested_preset,
            requested_permissions,
        } => (
            pb::AuthRequest {
                auth_method: auth_method.to_string(),
                invite_id: String::new(),
                invite_token: String::new(),
                password: password.to_string(),
                resume_token: String::new(),
                previous_session_id: String::new(),
                requested_preset: requested_preset.to_string(),
                requested_permissions: requested_permissions.as_ref().map(perms_to_proto),
            },
            Duration::from_secs(12),
        ),
    };

    let auth_frame_res = ControlFrame::from_proto(MessageType::AuthRequest, 2, 0, &auth_req);
    // Immediately scrub temporary protobuf credential strings regardless of encode/send outcome
    auth_req.password.zeroize();
    auth_req.invite_token.zeroize();
    auth_req.resume_token.zeroize();
    let auth_cf = auth_frame_res?;
    stream::send_control(&mut ctrl_send, &auth_cf).await?;

    let ar_frame = tokio::time::timeout(
        auth_timeout,
        read_control_frame(&mut ctrl_recv, |_, mt, _, _| {
            if mt != MessageType::AuthResult {
                return Err(RdError::Protocol("期望 AuthResult".into()));
            }
            Ok(())
        }),
    )
    .await
    .map_err(|_| RdError::Timeout("等待对端认证结果超时".into()))??;
    let mut auth_res: pb::AuthResult = ar_frame.decode_proto()?;
    if !auth_res.accepted {
        auth_res.resume_token.zeroize();
        return Err(HandshakeFailure {
            err: RdError::Auth(auth_res.reason),
            retry_after_ms: auth_res.retry_after_ms,
            rejected_by_host: true,
        });
    }

    Ok((ctrl_send, ctrl_recv, auth_res, host_hello, displays))
}

#[allow(clippy::too_many_arguments)]
async fn send_controller_session_start(
    ctrl_send: &mut SendStream,
    auth_res: &pb::AuthResult,
    host_hello: &pb::HostHello,
    cfg_snap: &rd_core::AppConfig,
    resolved: &ResolvedVideoTargets,
    active_pref: &ActiveMediaPreference,
    resume_info: Option<(&str, &str, u64)>,
    replay_active_pref_on_fresh_start: bool,
) -> Result<()> {
    let epoch = auth_res.session_epoch;
    if let Some((sid, tok, last_fid)) = resume_info {
        let mut msg = pb::SessionResume {
            session_id: sid.into(),
            resume_token: tok.into(),
            last_received_frame_id: last_fid,
        };
        let cf_res = ControlFrame::from_proto(MessageType::SessionResume, 3, epoch, &msg);
        msg.resume_token.zeroize();
        stream::send_control(ctrl_send, &cf_res?).await?;

        // Immediately replay active user video & audio preferences on SessionResume so a
        // constrained/low-bandwidth session NEVER resets back to 60fps / 6Mbps after reconnect!
        let sq = pb::SetQuality {
            preset_id: active_pref.preset_id.clone(),
            max_width: active_pref.max_width,
            max_height: active_pref.max_height,
            target_fps: active_pref.target_fps,
            max_bitrate_kbps: active_pref.max_bitrate_kbps,
            adaptive: active_pref.adaptive,
            degradation_policy: active_pref.degradation_policy.clone(),
            min_bitrate_kbps: active_pref.min_bitrate_kbps,
            min_fps: active_pref.min_fps,
        };
        stream::send_control(
            ctrl_send,
            &ControlFrame::from_proto(MessageType::SetQuality, 4, epoch, &sq)?,
        )
        .await?;

        if !active_pref.audio_user_enabled {
            let ac = pb::AudioControl {
                enabled: false,
                muted: true,
                reason: "resume_audio_pref".into(),
                target_bitrate_kbps: 0,
                channels: 0,
                dtx: true,
                congestion_paused: false,
            };
            stream::send_control(
                ctrl_send,
                &ControlFrame::from_proto(MessageType::AudioControl, 5, epoch, &ac)?,
            )
            .await?;
        }
    } else {
        let (req_w, req_h, req_fps, req_br) = if replay_active_pref_on_fresh_start {
            (
                active_pref.max_width,
                active_pref.max_height,
                active_pref.target_fps,
                active_pref.max_bitrate_kbps,
            )
        } else {
            (
                resolved.wire_width,
                resolved.wire_height,
                resolved.target_fps,
                resolved.target_bitrate_kbps,
            )
        };
        let msg = pb::SessionStart {
            session_id: auth_res.session_id.clone(),
            preferred_display_numeric_id: host_hello.active_display_numeric_id,
            requested_width: req_w,
            requested_height: req_h,
            requested_fps: req_fps,
            requested_bitrate_kbps: req_br,
            prefer_view_only: auth_res
                .granted_permissions
                .as_ref()
                .map(|p| !p.control_mouse && !p.control_keyboard)
                .unwrap_or(false),
            audio_config: Some(pb::AudioConfig {
                enabled: cfg_snap.audio.enabled && active_pref.audio_user_enabled,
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

        if replay_active_pref_on_fresh_start {
            let sq = pb::SetQuality {
                preset_id: active_pref.preset_id.clone(),
                max_width: active_pref.max_width,
                max_height: active_pref.max_height,
                target_fps: active_pref.target_fps,
                max_bitrate_kbps: active_pref.max_bitrate_kbps,
                adaptive: active_pref.adaptive,
                degradation_policy: active_pref.degradation_policy.clone(),
                min_bitrate_kbps: active_pref.min_bitrate_kbps,
                min_fps: active_pref.min_fps,
            };
            stream::send_control(
                ctrl_send,
                &ControlFrame::from_proto(MessageType::SetQuality, 4, epoch, &sq)?,
            )
            .await?;

            if !active_pref.audio_user_enabled {
                let ac = pb::AudioControl {
                    enabled: false,
                    muted: true,
                    reason: "fallback_reauth_audio_pref".into(),
                    target_bitrate_kbps: 0,
                    channels: 0,
                    dtx: true,
                    congestion_paused: false,
                };
                stream::send_control(
                    ctrl_send,
                    &ControlFrame::from_proto(MessageType::AudioControl, 5, epoch, &ac)?,
                )
                .await?;
            }
        } else if resolved.has_explicit_override
            || !resolved.adaptive
            || resolved.degradation_policy != DegradationPolicy::Balanced
        {
            // Always propagate explicit video targets, degradation policy, or ABR toggle so host ABR
            // starts with the user's exact low-bandwidth/clarity preference on frame 1.
            let sq = pb::SetQuality {
                preset_id: resolved.preset_id.clone(),
                max_width: resolved.wire_width,
                max_height: resolved.wire_height,
                target_fps: resolved.target_fps,
                max_bitrate_kbps: resolved.target_bitrate_kbps,
                adaptive: resolved.adaptive,
                degradation_policy: resolved.degradation_policy.as_str().to_string(),
                min_bitrate_kbps: 0,
                min_fps: 0,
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
    stream_slot: &mut SendStream,
    channel: ChannelId,
    session_epoch: u32,
    cf: &ControlFrame,
) -> bool {
    if stream::send_control(stream_slot, cf).await.is_ok() {
        return true;
    }
    warn!(?channel, "input stream write failed; attempting to reopen");
    match conn.open_channel_uni(channel, session_epoch).await {
        Ok(new_s) => {
            *stream_slot = new_s;
            stream::send_control(stream_slot, cf).await.is_ok()
        }
        Err(e) => {
            warn!(?channel, error = %e, "reopening input stream failed");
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
    headless_viewport: bool,
    input_rx_shared: Arc<tokio::sync::Mutex<ControllerInputRx>>,
    kf_trigger: Arc<AtomicBool>,
    clipboard_mgr: Arc<ClipboardSyncManager>,
    on_frame_for_test: Option<FrameHook>,
) -> String {
    let conn_stop = Arc::new(AtomicBool::new(false));
    let last_peer_activity_ms = Arc::new(AtomicU64::new(unix_ms()));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlFrame>(128);
    *handle.ctrl_tx.lock() = ctrl_tx.clone();

    let rx_pipe = Arc::new(Mutex::new(VideoRxPipeline::new(VideoRxConfig::default())));
    rx_pipe.lock().set_session_epoch(session_epoch);

    let path_watcher = core.network.watch_paths(&conn);
    let topo_epoch = Arc::new(AtomicU32::new(1));
    let disp_num_arc = Arc::new(AtomicU32::new(*active_disp_num));

    // Seed conservative initial controller file limiter budget if starting over Relay
    {
        let init_ps = path_watcher.latest();
        let ft_cfg = core.config.read().file_transfer.clone();
        core.file_limiter.set_adaptive_enabled(ft_cfg.adaptive_limit);
        if ft_cfg.adaptive_limit && init_ps.active_path_kind == PathKind::Relay {
            core.file_limiter.set_budget_kbps(128);
        }
    }

    // Control Writer Task
    let cw_stop = Arc::clone(&conn_stop);
    let cw_notify = Arc::clone(&handle.stop_notify);
    let cw_task = tokio::spawn(async move {
        while let Some(cf) = ctrl_rx.recv().await {
            if cw_stop.load(Ordering::Relaxed) {
                break;
            }
            if stream::send_control(&mut ctrl_send, &cf).await.is_err() {
                cw_stop.store(true, Ordering::Release);
                cw_notify.notify_waiters();
                break;
            }
        }
    });

    // Dual-Track Input Sender Task:
    // - Channel 1 (`KeyboardButton`, priority +100): strictly discrete Key/MouseButton/Shortcut/Unicode/InputReset.
    // - Channel 2 (`PointerMotion`, priority +40) + Datagram: adaptive-rate coalesced MouseMoveAbs/Rel/Wheel
    //   with guaranteed trailing-edge final coordinate delivery and pre-click cursor sync.
    let in_stop = Arc::clone(&conn_stop);
    let in_core = Arc::clone(&core);
    let in_conn = conn.clone();
    let in_disp = Arc::clone(&disp_num_arc);
    let in_topo = Arc::clone(&topo_epoch);
    let in_rx = Arc::clone(&input_rx_shared);
    let in_path_rx = path_watcher.receiver();
    let in_low_bw = Arc::clone(&handle.low_bandwidth_mode);
    let in_degraded = Arc::clone(&handle.degraded_mode);
    let in_task = tokio::spawn(async move {
        let mut kb_send = match in_conn
            .open_channel_uni(ChannelId::KeyboardButton, session_epoch)
            .await
        {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "failed to open Channel 1 reliable input stream");
                in_stop.store(true, Ordering::Relaxed);
                close_controller_conn(&in_core, &in_conn, 25, "input channel open failed");
                return;
            }
        };
        let mut ptr_send: Option<SendStream> = in_conn
            .open_channel_uni(ChannelId::PointerMotion, session_epoch)
            .await
            .ok();

        let mut fallback_seq = 1u64;
        let mut last_motion_sent = Instant::now() - Duration::from_secs(1);
        let mut rx_guard = in_rx.lock().await;

        async fn flush_abs_move(
            in_conn: &PeerConnection,
            ptr_send: &mut Option<SendStream>,
            kb_send: &mut SendStream,
            session_epoch: u32,
            ps: &rd_network::PathSnapshot,
            m: crate::input_queue::PendingAbsMove,
        ) -> bool {
            let loss = ps.window_packet_loss_rate.max(ps.packet_loss_rate);
            let prefer_reliable = ps.active_path_kind == PathKind::Relay
                || loss > 0.02
                || in_conn.max_datagram_size().is_none();

            if !prefer_reliable {
                let dg = PointerMotionDatagram {
                    session_epoch,
                    pointer_seq: m.pointer_seq,
                    topology_epoch: m.topology_epoch,
                    display_numeric_id: m.display_numeric_id,
                    x_norm: m.x_norm,
                    y_norm: m.y_norm,
                };
                if in_conn.send_datagram(dg.encode()).is_ok() {
                    return true;
                }
            }

            let msg = pb::InputEvent {
                pointer_seq: m.pointer_seq,
                topology_epoch: m.topology_epoch,
                display_numeric_id: m.display_numeric_id,
                kind: Some(pb::input_event::Kind::MouseAbs(pb::MouseAbsoluteMove {
                    x_norm: m.x_norm,
                    y_norm: m.y_norm,
                })),
            };
            let Ok(cf) = ControlFrame::from_proto(
                MessageType::InputEvent,
                m.pointer_seq,
                session_epoch,
                &msg,
            ) else {
                return true;
            };

            if ptr_send.is_none() {
                *ptr_send = in_conn
                    .open_channel_uni(ChannelId::PointerMotion, session_epoch)
                    .await
                    .ok();
            }
            if let Some(ps_stream) = ptr_send.as_mut() {
                if send_reliable_input_frame(
                    in_conn,
                    ps_stream,
                    ChannelId::PointerMotion,
                    session_epoch,
                    &cf,
                )
                .await
                {
                    return true;
                }
                *ptr_send = None;
            }
            // Last-resort fallback only if dedicated PointerMotion stream failed to open
            send_reliable_input_frame(
                in_conn,
                kb_send,
                ChannelId::KeyboardButton,
                session_epoch,
                &cf,
            )
            .await
        }

        async fn flush_abs_move_before_discrete(
            in_conn: &PeerConnection,
            kb_send: &mut SendStream,
            session_epoch: u32,
            m: crate::input_queue::PendingAbsMove,
        ) -> bool {
            let msg = pb::InputEvent {
                pointer_seq: m.pointer_seq,
                topology_epoch: m.topology_epoch,
                display_numeric_id: m.display_numeric_id,
                kind: Some(pb::input_event::Kind::MouseAbs(pb::MouseAbsoluteMove {
                    x_norm: m.x_norm,
                    y_norm: m.y_norm,
                })),
            };
            let Ok(cf) = ControlFrame::from_proto(
                MessageType::InputEvent,
                m.pointer_seq,
                session_epoch,
                &msg,
            ) else {
                return true;
            };
            // Send pre-action cursor sync on the SAME `KeyboardButton` stream right ahead of the
            // discrete key/click so QUIC FIFO ordering guarantees the cursor lands before the
            // action executes and is never discarded by `InputOrderGuard` click barrier ordering.
            send_reliable_input_frame(
                in_conn,
                kb_send,
                ChannelId::KeyboardButton,
                session_epoch,
                &cf,
            )
            .await
        }

        async fn send_pointer_event(
            in_conn: &PeerConnection,
            ptr_send: &mut Option<SendStream>,
            kb_send: &mut SendStream,
            session_epoch: u32,
            cf: &ControlFrame,
        ) -> bool {
            if ptr_send.is_none() {
                *ptr_send = in_conn
                    .open_channel_uni(ChannelId::PointerMotion, session_epoch)
                    .await
                    .ok();
            }
            if let Some(ps_stream) = ptr_send.as_mut() {
                if send_reliable_input_frame(
                    in_conn,
                    ps_stream,
                    ChannelId::PointerMotion,
                    session_epoch,
                    cf,
                )
                .await
                {
                    return true;
                }
                *ptr_send = None;
            }
            send_reliable_input_frame(
                in_conn,
                kb_send,
                ChannelId::KeyboardButton,
                session_epoch,
                cf,
            )
            .await
        }

        while !in_stop.load(Ordering::Relaxed) {
            let ps = in_path_rx.borrow().clone();
            let loss = ps.window_packet_loss_rate.max(ps.packet_loss_rate);
            let rtt = ps.selected_rtt_ms.unwrap_or(20.0);
            let motion_interval = adaptive_motion_interval(
                ps.active_path_kind,
                rtt,
                loss,
                in_low_bw.load(Ordering::Relaxed),
                in_degraded.load(Ordering::Relaxed),
            );

            // If coalesced motion is already waiting and the pacing window elapsed, flush immediately
            // ONLY if no high-priority discrete event is ready (biased check via try_recv first).
            if let Ok(ev) = rx_guard.reliable_rx.try_recv() {
                // Flush latest pending abs position on the same reliable stream right before a discrete action
                if matches!(
                    ev,
                    ViewportInputEvent::Key { .. }
                        | ViewportInputEvent::MouseButton { .. }
                        | ViewportInputEvent::UnicodeText(_)
                ) {
                    if let Some(m) = rx_guard.take_pending_abs() {
                        last_motion_sent = Instant::now();
                        let _ = flush_abs_move_before_discrete(
                            &in_conn,
                            &mut kb_send,
                            session_epoch,
                            m,
                        )
                        .await;
                    }
                }
                fallback_seq += 1;
                let ok = match ev {
                    ViewportInputEvent::ReleaseAllInputs(reason) => {
                        if let Ok(cf) = ControlFrame::from_proto(
                            MessageType::InputReset,
                            fallback_seq,
                            session_epoch,
                            &pb::InputReset { reason },
                        ) {
                            send_reliable_input_frame(
                                &in_conn,
                                &mut kb_send,
                                ChannelId::KeyboardButton,
                                session_epoch,
                                &cf,
                            )
                            .await
                        } else {
                            true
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
                                send_reliable_input_frame(
                                    &in_conn,
                                    &mut kb_send,
                                    ChannelId::KeyboardButton,
                                    session_epoch,
                                    &cf,
                                )
                                .await
                            } else {
                                true
                            }
                        } else {
                            true
                        }
                    }
                };
                if !ok {
                    warn!("Channel 1 reliable input stream unrecoverable; triggering session reconnect");
                    in_stop.store(true, Ordering::Relaxed);
                    close_controller_conn(&in_core, &in_conn, 25, "reliable input failed");
                    break;
                }
                continue;
            }

            if rx_guard.has_pending_motion() && last_motion_sent.elapsed() >= motion_interval {
                last_motion_sent = Instant::now();
                if let Some(m) = rx_guard.take_pending_abs() {
                    if !flush_abs_move(&in_conn, &mut ptr_send, &mut kb_send, session_epoch, &ps, m).await {
                        in_stop.store(true, Ordering::Relaxed);
                        close_controller_conn(&in_core, &in_conn, 25, "pointer stream failed");
                        break;
                    }
                }
                if let Some((dx, dy)) = rx_guard.take_pending_rel() {
                    fallback_seq += 1;
                    let msg = pb::InputEvent {
                        pointer_seq: fallback_seq,
                        topology_epoch: in_topo.load(Ordering::Relaxed),
                        display_numeric_id: in_disp.load(Ordering::Relaxed),
                        kind: Some(pb::input_event::Kind::MouseRel(pb::MouseRelativeMove {
                            dx,
                            dy,
                        })),
                    };
                    if let Ok(cf) = ControlFrame::from_proto(
                        MessageType::InputEvent,
                        fallback_seq,
                        session_epoch,
                        &msg,
                    ) {
                        if !send_pointer_event(&in_conn, &mut ptr_send, &mut kb_send, session_epoch, &cf).await {
                            in_stop.store(true, Ordering::Relaxed);
                            close_controller_conn(&in_core, &in_conn, 25, "pointer rel failed");
                            break;
                        }
                    }
                }
                if let Some((dx, dy)) = rx_guard.take_pending_wheel() {
                    fallback_seq += 1;
                    let msg = pb::InputEvent {
                        pointer_seq: fallback_seq,
                        topology_epoch: in_topo.load(Ordering::Relaxed),
                        display_numeric_id: in_disp.load(Ordering::Relaxed),
                        kind: Some(pb::input_event::Kind::MouseWheel(pb::MouseWheelEvent {
                            dx: dx as i32,
                            dy: dy as i32,
                        })),
                    };
                    if let Ok(cf) = ControlFrame::from_proto(
                        MessageType::InputEvent,
                        fallback_seq,
                        session_epoch,
                        &msg,
                    ) {
                        if !send_pointer_event(&in_conn, &mut ptr_send, &mut kb_send, session_epoch, &cf).await {
                            in_stop.store(true, Ordering::Relaxed);
                            close_controller_conn(&in_core, &in_conn, 25, "pointer wheel failed");
                            break;
                        }
                    }
                }
                continue;
            }

            let has_motion = rx_guard.has_pending_motion();
            let motion_notify = rx_guard.motion_notify();
            let wait_dur = if has_motion {
                motion_interval.saturating_sub(last_motion_sent.elapsed())
            } else {
                Duration::from_millis(80)
            };

            let ev_opt = tokio::select! {
                biased;
                ev = rx_guard.reliable_rx.recv() => Some(ev),
                _ = motion_notify.notified(), if !has_motion => None,
                _ = tokio::time::sleep(wait_dur) => None,
            };

            if let Some(maybe_ev) = ev_opt {
                let Some(ev) = maybe_ev else { break };
                if matches!(
                    ev,
                    ViewportInputEvent::Key { .. }
                        | ViewportInputEvent::MouseButton { .. }
                        | ViewportInputEvent::UnicodeText(_)
                ) {
                    if let Some(m) = rx_guard.take_pending_abs() {
                        last_motion_sent = Instant::now();
                        let _ = flush_abs_move_before_discrete(
                            &in_conn,
                            &mut kb_send,
                            session_epoch,
                            m,
                        )
                        .await;
                    }
                }
                fallback_seq += 1;
                let ok = match ev {
                    ViewportInputEvent::ReleaseAllInputs(reason) => {
                        if let Ok(cf) = ControlFrame::from_proto(
                            MessageType::InputReset,
                            fallback_seq,
                            session_epoch,
                            &pb::InputReset { reason },
                        ) {
                            send_reliable_input_frame(
                                &in_conn,
                                &mut kb_send,
                                ChannelId::KeyboardButton,
                                session_epoch,
                                &cf,
                            )
                            .await
                        } else {
                            true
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
                                send_reliable_input_frame(
                                    &in_conn,
                                    &mut kb_send,
                                    ChannelId::KeyboardButton,
                                    session_epoch,
                                    &cf,
                                )
                                .await
                            } else {
                                true
                            }
                        } else {
                            true
                        }
                    }
                };
                if !ok {
                    warn!("Channel 1 reliable input stream unrecoverable; triggering session reconnect");
                    in_stop.store(true, Ordering::Relaxed);
                    close_controller_conn(&in_core, &in_conn, 25, "reliable input failed");
                    break;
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
    let dg_activity = Arc::clone(&last_peer_activity_ms);
    let dg_task = tokio::spawn(async move {
        while !dg_stop.load(Ordering::Relaxed) {
            let Ok(raw) = dg_conn.read_datagram().await else {
                break;
            };
            if raw.len() < 2 {
                continue;
            }
            dg_activity.store(unix_ms(), Ordering::Relaxed);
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
    let uni_activity = Arc::clone(&last_peer_activity_ms);
    let uni_task = tokio::spawn(async move {
        let mut uni_children = tokio::task::JoinSet::new();
        while !uni_stop.load(Ordering::Relaxed) {
            while uni_children.try_join_next().is_some() {}
            let (uhdr, recv) = match uni_conn.accept_uni_with_header().await {
                Ok(v) => v,
                Err(_) => break,
            };
            if uhdr.session_epoch != session_epoch {
                continue;
            }
            uni_activity.store(unix_ms(), Ordering::Relaxed);
            match uhdr.channel {
                ChannelId::Video => {
                    let rx_p = Arc::clone(&uni_rx_pipe);
                    let ct = uni_ctrl_tx.clone();
                    let disp_fn = uni_dispatch.clone();
                    let eff_br = {
                        let s = uni_core.snapshot.read();
                        if s.effective_bitrate_kbps > 0 {
                            s.effective_bitrate_kbps
                        } else {
                            s.target_bitrate_kbps
                        }
                    };
                    let rx_timeout = if eff_br > 0 && eff_br <= 250 {
                        Duration::from_secs(15)
                    } else if eff_br > 0 && eff_br <= 600 {
                        Duration::from_secs(12)
                    } else if eff_br > 0 && eff_br <= 1500 {
                        Duration::from_secs(9)
                    } else {
                        Duration::from_secs(6)
                    };
                    uni_children.spawn(async move {
                        if let Ok(pkt) = rd_network::stream::recv_video_short_stream(
                            recv,
                            4 * 1024 * 1024,
                            rx_timeout,
                        )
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
                    uni_children.spawn(async move {
                        let host_perms = core_c.snapshot.read().permissions;
                        let local_clip_perms = controller_clipboard_perms(&host_perms);
                        let mut r = recv;
                        let _ = clip_c
                            .apply_incoming_stream_dynamic(&mut r, &local_clip_perms, max_b)
                            .await;
                    });
                }
                ChannelId::FileTransfer => {
                    let h_c = Arc::clone(&uni_handle);
                    let core_c = Arc::clone(&uni_core);
                    let stop_c = Arc::clone(&uni_stop);
                    let rem_c = uni_handle.peer_id.clone();
                    uni_children.spawn(async move {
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

    // Periodic Bidirectional Heartbeat Watchdog / ReceiverReport / PathWatch task
    let tick_stop = Arc::clone(&conn_stop);
    let tick_core = Arc::clone(&core);
    let tick_handle = Arc::clone(&handle);
    let tick_conn = conn.clone();
    let tick_ctrl = ctrl_tx.clone();
    let tick_rx_pipe = Arc::clone(&rx_pipe);
    let tick_kf = Arc::clone(&kf_trigger);
    let tick_activity = Arc::clone(&last_peer_activity_ms);
    let tick_task = tokio::spawn(async move {
        let mut ping_seq = 0u64;
        let mut last_path = PathKind::Unknown;
        let mut last_ping_at = Instant::now();
        while !tick_stop.load(Ordering::Relaxed) {
            let hb_cfg_ms = tick_core
                .config
                .read()
                .network
                .quic
                .heartbeat_interval_ms
                .clamp(250, 5_000);
            let step_ms = (hb_cfg_ms / 3).clamp(100, 250);
            tokio::time::sleep(Duration::from_millis(step_ms)).await;
            if tick_stop.load(Ordering::Relaxed)
                || tick_handle.manual_disconnect.load(Ordering::Relaxed)
                || tick_handle.stop.load(Ordering::Relaxed)
            {
                tick_stop.store(true, Ordering::Release);
                tick_handle.stop_notify.notify_waiters();
                break;
            }
            if !headless_viewport
                && !tick_handle
                    .viewport
                    .lock()
                    .as_ref()
                    .is_some_and(|vp| vp.is_open())
            {
                tick_handle.manual_disconnect.store(true, Ordering::Release);
                tick_stop.store(true, Ordering::Release);
                tick_handle.stop_notify.notify_waiters();
                break;
            }
            let watchdog_timeout_ms = (hb_cfg_ms * 3).clamp(1_000, 10_000);
            let idle_ms = unix_ms().saturating_sub(tick_activity.load(Ordering::Relaxed));
            if tick_conn.raw().close_reason().is_some() || idle_ms > watchdog_timeout_ms {
                warn!(
                    idle_ms,
                    watchdog_timeout_ms,
                    quic_closed = tick_conn.raw().close_reason().is_some(),
                    "controller watchdog detected dead connection; triggering auto-reconnect"
                );
                tick_stop.store(true, Ordering::Release);
                close_controller_conn(&tick_core, &tick_conn, 28, "controller heartbeat timeout");
                tick_handle.stop_notify.notify_waiters();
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
                t.cwnd_bytes = ps.cwnd_bytes;
                t.bandwidth_estimate_kbps = ps.bandwidth_estimate_kbps;
                t.packet_loss_rate = ps.window_packet_loss_rate;
            });
            if ps.active_path_kind != last_path {
                last_path = ps.active_path_kind;
                if let Some(vp) = tick_handle.viewport.lock().as_ref() {
                    vp.set_path_badge(ps.active_path_kind.label());
                }
                // Apply conservative upload protection immediately when falling back to Relay
                if ps.active_path_kind == PathKind::Relay
                    && tick_core.config.read().file_transfer.adaptive_limit
                {
                    let cur_lim = tick_core.file_limiter.budget_kbps();
                    if cur_lim > 256 {
                        tick_core.file_limiter.set_budget_kbps(128);
                    }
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
                let (eff_br, eff_fps) = {
                    let s = tick_core.snapshot.read();
                    (
                        s.effective_bitrate_kbps
                            .max(s.target_bitrate_kbps)
                            .max(MIN_VIDEO_BITRATE_KBPS),
                        s.effective_fps.max(s.target_fps).max(MIN_VIDEO_FPS),
                    )
                };
                let rtt_ms = ps.selected_rtt_ms.unwrap_or(20.0);
                let approx_frame_bytes =
                    ((eff_br as usize) * 125 / (eff_fps as usize)).clamp(1_024, 65_536);
                let mut rxp = tick_rx_pipe.lock();
                rxp.update_network_conditions(rtt_ms, eff_br, approx_frame_bytes);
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
                let est_e2e_ms = rtt_ms as f64 * 0.5 + dec_ms;
                let rep = rxp.maybe_build_receiver_report(
                    rfps,
                    dec_ms,
                    qdepth,
                    est_e2e_ms,
                    ps.window_packet_loss_rate as f64,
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
                t.packet_loss_rate = ps.window_packet_loss_rate;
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

            let ping_interval = Duration::from_millis(hb_cfg_ms.min(2_000));
            if last_ping_at.elapsed() >= ping_interval {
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
        }
    });

    // Dedicated Asynchronous Clipboard Sync Task (isolated from Ping/ABR/IDR tick_task and paced!)
    let clip_stop = Arc::clone(&conn_stop);
    let clip_core = Arc::clone(&core);
    let clip_conn = conn.clone();
    let clip_ctrl = ctrl_tx.clone();
    let clip_mgr_tx = Arc::clone(&clipboard_mgr);
    let clip_task = tokio::spawn(async move {
        let mut last_skip_notice = Instant::now() - Duration::from_secs(30);
        while !clip_stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(450)).await;
            if clip_stop.load(Ordering::Relaxed) {
                break;
            }
            let (perms_now, eff_br, degraded, low_bw) = {
                let s = clip_core.snapshot.read();
                (
                    s.permissions,
                    s.effective_bitrate_kbps.max(s.target_bitrate_kbps),
                    s.degraded,
                    s.low_bandwidth_mode,
                )
            };
            let max_b = clip_core
                .config
                .read()
                .clipboard
                .max_text_bytes
                .min(MAX_CLIPBOARD_BYTES);
            let local_clip_perms = controller_clipboard_perms(&perms_now);
            if let Ok(Some(ch)) = clip_mgr_tx.poll_local_change(&local_clip_perms, max_b) {
                let est_bw = clip_core
                    .telemetry
                    .snapshot()
                    .bandwidth_estimate_kbps
                    .unwrap_or(eff_br.max(300));
                let policy = ClipboardTransferPolicy::for_bandwidth_kbps(
                    est_bw,
                    max_b,
                    degraded || low_bw,
                );
                match build_clipboard_update_frame(session_epoch, &ch, &policy) {
                    Ok(cf) => {
                        if clip_ctrl.send(cf).await.is_ok() {
                            let _ = send_clipboard_stream_paced(
                                &clip_conn,
                                session_epoch,
                                &ch,
                                &policy,
                                &clip_stop,
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        if last_skip_notice.elapsed() >= Duration::from_secs(10) {
                            last_skip_notice = Instant::now();
                            clip_core.emit(SessionEvent::Notice {
                                level: "warn".into(),
                                message: e.to_string(),
                            });
                        }
                    }
                }
            }
        }
    });

    // Control Reader loop (this task drives connection lifetime and handles VideoConfig / DisplayList / FileOffer / Stop)
    let mut exit_reason = "stream closed".to_string();
    while !conn_stop.load(Ordering::Relaxed) {
        let frame_res = tokio::select! {
            biased;
            _ = handle.stop_notify.notified() => {
                if conn_stop.load(Ordering::Relaxed)
                    || handle.manual_disconnect.load(Ordering::Relaxed)
                    || handle.stop.load(Ordering::Relaxed)
                {
                    exit_reason = "connection stopped".into();
                    break;
                }
                continue;
            }
            _ = conn.closed() => {
                exit_reason = "quic connection closed".into();
                break;
            }
            res = read_control_frame(&mut ctrl_recv, |_, _, _, ep| {
                if ep != session_epoch {
                    return Err(RdError::Protocol("控制流会话代数不匹配".into()));
                }
                Ok(())
            }) => res,
        };
        let cf = match frame_res {
            Ok(f) => f,
            Err(e) => {
                exit_reason = e.to_string();
                break;
            }
        };
        last_peer_activity_ms.store(unix_ms(), Ordering::Relaxed);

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
                        if let Some(active_d) = displays
                            .iter()
                            .find(|d| d.numeric_id == vcfg.display_numeric_id)
                            .or_else(|| displays.first())
                        {
                            vp.set_logical_display_size(active_d.width, active_d.height);
                        }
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
                        if let Some(active_d) = displays.iter().find(|d| d.numeric_id == *active_disp_num) {
                            vp.set_logical_display_size(active_d.width, active_d.height);
                        }
                    }
                    let mut snap = core.snapshot.write();
                    snap.displays = displays.clone();
                    snap.active_display_numeric_id = *active_disp_num;
                    snap.topology_epoch = epoch_val;
                }
            }
            MessageType::ClipboardUpdate => {
                if let Ok(upd) = cf.decode_proto::<pb::ClipboardUpdate>() {
                    let max_b = core
                        .config
                        .read()
                        .clipboard
                        .max_text_bytes
                        .min(MAX_CLIPBOARD_BYTES);
                    let local_clip_perms = controller_clipboard_perms(granted);
                    let _ = clipboard_mgr.register_remote_update(&upd, &local_clip_perms, max_b);
                }
            }
            MessageType::QosStatus => {
                if let Ok(qos) = cf.decode_proto::<pb::QosStatus>() {
                    handle
                        .low_bandwidth_mode
                        .store(qos.low_bandwidth_mode, Ordering::Relaxed);
                    handle.degraded_mode.store(qos.degraded, Ordering::Relaxed);

                    let ft_cfg = core.config.read().file_transfer.clone();
                    let resolved_ft = ft_cfg.resolve_budget_kbps(qos.remote_file_budget_kbps, u32::MAX);
                    if resolved_ft == u32::MAX {
                        core.file_limiter.set_unlimited();
                    } else {
                        core.file_limiter.set_budget_kbps(resolved_ft);
                    }

                    let user_enabled = handle.media_pref.lock().audio_user_enabled;
                    let host_muted = handle.host_audio_muted.load(Ordering::Relaxed);
                    let has_player = {
                        let g = handle.audio_player.lock();
                        if let Some(ap) = g.as_ref() {
                            ap.set_muted(
                                !granted.receive_audio
                                    || !user_enabled
                                    || qos.audio_paused
                                    || host_muted,
                            );
                            true
                        } else {
                            false
                        }
                    };
                    let unavailable = handle.audio_unavailable_reason.lock().clone();
                    {
                        let mut snap = core.snapshot.write();
                        if qos.effective_width > 0 {
                            snap.effective_width = qos.effective_width;
                        }
                        if qos.effective_height > 0 {
                            snap.effective_height = qos.effective_height;
                        }
                        if qos.effective_fps > 0 {
                            snap.effective_fps = qos.effective_fps;
                        }
                        if qos.effective_bitrate_kbps > 0 {
                            snap.effective_bitrate_kbps = qos.effective_bitrate_kbps;
                        }
                        snap.low_bandwidth_mode = qos.low_bandwidth_mode;
                        if qos.audio_bitrate_kbps > 0 {
                            snap.audio_bitrate_kbps = qos.audio_bitrate_kbps.clamp(12, 64);
                        }
                        snap.file_transfer_budget_kbps = qos.remote_file_budget_kbps;
                        apply_controller_audio_snapshot(
                            &mut snap,
                            granted.receive_audio,
                            user_enabled,
                            qos.audio_paused,
                            host_muted,
                            has_player,
                            unavailable.as_deref(),
                        );
                    }
                    core.set_degraded_fsm(qos.degraded);
                    core.telemetry.update_with(|t| {
                        t.degraded = qos.degraded;
                        t.low_bandwidth_mode = qos.low_bandwidth_mode;
                        t.audio_paused = qos.audio_paused;
                        t.file_transfer_budget_kbps = Some(qos.remote_file_budget_kbps);
                    });
                }
            }
            MessageType::AudioControl => {
                if let Ok(ac) = cf.decode_proto::<pb::AudioControl>() {
                    let user_enabled = handle.media_pref.lock().audio_user_enabled;
                    let host_muted = !ac.enabled || ac.muted;
                    handle
                        .host_audio_muted
                        .store(host_muted, Ordering::Relaxed);
                    let has_player = {
                        let g = handle.audio_player.lock();
                        if let Some(ap) = g.as_ref() {
                            ap.set_muted(
                                !granted.receive_audio
                                    || !user_enabled
                                    || ac.congestion_paused
                                    || host_muted,
                            );
                            true
                        } else {
                            false
                        }
                    };
                    let unavailable = handle.audio_unavailable_reason.lock().clone();
                    let mut snap = core.snapshot.write();
                    if ac.target_bitrate_kbps > 0 {
                        snap.audio_bitrate_kbps = ac.target_bitrate_kbps.clamp(12, 64);
                    }
                    apply_controller_audio_snapshot(
                        &mut snap,
                        granted.receive_audio,
                        user_enabled,
                        ac.congestion_paused,
                        host_muted,
                        has_player,
                        unavailable.as_deref(),
                    );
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
                        if matches!(err_msg.code, 4001 | 4003 | 4030) {
                            handle.permanent_reject.store(true, Ordering::Release);
                            handle.clear_reconnect_secrets();
                        }
                        exit_reason = err_msg.message;
                        break;
                    }
                }
            }
            MessageType::Ping => {
                if let Ok(p) = cf.decode_proto::<pb::Ping>() {
                    let pong = pb::Pong {
                        ping_timestamp_us: p.timestamp_us,
                        host_timestamp_us: rd_core::monotonic_us(),
                        sequence: p.sequence,
                    };
                    if let Ok(out) = ControlFrame::from_proto(
                        MessageType::Pong,
                        cf.request_id,
                        session_epoch,
                        &pong,
                    ) {
                        let _ = ctrl_tx.try_send(out);
                    }
                }
            }
            MessageType::Pong => {
                if let Ok(pong) = cf.decode_proto::<pb::Pong>() {
                    let now_us = rd_core::monotonic_us();
                    let rtt_ms = now_us.saturating_sub(pong.ping_timestamp_us) as f32 / 1000.0;
                    if rtt_ms.is_finite() && rtt_ms < 10_000.0 {
                        // Record control-channel Ping/Pong RTT separately so it never pollutes QUIC min_rtt baseline.
                        core.telemetry.record_app_rtt_ms(rtt_ms);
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
                        let local_vo = handle.local_view_only.load(Ordering::Relaxed);
                        let effective_view_only = local_vo || granted.is_view_only();
                        let (was_view_only, paused_by_qos) = {
                            let s = core.snapshot.read();
                            (s.view_only, s.audio_paused)
                        };
                        if effective_view_only && !was_view_only {
                            let _ = handle
                                .input_bus
                                .lock()
                                .push_release_all("permissions_view_only".into());
                        }
                        if let Some(vp) = handle.viewport.lock().as_ref() {
                            vp.set_view_only(effective_view_only);
                        }
                        let user_enabled = handle.media_pref.lock().audio_user_enabled;
                        let host_muted = handle.host_audio_muted.load(Ordering::Relaxed);
                        let has_player = {
                            let g = handle.audio_player.lock();
                            if let Some(ap) = g.as_ref() {
                                ap.set_muted(
                                    !granted.receive_audio
                                        || !user_enabled
                                        || paused_by_qos
                                        || host_muted,
                                );
                                true
                            } else {
                                false
                            }
                        };
                        let unavailable = handle.audio_unavailable_reason.lock().clone();
                        {
                            let mut snap = core.snapshot.write();
                            snap.permissions = *granted;
                            snap.view_only = effective_view_only;
                            snap.clipboard_enabled =
                                granted.clipboard_read || granted.clipboard_write;
                            apply_controller_audio_snapshot(
                                &mut snap,
                                granted.receive_audio,
                                user_enabled,
                                paused_by_qos,
                                host_muted,
                                has_player,
                                unavailable.as_deref(),
                            );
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
                        handle.permanent_reject.store(true, Ordering::Release);
                        handle.manual_disconnect.store(true, Ordering::Release);
                        handle.clear_reconnect_secrets();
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
    clip_task.abort();
    cw_task.abort();
    exit_reason
}
