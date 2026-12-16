use parking_lot::{Mutex, RwLock};
use rd_capture::enumerate_displays;
use rd_codec::probe_encode_capabilities;
use rd_core::{
    unix_ms, AppConfig, CapabilityManifest, DegradationPolicy, DeviceIdentity, DisplayInfo,
    EmbeddedRelayAccessMode, NetworkConfig, QualityPresetId, RdError, Result, SessionPermissions,
    TrustStatus, MAX_VIDEO_BITRATE_KBPS, MAX_VIDEO_FPS, MIN_VIDEO_BITRATE_KBPS, MIN_VIDEO_FPS,
};
use rd_file_transfer::{prepare_incoming_receive, prepare_outgoing_offer, TransferRateLimiter};
use rd_input::{create_input_injector, InputInjector};
use rd_network::{
    DedicatedChannelProbeResult, EndpointId, LanPeer, NetworkDiagnostics, NetworkEngine,
    RelayAccessAuthorizer,
};
use rd_protocol::{pb, write_clipboard_stream, ControlFrame, MessageType, MAX_CLIPBOARD_BYTES};
use rd_render::{probe_decode_capabilities, NativeDisplayFit, ViewportInputEvent};
use rd_security::{
    clear_cloudflare_tunnel_token, load_or_create_secret_key, reset_identity_secret_key,
    save_cloudflare_tunnel_token, AuthRateLimiter, ConnectionInvite, InviteManager, InviteSummary,
    PasswordGuard, ResumeTokenManager,
};
use rd_storage::{
    QualityProfileRow, RelayConfigRow, SecurityAuditRow, SessionHistoryRow, Storage,
    TrustedDeviceRow,
};
use rd_telemetry::{export_sanitized_diagnostics, TelemetryHub, TelemetrySnapshot};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::controller::{run_controller_session, ActiveControllerHandle};
use crate::dedicated_channel::{DedicatedChannelManager, DedicatedChannelStatus};
use crate::events::SessionEvent;
use crate::host::{handle_incoming_connection, ActiveHostHandle};
use crate::state::{
    AuthDecision, ConnectOptions, SessionFsmState, SessionRole, SessionSnapshot, TransferUiItem,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsSummary {
    pub identity: Option<DeviceIdentity>,
    pub effective_policy: rd_core::EffectivePolicy,
    pub network: Option<NetworkDiagnostics>,
    pub dedicated_channel: Option<DedicatedChannelStatus>,
    pub telemetry: TelemetrySnapshot,
    pub host_stats: Option<rd_media::HostVideoStats>,
    pub viewport_stats: Option<rd_render::NativeViewportStats>,
}

pub struct SharedNodeCore {
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub config: RwLock<AppConfig>,
    pub local_password_hash: RwLock<Option<String>>,
    pub local_endpoint_id: RwLock<Option<EndpointId>>,
    pub local_identity: RwLock<Option<DeviceIdentity>>,
    pub network: NetworkEngine,
    pub dedicated_channel: DedicatedChannelManager,
    pub storage: Arc<Storage>,
    pub invites: Arc<InviteManager>,
    pub resume_mgr: Arc<ResumeTokenManager>,
    pub rate_limiter: Arc<AuthRateLimiter>,
    pub telemetry: Arc<TelemetryHub>,
    pub events_tx: broadcast::Sender<SessionEvent>,
    pub snapshot: RwLock<SessionSnapshot>,
    pub pending_auth: Mutex<HashMap<String, tokio::sync::oneshot::Sender<AuthDecision>>>,
    pub transfers: Mutex<HashMap<u64, TransferUiItem>>,
    pub file_limiter: Arc<TransferRateLimiter>,
    pub next_transfer_id: AtomicU64,
    pub next_epoch: AtomicU32,
    pub reserved_epoch_ceiling: AtomicU32,
    pub capture_backend: RwLock<String>,
    pub injector_factory: RwLock<Arc<dyn Fn() -> Box<dyn InputInjector> + Send + Sync>>,
    pub auto_approve_for_test: RwLock<Option<SessionPermissions>>,
    pub headless_audio: AtomicBool,
    pub host_takeover_lock: tokio::sync::Mutex<()>,
    pub host_handle: Mutex<Option<Arc<ActiveHostHandle>>>,
    pub controller_handle: Mutex<Option<Arc<ActiveControllerHandle>>>,
    pub node_started: AtomicBool,
}

const EPOCH_RESERVE_STEP: u32 = 32;

impl SharedNodeCore {
    pub fn alloc_epoch(&self) -> u32 {
        let ep = self.next_epoch.fetch_add(1, Ordering::Relaxed);
        let ceiling = self.reserved_epoch_ceiling.load(Ordering::Relaxed);
        if ep >= ceiling {
            let new_ceiling = ep.saturating_add(EPOCH_RESERVE_STEP).min(u32::MAX - 65_536);
            self.reserved_epoch_ceiling
                .store(new_ceiling, Ordering::Relaxed);
            let _ = self
                .storage
                .set_setting("last_session_epoch", &new_ceiling.to_string());
        }
        ep
    }

    pub fn emit(&self, ev: SessionEvent) {
        let _ = self.events_tx.send(ev);
    }

    pub fn receive_dir(&self) -> PathBuf {
        let raw = self.config.read().file_transfer.receive_dir.clone();
        if raw.trim().is_empty() {
            self.data_dir.join("downloads")
        } else {
            PathBuf::from(raw)
        }
    }

    pub fn record_transfer_item(&self, item: TransferUiItem) {
        self.transfers.lock().insert(item.transfer_id, item.clone());
        self.emit(SessionEvent::FileTransferUpdated(item));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_session_state(
        &self,
        state: SessionFsmState,
        role: SessionRole,
        session_id: &str,
        session_epoch: u32,
        peer_endpoint_id: &str,
        peer_name: &str,
        permissions: SessionPermissions,
        displays: Vec<DisplayInfo>,
        active_display_numeric_id: u32,
        audio_available: bool,
        audio_status: &str,
    ) {
        {
            let mut snap = self.snapshot.write();
            let _ = snap.state.transition(state);
            snap.state = state;
            snap.role = role;
            snap.session_id = session_id.to_string();
            snap.session_epoch = session_epoch;
            snap.peer_endpoint_id = peer_endpoint_id.to_string();
            snap.peer_device_name = peer_name.to_string();
            snap.permissions = permissions;
            if !displays.is_empty() || state == SessionFsmState::Closed || state == SessionFsmState::Idle
            {
                snap.displays = displays;
            }
            snap.active_display_numeric_id = active_display_numeric_id;
            snap.audio_available = audio_available;
            snap.audio_status = audio_status.to_string();
            snap.clipboard_enabled = permissions.clipboard_read || permissions.clipboard_write;
            // Only compute `view_only` once permissions have actually been negotiated (Active/Degraded/Reconnecting);
            // during Connecting/Authenticating, default placeholder permissions must NOT latch the UI into view-only.
            snap.view_only = matches!(
                state,
                SessionFsmState::Active | SessionFsmState::Degraded | SessionFsmState::Reconnecting
            ) && permissions.is_view_only();
            snap.degraded = state == SessionFsmState::Degraded;
            if state != SessionFsmState::Reconnecting {
                snap.reconnect_attempt = 0;
            }
            if matches!(state, SessionFsmState::Closed | SessionFsmState::Idle) {
                snap.low_bandwidth_mode = false;
                snap.audio_paused = false;
                snap.audio_user_enabled = true;
                snap.audio_bitrate_kbps = 64;
                snap.file_transfer_budget_kbps = 0;
                snap.effective_width = 0;
                snap.effective_height = 0;
                snap.effective_fps = 0;
                snap.effective_bitrate_kbps = 0;
            }
        }
        self.emit(SessionEvent::SessionStateChanged {
            state,
            role,
            session_id: session_id.to_string(),
            peer_endpoint_id: peer_endpoint_id.to_string(),
            peer_name: peer_name.to_string(),
            session_epoch,
        });
    }

    /// Transitions between `Active` and `Degraded` cleanly without clobbering `Reconnecting`/`Closed`,
    /// emitting `SessionStateChanged` only when the FSM state actually changes.
    pub fn set_degraded_fsm(&self, degraded: bool) {
        let emit_payload = {
            let mut snap = self.snapshot.write();
            snap.degraded = degraded;
            let next = if degraded && snap.state == SessionFsmState::Active {
                Some(SessionFsmState::Degraded)
            } else if !degraded && snap.state == SessionFsmState::Degraded {
                Some(SessionFsmState::Active)
            } else {
                None
            };
            if let Some(target_state) = next {
                let _ = snap.state.transition(target_state);
                snap.state = target_state;
                Some((
                    target_state,
                    snap.role,
                    snap.session_id.clone(),
                    snap.peer_endpoint_id.clone(),
                    snap.peer_device_name.clone(),
                    snap.session_epoch,
                ))
            } else {
                None
            }
        };
        if let Some((state, role, session_id, peer_endpoint_id, peer_name, session_epoch)) =
            emit_payload
        {
            self.emit(SessionEvent::SessionStateChanged {
                state,
                role,
                session_id,
                peer_endpoint_id,
                peer_name,
                session_epoch,
            });
        }
    }
}

pub struct RemoteDesktopNode {
    pub core: Arc<SharedNodeCore>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RemoteDesktopNode {
    pub fn open(data_dir: &Path, config_path: Option<&Path>) -> Result<Self> {
        rd_platform_windows::sysinfo::ensure_private_dir(data_dir)?;
        let storage = Arc::new(Storage::open(&data_dir.join("db"))?);
        let cfg_path = config_path
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("config.toml"));

        let mut config = if cfg_path.exists() {
            let raw = std::fs::read_to_string(&cfg_path)
                .map_err(|e| RdError::Config(format!("读取配置文件失败: {e}")))?;
            AppConfig::from_toml_str(&raw)?
        } else {
            let def = AppConfig::default();
            if let Ok(toml_str) = def.to_toml_string() {
                let _ = std::fs::write(&cfg_path, toml_str);
            }
            def
        };
        let pwd_hash = storage
            .get_setting("host_password_hash")
            .ok()
            .flatten()
            .filter(|s| PasswordGuard::is_valid_phc_hash(s));
        // Security baseline: unattended access MUST stay OFF unless a valid Argon2id host password exists
        if config.security.unattended_access && pwd_hash.is_none() {
            config.security.unattended_access = false;
            if let Ok(toml_str) = config.to_toml_string() {
                let _ = std::fs::write(&cfg_path, toml_str);
            }
        }
        let (events_tx, _) = broadcast::channel(256);
        let rate_limiter = Arc::new(AuthRateLimiter::new(config.security.max_auth_attempts));
        let resume_ttl_ms = config.network.reconnect_window_ms.clamp(5_000, 300_000);
        let init_epoch_base = storage
            .reserve_epoch_base(EPOCH_RESERVE_STEP)
            .unwrap_or(1)
            .max(1);
        let init_epoch_ceiling = init_epoch_base.saturating_add(EPOCH_RESERVE_STEP - 1);

        let file_limiter = Arc::new(TransferRateLimiter::default());
        file_limiter.set_adaptive_enabled(config.file_transfer.adaptive_limit);

        let core = Arc::new(SharedNodeCore {
            data_dir: data_dir.to_path_buf(),
            config_path: cfg_path,
            config: RwLock::new(config.clone()),
            local_password_hash: RwLock::new(pwd_hash),
            local_endpoint_id: RwLock::new(None),
            local_identity: RwLock::new(None),
            network: NetworkEngine::new(),
            dedicated_channel: DedicatedChannelManager::new(data_dir.to_path_buf()),
            storage,
            invites: Arc::new(InviteManager::new()),
            resume_mgr: Arc::new(ResumeTokenManager::new(resume_ttl_ms)),
            rate_limiter,
            telemetry: Arc::new(TelemetryHub::new(config.telemetry.sample_interval_ms)),
            events_tx,
            snapshot: RwLock::new(SessionSnapshot::default()),
            pending_auth: Mutex::new(HashMap::new()),
            transfers: Mutex::new(HashMap::new()),
            file_limiter,
            next_transfer_id: AtomicU64::new(1),
            next_epoch: AtomicU32::new(init_epoch_base),
            reserved_epoch_ceiling: AtomicU32::new(init_epoch_ceiling),
            capture_backend: RwLock::new("dxgi".into()),
            injector_factory: RwLock::new(Arc::new(create_input_injector)),
            auto_approve_for_test: RwLock::new(None),
            headless_audio: AtomicBool::new(false),
            host_takeover_lock: tokio::sync::Mutex::new(()),
            host_handle: Mutex::new(None),
            controller_handle: Mutex::new(None),
            node_started: AtomicBool::new(false),
        });

        Ok(Self {
            core,
            accept_task: Mutex::new(None),
        })
    }

    fn build_embedded_relay_authorizer(&self) -> RelayAccessAuthorizer {
        let core = Arc::clone(&self.core);
        Arc::new(move |peer: EndpointId| {
            if core
                .local_endpoint_id
                .read()
                .is_some_and(|local| local == peer)
            {
                return true;
            }
            let peer_str = peer.to_string();
            let emb = core.config.read().network.embedded_relay.clone();
            match emb.access_mode {
                EmbeddedRelayAccessMode::Everyone => true,
                EmbeddedRelayAccessMode::AllowlistOnly => {
                    is_endpoint_in_allowlist_or_trusted(&core, &emb.allowlist_endpoint_ids, &peer_str)
                }
                EmbeddedRelayAccessMode::TrustedAndInvites => {
                    is_endpoint_in_allowlist_or_trusted(&core, &emb.allowlist_endpoint_ids, &peer_str)
                        || core
                            .invites
                            .list_active()
                            .iter()
                            .any(|inv| !inv.redeemed)
                }
            }
        })
    }

    pub async fn start(&self) -> Result<DeviceIdentity> {
        self.stop_accept_loop();
        let key = load_or_create_secret_key(&self.core.data_dir)?;
        let local_ep = key.public();
        *self.core.local_endpoint_id.write() = Some(local_ep);
        let caps = CapabilityManifest {
            video_encode: probe_encode_capabilities(),
            video_decode: probe_decode_capabilities(),
            hdr: false,
        };
        let cfg = self.core.config.read().clone();

        // Reconcile embedded loopback iroh-relay + managed cloudflared BEFORE starting Iroh Endpoint
        // so the local relay is already listening if auto-registered as a custom relay.
        let dc_status = self
            .core
            .dedicated_channel
            .reconcile(&cfg, self.build_embedded_relay_authorizer(), false)
            .await;
        if let Some(err) = dc_status.last_error {
            self.core.emit(SessionEvent::Notice {
                level: "warn".into(),
                message: format!("内置专用通道提示: {err}"),
            });
        }

        let id = self
            .core
            .network
            .start(
                key,
                cfg.application.name.clone(),
                caps,
                cfg.network.clone(),
                cfg.security.clone(),
            )
            .await?;

        let _ = self
            .core
            .storage
            .upsert_local_device(&id.endpoint_id, &id.device_name);
        *self.core.local_identity.write() = Some(id.clone());
        self.core.node_started.store(true, Ordering::Release);

        // Start incoming QUIC connection accept loop
        let core_acc = Arc::clone(&self.core);
        let handle = tokio::spawn(async move {
            loop {
                match core_acc.network.accept().await {
                    Ok(conn) => {
                        let c2 = Arc::clone(&core_acc);
                        tokio::spawn(async move {
                            handle_incoming_connection(c2, conn).await;
                        });
                    }
                    Err(e) => {
                        if !core_acc.node_started.load(Ordering::Relaxed) {
                            break;
                        }
                        warn!(error = %e, "host accept loop ended or failed");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        });
        *self.accept_task.lock() = Some(handle);

        self.core.emit(SessionEvent::NodeStarted {
            endpoint_id: id.endpoint_id.clone(),
            device_name: id.device_name.clone(),
        });
        Ok(id)
    }

    fn stop_accept_loop(&self) {
        self.core.node_started.store(false, Ordering::Release);
        if let Some(h) = self.accept_task.lock().take() {
            h.abort();
        }
    }

    /// Synchronously stops any managed `cloudflared` tunnel child process and embedded relay
    /// (safe to call from synchronous process-exit hooks).
    pub fn stop_dedicated_channel_sync(&self) {
        self.core.dedicated_channel.stop_sync();
    }

    pub async fn shutdown(&self) {
        self.disconnect();
        self.stop_accept_loop();
        self.core.network.shutdown().await;
        self.core.dedicated_channel.shutdown().await;
    }

    // ---- Test Helpers ----
    pub fn set_capture_backend_for_test(&self, backend: &str) {
        *self.core.capture_backend.write() = backend.to_string();
    }

    pub fn set_injector_factory_for_test(
        &self,
        factory: Arc<dyn Fn() -> Box<dyn InputInjector> + Send + Sync>,
    ) {
        *self.core.injector_factory.write() = factory;
    }

    pub fn set_auto_approve_for_test(&self, perms: Option<SessionPermissions>) {
        *self.core.auto_approve_for_test.write() = perms;
    }

    pub fn set_headless_audio(&self, headless: bool) {
        self.core.headless_audio.store(headless, Ordering::Relaxed);
    }

    pub fn set_network_mode_for_test(&self, cfg: NetworkConfig) {
        self.core.config.write().network = cfg;
    }

    // ---- Security / Identity / Invites ----
    pub fn set_host_password(&self, password: &str) -> Result<()> {
        let hash = PasswordGuard::hash_password(password)?;
        self.core.storage.set_setting("host_password_hash", &hash)?;
        *self.core.local_password_hash.write() = Some(hash);
        let _ = self
            .core
            .storage
            .append_security_audit("password_updated", "local", "updated Argon2id host password");
        Ok(())
    }

    pub fn clear_host_password(&self) -> Result<()> {
        self.core.storage.set_setting("host_password_hash", "")?;
        *self.core.local_password_hash.write() = None;
        let disabled_unattended = {
            let mut cfg = self.core.config.write();
            if cfg.security.unattended_access {
                cfg.security.unattended_access = false;
                if let Ok(toml_str) = cfg.to_toml_string() {
                    let _ = std::fs::write(&self.core.config_path, toml_str);
                }
                true
            } else {
                false
            }
        };
        let _ = self
            .core
            .storage
            .append_security_audit("password_cleared", "local", "cleared host password");
        if disabled_unattended {
            let _ = self.core.storage.append_security_audit(
                "unattended_disabled_password_cleared",
                "local",
                "automatically disabled unattended access because host password was cleared",
            );
        }
        Ok(())
    }

    pub fn has_host_password(&self) -> bool {
        self.core
            .local_password_hash
            .read()
            .as_deref()
            .is_some_and(PasswordGuard::is_valid_phc_hash)
    }

    pub fn create_invite(&self, ttl_seconds: Option<u64>) -> Result<ConnectionInvite> {
        let addr = self.core.network.get_address()?;
        let cfg = self.core.config.read().clone();
        let ttl = ttl_seconds
            .unwrap_or(cfg.security.invite_expiry_seconds)
            .clamp(30, 86400);
        let mut relay_urls: Vec<String> = addr.relay_urls().map(|u| u.to_string()).collect();
        let policy = cfg.effective_policy();
        if policy.custom_relay_active {
            for custom in policy.active_custom_relays {
                let norm = custom.trim().trim_end_matches('/');
                if !norm.is_empty()
                    && !relay_urls
                        .iter()
                        .any(|u| u.trim().trim_end_matches('/').eq_ignore_ascii_case(norm))
                {
                    relay_urls.push(custom);
                }
            }
        }
        let direct_addrs: Vec<String> = addr.ip_addrs().map(|sa| sa.to_string()).collect();
        let inv = self.core.invites.issue(
            addr.id.to_string(),
            relay_urls,
            direct_addrs,
            ttl,
        );
        let _ = self.core.storage.append_security_audit(
            "invite_created",
            &addr.id.to_string(),
            &format!("invite_id={}, ttl={ttl}s", inv.invite_id),
        );
        Ok(inv)
    }

    pub fn revoke_all_invites(&self) {
        self.core.invites.revoke_all();
        let _ = self
            .core
            .storage
            .append_security_audit("invites_revoked", "local", "all active invites revoked");
    }

    pub fn list_active_invites(&self) -> Vec<InviteSummary> {
        self.core.invites.list_active()
    }

    pub async fn reset_device_identity(&self) -> Result<DeviceIdentity> {
        self.disconnect();
        self.core.invites.revoke_all();
        self.core.resume_mgr.revoke_all();
        let _ = self.core.storage.clear_all_trust_relations();
        let _ = reset_identity_secret_key(&self.core.data_dir)?;
        let _ = self.core.storage.append_security_audit(
            "identity_reset",
            "local",
            "reset device SecretKey and cleared old trust relations",
        );
        self.start().await
    }

    // ---- Session Control ----
    pub async fn connect(&self, opts: ConnectOptions) -> Result<()> {
        self.connect_with_frame_hook(opts, None).await
    }

    pub async fn connect_with_frame_hook(
        &self,
        opts: ConnectOptions,
        on_frame: Option<crate::controller::FrameHook>,
    ) -> Result<()> {
        if let Some(prev) = self.core.controller_handle.lock().take() {
            prev.disconnect(&self.core);
        }
        run_controller_session(Arc::clone(&self.core), opts, on_frame).await?;
        Ok(())
    }

    pub fn disconnect(&self) {
        if let Some(ctrl) = self.core.controller_handle.lock().take() {
            ctrl.disconnect(&self.core);
        }
        if let Some(host) = self.core.host_handle.lock().take() {
            host.emergency_stop(&self.core, "本地结束当前被控会话");
        }
    }

    pub fn emergency_stop(&self, reason: &str) {
        if let Some(host) = self.core.host_handle.lock().take() {
            host.emergency_stop(&self.core, reason);
        }
        if let Some(ctrl) = self.core.controller_handle.lock().take() {
            ctrl.disconnect(&self.core);
        }
        self.core.emit(SessionEvent::EmergencyStopped {
            reason: reason.to_string(),
        });
    }

    pub fn approve_auth_prompt(
        &self,
        request_id: &str,
        permissions: SessionPermissions,
    ) -> Result<()> {
        let tx = self
            .core
            .pending_auth
            .lock()
            .remove(request_id)
            .ok_or_else(|| RdError::Auth("待审批连接请求不存在或已超时".into()))?;
        tx.send(AuthDecision::Approve(permissions))
            .map_err(|_| RdError::Auth("发送审批决定失败".into()))
    }

    pub fn reject_auth_prompt(&self, request_id: &str, reason: &str) -> Result<()> {
        let tx = self
            .core
            .pending_auth
            .lock()
            .remove(request_id)
            .ok_or_else(|| RdError::Auth("待审批连接请求不存在或已超时".into()))?;
        tx.send(AuthDecision::Reject(reason.to_string()))
            .map_err(|_| RdError::Auth("发送拒绝决定失败".into()))
    }

    pub fn update_active_permissions(&self, permissions: SessionPermissions) -> Result<()> {
        let host = self
            .core
            .host_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Protocol("当前没有活跃的被控会话".into()))?;
        host.update_permissions(&self.core, permissions);
        Ok(())
    }

    pub async fn switch_display(&self, display_id: &str, numeric_id: u32) -> Result<()> {
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Protocol("当前没有活跃的控制端会话".into()))?;
        let ep = ctrl.session_epoch.load(Ordering::Relaxed);
        let cf = ControlFrame::from_proto(
            MessageType::DisplaySwitch,
            0,
            ep,
            &pb::DisplaySwitch {
                display_numeric_id: numeric_id,
                display_id: display_id.to_string(),
            },
        )?;
        ctrl.send_control(cf);
        Ok(())
    }

    pub fn set_quality_preset(&self, preset_id: &str, adaptive: bool) -> Result<()> {
        let trimmed = preset_id.trim().to_ascii_lowercase();
        if trimmed == "clarity" {
            return self.set_video_params_with_policy(
                0,
                0,
                30,
                20_000,
                adaptive,
                Some("native"),
                Some("crisp"),
                Some("clarity"),
                Some(DegradationPolicy::Clarity.as_str()),
            );
        }
        let preset = QualityPresetId::from_str_opt(&trimmed).unwrap_or(QualityPresetId::Hd60);
        let (w, h, fps, _, max_br) = preset.target_spec();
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
        let qual_lvl = if max_br <= 450 {
            "control_first"
        } else if max_br <= 3000 {
            "low"
        } else if max_br <= 7000 {
            "standard"
        } else if max_br <= 18000 {
            "high"
        } else {
            "ultra"
        };
        let policy = preset.degradation_policy();
        self.set_video_params_with_policy(
            w,
            h,
            fps,
            max_br,
            adaptive,
            Some(res_mode),
            Some(qual_lvl),
            Some(preset.as_str()),
            Some(policy.as_str()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_video_params(
        &self,
        max_width: u32,
        max_height: u32,
        target_fps: u32,
        max_bitrate_kbps: u32,
        adaptive: bool,
        resolution_mode: Option<&str>,
        quality_level: Option<&str>,
        preset_id: Option<&str>,
    ) -> Result<()> {
        self.set_video_params_with_policy(
            max_width,
            max_height,
            target_fps,
            max_bitrate_kbps,
            adaptive,
            resolution_mode,
            quality_level,
            preset_id,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_video_params_with_policy(
        &self,
        max_width: u32,
        max_height: u32,
        target_fps: u32,
        max_bitrate_kbps: u32,
        adaptive: bool,
        resolution_mode: Option<&str>,
        quality_level: Option<&str>,
        preset_id: Option<&str>,
        degradation_policy: Option<&str>,
    ) -> Result<()> {
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Protocol("当前没有活跃的控制端会话".into()))?;
        let fps = target_fps.clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS);
        let br = max_bitrate_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
        let res_mode = resolution_mode
            .map(|s| rd_core::ResolutionPreset::from_str_opt(s).as_str().to_string())
            .unwrap_or_else(|| {
                if max_width == 0 || max_height == 0 {
                    "native".to_string()
                } else {
                    format!("{max_height}p")
                }
            });
        let qual_lvl = quality_level
            .map(|s| rd_core::VideoQualityLevel::from_str_opt(s).as_str().to_string())
            .unwrap_or_else(|| "high".to_string());
        let policy = degradation_policy
            .map(DegradationPolicy::from_str_opt)
            .unwrap_or_else(|| {
                if qual_lvl == "control_first" || br <= 300 {
                    DegradationPolicy::ControlFirst
                } else if br <= 600 {
                    DegradationPolicy::LowBandwidth
                } else {
                    self.core.config.read().video.degradation_policy
                }
            });
        let wire_preset = preset_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{res_mode}:{qual_lvl}:{fps}fps"));

        {
            let mut pref = ctrl.media_pref.lock();
            pref.preset_id = wire_preset.clone();
            pref.max_width = max_width;
            pref.max_height = max_height;
            pref.target_fps = fps;
            pref.max_bitrate_kbps = br;
            pref.adaptive = adaptive;
            pref.degradation_policy = policy.as_str().to_string();
        }

        let ep = ctrl.session_epoch.load(Ordering::Relaxed);
        let cf = ControlFrame::from_proto(
            MessageType::SetQuality,
            0,
            ep,
            &pb::SetQuality {
                preset_id: wire_preset.clone(),
                max_width,
                max_height,
                target_fps: fps,
                max_bitrate_kbps: br,
                adaptive,
                degradation_policy: policy.as_str().to_string(),
                min_bitrate_kbps: 0,
                min_fps: 0,
            },
        )?;
        ctrl.send_control(cf);
        let mut snap = self.core.snapshot.write();
        snap.quality_preset = wire_preset;
        snap.resolution_mode = res_mode;
        snap.quality_level = qual_lvl;
        snap.target_width = max_width;
        snap.target_height = max_height;
        snap.target_fps = fps;
        snap.target_bitrate_kbps = br;
        snap.adaptive_bitrate = adaptive;
        snap.degradation_policy = policy.as_str().to_string();
        Ok(())
    }

    /// Toggles remote audio streaming for the active session (Controller sends `AudioControl`
    /// so the Host stops sending Opus datagrams immediately to save ~80 kbps on narrow links).
    pub fn set_session_audio_enabled(&self, enabled: bool) -> Result<()> {
        if let Some(ctrl) = self.core.controller_handle.lock().clone() {
            ctrl.media_pref.lock().audio_user_enabled = enabled;
            let (permitted, paused_by_qos) = {
                let s = self.core.snapshot.read();
                (s.permissions.receive_audio, s.audio_paused)
            };
            let host_audio_muted = ctrl.host_audio_muted.load(Ordering::Relaxed);
            let has_player = {
                let g = ctrl.audio_player.lock();
                if let Some(ap) = g.as_ref() {
                    ap.set_muted(!permitted || !enabled || paused_by_qos || host_audio_muted);
                    true
                } else {
                    false
                }
            };
            let ep = ctrl.session_epoch.load(Ordering::Relaxed);
            let cf = ControlFrame::from_proto(
                MessageType::AudioControl,
                0,
                ep,
                &pb::AudioControl {
                    enabled,
                    muted: !enabled,
                    reason: if enabled {
                        "controller_enabled".into()
                    } else {
                        "controller_muted".into()
                    },
                    target_bitrate_kbps: 0,
                    channels: 0,
                    dtx: true,
                    congestion_paused: false,
                },
            )?;
            ctrl.send_control(cf);
            let unavailable = ctrl.audio_unavailable_reason.lock().clone();
            let mut snap = self.core.snapshot.write();
            crate::controller::apply_controller_audio_snapshot(
                &mut snap,
                permitted,
                enabled,
                paused_by_qos,
                host_audio_muted,
                has_player,
                unavailable.as_deref(),
            );
            return Ok(());
        }
        if let Some(host) = self.core.host_handle.lock().clone() {
            host.set_local_audio_enabled(&self.core, enabled);
            return Ok(());
        }
        Err(RdError::Protocol("当前没有活跃会话".into()))
    }

    pub fn set_viewport_options(
        &self,
        fit_mode: &str,
        cas_sharpening: f32,
        view_only: bool,
    ) -> Result<()> {
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Protocol("当前没有活跃的控制端会话".into()))?;
        let fit = match fit_mode.trim().to_ascii_lowercase().as_str() {
            "fill" => NativeDisplayFit::Fill,
            "actual" | "1:1" => NativeDisplayFit::Actual1To1,
            _ => NativeDisplayFit::Fit,
        };
        ctrl.local_view_only.store(view_only, Ordering::Relaxed);
        let (host_requires_view_only, was_view_only) = {
            let s = self.core.snapshot.read();
            (s.permissions.is_view_only(), s.view_only)
        };
        let effective_view_only = view_only || host_requires_view_only;
        // Safety: when switching into view_only, release any currently held remote keys/buttons FIRST
        // so disabling local viewport input capture can never leave stuck inputs on the host.
        if effective_view_only && !was_view_only {
            let _ = ctrl
                .input_bus
                .lock()
                .push_release_all("view_only_enabled".into());
        }
        if let Some(vp) = ctrl.viewport.lock().as_ref() {
            vp.set_fit_mode(fit);
            vp.set_cas_sharpening(cas_sharpening);
            vp.set_view_only(effective_view_only);
        }
        let mut snap = self.core.snapshot.write();
        snap.fit_mode = fit_mode.to_string();
        snap.cas_sharpening = cas_sharpening.clamp(0.0, 1.0);
        snap.view_only = effective_view_only;
        Ok(())
    }

    pub fn focus_native_viewport(&self) -> Result<()> {
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Protocol("当前没有活跃的原生视窗".into()))?;
        let res = if let Some(vp) = ctrl.viewport.lock().as_ref() {
            vp.focus_window();
            Ok(())
        } else {
            Err(RdError::Render("当前会话处于无头模式或原生视窗已关闭".into()))
        };
        res
    }

    pub fn toggle_native_fullscreen(&self) -> Result<()> {
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Protocol("当前没有活跃的原生视窗".into()))?;
        if let Some(vp) = ctrl.viewport.lock().as_ref() {
            vp.toggle_fullscreen();
        }
        Ok(())
    }

    pub fn send_system_shortcut(&self, shortcut: u32) -> Result<()> {
        if rd_input::SystemShortcut::from_u32(shortcut).is_none() {
            return Err(RdError::Input(format!("不支持的系统快捷键编号: {shortcut}")));
        }
        let snap = self.core.snapshot.read();
        if snap.view_only || !snap.permissions.control_keyboard {
            return Err(RdError::PermissionDenied(
                "当前处于只读模式或未授予键盘控制权限，无法发送系统组合键".into(),
            ));
        }
        drop(snap);
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Input("当前没有活跃的控制端会话".into()))?;
        let bus = ctrl.input_bus.lock().clone();
        if bus.push(ViewportInputEvent::SystemShortcut(shortcut)) {
            Ok(())
        } else {
            Err(RdError::Input("输入通道繁忙".into()))
        }
    }

    pub fn inject_test_input(&self, ev: ViewportInputEvent) -> Result<()> {
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Input("当前没有活跃的控制端会话".into()))?;
        let bus = ctrl.input_bus.lock().clone();
        if bus.push(ev) {
            Ok(())
        } else {
            Err(RdError::Input("输入通道繁忙".into()))
        }
    }

    pub async fn send_file(&self, file_path: &Path) -> Result<u64> {
        let tid = self.core.next_transfer_id.fetch_add(1, Ordering::Relaxed);
        let ctrl_opt = self.core.controller_handle.lock().clone();
        if let Some(ctrl) = ctrl_opt {
            let path_owned = file_path.to_path_buf();
            let (offer, _) = tokio::task::spawn_blocking(move || {
                prepare_outgoing_offer(&path_owned, tid, true)
            })
            .await
            .map_err(|e| RdError::FileTransfer(format!("计算文件摘要任务异常: {e}")))??;
            ctrl.pending_outgoing_files
                .lock()
                .insert(tid, file_path.to_path_buf());
            self.core.record_transfer_item(TransferUiItem {
                transfer_id: tid,
                file_name: offer.file_name.clone(),
                direction: "upload".into(),
                transferred_bytes: 0,
                total_bytes: offer.total_bytes,
                rate_bytes_per_sec: 0,
                status: "offering".into(),
                blake3_verified: false,
                error: None,
            });
            let ep = ctrl.session_epoch.load(Ordering::Relaxed);
            let cf = ControlFrame::from_proto(MessageType::FileOffer, tid, ep, &offer)?;
            ctrl.send_control(cf);
            return Ok(tid);
        }
        let host_opt = self.core.host_handle.lock().clone();
        if let Some(host) = host_opt {
            let path_owned = file_path.to_path_buf();
            let (offer, _) = tokio::task::spawn_blocking(move || {
                prepare_outgoing_offer(&path_owned, tid, false)
            })
            .await
            .map_err(|e| RdError::FileTransfer(format!("计算文件摘要任务异常: {e}")))??;
            host.pending_outgoing_files
                .lock()
                .insert(tid, file_path.to_path_buf());
            self.core.record_transfer_item(TransferUiItem {
                transfer_id: tid,
                file_name: offer.file_name.clone(),
                direction: "upload".into(),
                transferred_bytes: 0,
                total_bytes: offer.total_bytes,
                rate_bytes_per_sec: 0,
                status: "offering".into(),
                blake3_verified: false,
                error: None,
            });
            let cf = ControlFrame::from_proto(
                MessageType::FileOffer,
                tid,
                host.session_epoch,
                &offer,
            )?;
            let _ = host.ctrl_tx.send(cf).await;
            return Ok(tid);
        }
        Err(RdError::FileTransfer("当前没有活跃会话，无法发送文件".into()))
    }

    pub async fn respond_incoming_file_offer(&self, transfer_id: u64, accept: bool) -> Result<()> {
        let host = self
            .core
            .host_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::FileTransfer("仅被控端待确认文件请求需要审批".into()))?;
        let pending = host
            .pending_incoming_files
            .lock()
            .remove(&transfer_id)
            .ok_or_else(|| RdError::FileTransfer("找不到对应的文件传输请求".into()))?;
        if !accept {
            let cf = ControlFrame::from_proto(
                MessageType::FileAccept,
                transfer_id,
                host.session_epoch,
                &pb::FileAccept {
                    transfer_id,
                    accepted: false,
                    resume_offset: 0,
                    reason: "对端用户拒绝接收该文件".into(),
                },
            )?;
            let _ = host.ctrl_tx.send(cf).await;
            return Ok(());
        }
        let plan = prepare_incoming_receive(
            &self.core.receive_dir(),
            Some(&self.core.storage),
            &pending.peer_id,
            &pending.offer,
            4 * 1024 * 1024 * 1024,
        )?;
        let resume_offset = plan.resume_offset;
        host.active_incoming_plans.lock().insert(transfer_id, plan);
        let cf = ControlFrame::from_proto(
            MessageType::FileAccept,
            transfer_id,
            host.session_epoch,
            &pb::FileAccept {
                transfer_id,
                accepted: true,
                resume_offset,
                reason: String::new(),
            },
        )?;
        let _ = host.ctrl_tx.send(cf).await;
        Ok(())
    }

    pub async fn send_clipboard_text_for_test(&self, text: &str) -> Result<()> {
        let ctrl = self
            .core
            .controller_handle
            .lock()
            .clone()
            .ok_or_else(|| RdError::Clipboard("没有活跃控制端会话".into()))?;
        let conn = ctrl
            .conn
            .lock()
            .clone()
            .ok_or_else(|| RdError::Network("控制端未连接".into()))?;
        let ep = ctrl.session_epoch.load(Ordering::Relaxed);
        let tid = self.core.next_transfer_id.fetch_add(1, Ordering::Relaxed);
        let bytes = text.as_bytes();
        let hash = *blake3::hash(bytes).as_bytes();
        let upd = pb::ClipboardUpdate {
            transfer_id: tid,
            mime: "text/plain; charset=utf-8".into(),
            byte_length: bytes.len() as u64,
            blake3_hash: hash.to_vec(),
        };
        let cf = ControlFrame::from_proto(MessageType::ClipboardUpdate, tid, ep, &upd)?;
        ctrl.send_control(cf);
        let mut uni = conn
            .raw()
            .open_uni()
            .await
            .map_err(|e| RdError::Network(format!("open uni failed: {e}")))?;
        write_clipboard_stream(&mut uni, ep, tid, bytes, MAX_CLIPBOARD_BYTES).await?;
        let _ = uni.finish();
        Ok(())
    }

    pub fn simulate_drop_for_test(&self) {
        if let Some(host) = self.core.host_handle.lock().take() {
            host.stop.store(true, Ordering::Relaxed);
            host.input_dispatcher.release_all_sync();
            if let Some(cap) = host.capture_handle.lock().take() {
                cap.stop();
            }
            host.conn.close(77, b"simulated drop");
        }
    }

    /// Simulates an abrupt underlying QUIC transport drop on the Controller side
    /// WITHOUT setting `manual_disconnect` or revoking `ResumeToken`, allowing E2E verification
    /// of automatic `SessionFsmState::Reconnecting` recovery.
    pub fn simulate_controller_quic_drop_for_test(&self) {
        if let Some(ctrl) = self.core.controller_handle.lock().as_ref() {
            if let Some(conn) = ctrl.conn.lock().as_ref() {
                conn.close(78, b"simulated controller transport drop");
            }
        }
    }

    /// Clears all in-memory `ResumeToken` records on this Host node (simulating a host process
    /// restart or token window expiry) to verify seamless fallback re-authentication.
    pub fn clear_resume_tokens_for_test(&self) {
        self.core.resume_mgr.revoke_all();
    }

    pub fn set_resume_ttl_ms_for_test(&self, ttl_ms: u64) {
        self.core.resume_mgr.set_ttl_ms(ttl_ms);
    }

    pub fn has_active_host_session(&self) -> bool {
        self.core.host_handle.lock().is_some()
    }

    pub fn received_video_frames_count(&self) -> u64 {
        self.core
            .controller_handle
            .lock()
            .as_ref()
            .map(|c| c.received_frame_count.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn active_controller_for_test(
        &self,
    ) -> Option<Arc<crate::controller::ActiveControllerHandle>> {
        self.core.controller_handle.lock().clone()
    }

    // ---- Queries & Config ----
    pub fn identity(&self) -> Option<DeviceIdentity> {
        self.core.local_identity.read().clone()
    }

    pub fn local_address(&self) -> Result<String> {
        let addr = self.core.network.get_address()?;
        Ok(serde_json::to_string(&addr).unwrap_or_default())
    }

    pub fn displays(&self) -> Vec<DisplayInfo> {
        enumerate_displays().unwrap_or_default()
    }

    pub fn capabilities(&self) -> CapabilityManifest {
        self.core
            .local_identity
            .read()
            .as_ref()
            .map(|i| i.capabilities.clone())
            .unwrap_or_else(|| CapabilityManifest {
                video_encode: probe_encode_capabilities(),
                video_decode: probe_decode_capabilities(),
                hdr: false,
            })
    }

    pub fn lan_peers(&self) -> Vec<LanPeer> {
        self.core.network.list_lan_peers()
    }

    pub fn trusted_devices(&self) -> Result<Vec<TrustedDeviceRow>> {
        self.core.storage.list_trusted_devices()
    }

    pub fn upsert_trusted_device(
        &self,
        endpoint_id: &str,
        alias: &str,
        trust_level: TrustStatus,
        favorite: bool,
        platform: &str,
        permissions: SessionPermissions,
    ) -> Result<()> {
        let mut clamped = permissions;
        // Only explicitly Trusted devices may store the unattended exemption flag;
        // runtime authorization still requires host `unattended_access == true` + host password.
        if trust_level != TrustStatus::Trusted {
            clamped.unattended = false;
        }
        let res = self.core.storage.upsert_trusted_device(&TrustedDeviceRow {
            endpoint_id: endpoint_id.to_string(),
            alias: alias.to_string(),
            trust_level,
            favorite,
            platform: platform.to_string(),
            last_seen: unix_ms() as i64,
            permissions: clamped,
        });
        if res.is_ok() && trust_level == TrustStatus::Trusted {
            // Host explicitly trusted this peer: clear any prior auth rate-limit cooldown so it can connect immediately.
            self.core.rate_limiter.record_success(endpoint_id);
        }
        res
    }

    pub fn remove_trusted_device(&self, endpoint_id: &str) -> Result<()> {
        self.core.storage.remove_trusted_device(endpoint_id)
    }

    pub fn session_snapshot(&self) -> SessionSnapshot {
        let mut s = self.core.snapshot.read().clone();
        if let Some(ctrl) = self.core.controller_handle.lock().as_ref() {
            s.native_viewport_open = ctrl
                .viewport
                .lock()
                .as_ref()
                .is_some_and(|v| v.is_open());
        }
        s
    }

    pub fn telemetry_snapshot(&self) -> TelemetrySnapshot {
        self.core.telemetry.tick_history();
        self.core.telemetry.snapshot()
    }

    pub fn session_history(&self, limit: usize) -> Result<Vec<SessionHistoryRow>> {
        self.core.storage.list_session_history(limit)
    }

    pub fn security_audit(&self, limit: usize) -> Result<Vec<SecurityAuditRow>> {
        self.core.storage.list_security_audit(limit)
    }

    pub fn list_transfers(&self) -> Vec<TransferUiItem> {
        let mut items: Vec<_> = self.core.transfers.lock().values().cloned().collect();
        items.sort_by_key(|i| std::cmp::Reverse(i.transfer_id));
        items
    }

    pub fn file_transfer_history(&self, limit: usize) -> Result<Vec<rd_storage::FileTransferRecord>> {
        self.core.storage.list_file_transfers(limit)
    }

    pub fn quality_profiles(&self) -> Result<Vec<QualityProfileRow>> {
        self.core.storage.list_quality_profiles()
    }

    pub fn relay_configs(&self) -> Result<Vec<RelayConfigRow>> {
        self.core.storage.list_relay_configs()
    }

    pub fn diagnostics_summary(&self) -> DiagnosticsSummary {
        let net = self.core.network.diagnostics().ok();
        let host_stats = self
            .core
            .host_handle
            .lock()
            .as_ref()
            .and_then(|h| h.capture_handle.lock().as_ref().map(|c| c.stats()));
        let viewport_stats = self
            .core
            .controller_handle
            .lock()
            .as_ref()
            .and_then(|c| c.viewport.lock().as_ref().map(|v| v.stats()));
        let cfg_snap = self.core.config.read().clone();
        let mut effective_policy = cfg_snap.effective_policy();
        if effective_policy.unattended_allowed && !self.has_host_password() {
            effective_policy.unattended_allowed = false;
            effective_policy
                .notices
                .push("未配置本机连接密码，无人值守访问已自动禁用".into());
        }
        DiagnosticsSummary {
            identity: self.identity(),
            effective_policy,
            network: net,
            dedicated_channel: Some(self.core.dedicated_channel.status(&cfg_snap)),
            telemetry: self.telemetry_snapshot(),
            host_stats,
            viewport_stats,
        }
    }

    // ---- Built-in Dedicated Channel (Embedded iroh-relay + Managed cloudflared) ----
    pub fn dedicated_channel_status(&self) -> DedicatedChannelStatus {
        let cfg = self.core.config.read().clone();
        self.core.dedicated_channel.status(&cfg)
    }

    pub async fn detect_cloudflared_binary(&self) -> DedicatedChannelStatus {
        let cfg = self.core.config.read().clone();
        self.core.dedicated_channel.detect_binary(&cfg).await
    }

    pub async fn download_cloudflared_binary<F>(&self, on_status: F) -> Result<DedicatedChannelStatus>
    where
        F: Fn(DedicatedChannelStatus) + Send + Sync + 'static,
    {
        let cfg = self.core.config.read().clone();
        let auth = self.build_embedded_relay_authorizer();
        let status = self
            .core
            .dedicated_channel
            .download_binary(&cfg, auth, on_status)
            .await?;
        let _ = self.core.storage.append_security_audit(
            "cloudflared_downloaded",
            "local",
            &format!(
                "version={}",
                status
                    .cloudflared_binary
                    .version
                    .as_deref()
                    .unwrap_or("unknown")
            ),
        );
        Ok(status)
    }

    pub async fn set_cloudflare_tunnel_token(&self, token: &str) -> Result<DedicatedChannelStatus> {
        save_cloudflare_tunnel_token(&self.core.data_dir, token)?;
        let _ = self.core.storage.append_security_audit(
            "cloudflare_tunnel_token_updated",
            "local",
            "saved DPAPI-protected Cloudflare Tunnel token",
        );
        let cfg = self.core.config.read().clone();
        let auth = self.build_embedded_relay_authorizer();
        Ok(self
            .core
            .dedicated_channel
            .reconcile(&cfg, auth, true)
            .await)
    }

    pub async fn clear_cloudflare_tunnel_token(&self) -> Result<DedicatedChannelStatus> {
        clear_cloudflare_tunnel_token(&self.core.data_dir)?;
        let _ = self.core.storage.append_security_audit(
            "cloudflare_tunnel_token_cleared",
            "local",
            "cleared stored Cloudflare Tunnel token",
        );
        let cfg = self.core.config.read().clone();
        let auth = self.build_embedded_relay_authorizer();
        Ok(self
            .core
            .dedicated_channel
            .reconcile(&cfg, auth, true)
            .await)
    }

    pub async fn probe_dedicated_channel(
        &self,
        public_url_override: Option<&str>,
    ) -> DedicatedChannelProbeResult {
        let cfg = self.core.config.read().clone();
        self.core
            .dedicated_channel
            .probe(&cfg, public_url_override)
            .await
    }

    pub fn export_sanitized_diagnostics(&self) -> Result<String> {
        let cfg = self.core.config.read().clone();
        let id = self
            .identity()
            .map(|i| i.endpoint_id)
            .unwrap_or_else(|| "unstarted".into());
        let net_json = self
            .core
            .network
            .diagnostics()
            .ok()
            .and_then(|d| serde_json::to_value(d).ok())
            .unwrap_or(serde_json::Value::Null);
        export_sanitized_diagnostics(&self.core.telemetry, &cfg, &id, net_json)
    }

    pub fn get_config(&self) -> AppConfig {
        self.core.config.read().clone()
    }

    pub async fn update_config(&self, cfg: AppConfig) -> Result<AppConfig> {
        if cfg.security.unattended_access && !self.has_host_password() {
            return Err(RdError::Auth(
                "开启无人值守访问前，必须先设置本机 Argon2id 连接密码".into(),
            ));
        }
        cfg.validate()?;
        let prev_sec = self.core.config.read().security.clone();
        let toml_str = cfg.to_toml_string()?;
        std::fs::write(&self.core.config_path, toml_str)
            .map_err(|e| RdError::Config(format!("保存配置失败: {e}")))?;
        let net_changed = cfg.network != self.core.config.read().network;
        self.core
            .file_limiter
            .set_adaptive_enabled(cfg.file_transfer.adaptive_limit);
        self.core
            .resume_mgr
            .set_ttl_ms(cfg.network.reconnect_window_ms.clamp(5_000, 300_000));
        *self.core.config.write() = cfg.clone();
        if prev_sec.unattended_access != cfg.security.unattended_access
            || prev_sec.unattended_require_trusted_device
                != cfg.security.unattended_require_trusted_device
        {
            let ev_type = if cfg.security.unattended_access {
                "unattended_access_enabled"
            } else {
                "unattended_access_disabled"
            };
            let _ = self.core.storage.append_security_audit(
                ev_type,
                "local",
                &format!(
                    "unattended_access={}, require_trusted_device={}",
                    cfg.security.unattended_access,
                    cfg.security.unattended_require_trusted_device
                ),
            );
        }
        info!("updated app config on disk");
        if net_changed && self.core.node_started.load(Ordering::Relaxed) {
            self.start().await?;
        }
        Ok(cfg)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<SessionEvent> {
        self.core.events_tx.subscribe()
    }
}

fn is_endpoint_in_allowlist_or_trusted(
    core: &SharedNodeCore,
    allowlist: &[String],
    peer_endpoint_id: &str,
) -> bool {
    if allowlist
        .iter()
        .any(|id| id.trim().eq_ignore_ascii_case(peer_endpoint_id))
    {
        return true;
    }
    core.storage
        .list_trusted_devices()
        .map(|rows| {
            rows.iter().any(|r| {
                r.trust_level == TrustStatus::Trusted
                    && r.endpoint_id.eq_ignore_ascii_case(peer_endpoint_id)
            })
        })
        .unwrap_or(false)
}

