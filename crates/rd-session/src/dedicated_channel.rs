//! Coordinates the in-process loopback `iroh-relay` server and the on-demand supervised
//! `cloudflared` tunnel lifecycle inside `RemoteDesktopNode`.

use parking_lot::Mutex;
use rd_core::{
    AppConfig, CloudflareTunnelProtocol, EmbeddedRelayAccessMode, NetworkMode, RdError, Result,
};
use rd_network::{
    detect_cloudflared_binary, download_cloudflared_binary, probe_dedicated_channel,
    CloudflaredBinaryInfo, CloudflaredDownloadPhase, CloudflaredDownloadState,
    CloudflaredSupervisor, DedicatedChannelProbeResult, EmbeddedRelayServer, EmbeddedRelayStats,
    RelayAccessAuthorizer, TunnelRuntimePhase, TunnelRuntimeStatus,
};
use rd_security::{has_cloudflare_tunnel_token, load_cloudflare_tunnel_token};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedicatedChannelStatus {
    pub enabled: bool,
    pub suppressed_by_network_mode: bool,
    pub local_port: u16,
    pub public_url: String,
    pub cloudflared_enabled: bool,
    pub tunnel_protocol: CloudflareTunnelProtocol,
    pub access_mode: EmbeddedRelayAccessMode,
    pub auto_register_local_relay: bool,
    pub token_configured: bool,
    pub embedded_relay: EmbeddedRelayStats,
    pub cloudflared_binary: CloudflaredBinaryInfo,
    pub tunnel: TunnelRuntimeStatus,
    pub download: CloudflaredDownloadState,
    pub last_error: Option<String>,
}

struct ActiveTunnelMeta {
    binary_path: String,
    protocol: CloudflareTunnelProtocol,
    supervisor: CloudflaredSupervisor,
}

struct DownloadInFlightGuard<'a>(&'a AtomicBool);

impl Drop for DownloadInFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct DedicatedChannelManager {
    data_dir: PathBuf,
    relay_server: Mutex<Option<EmbeddedRelayServer>>,
    active_tunnel: Mutex<Option<ActiveTunnelMeta>>,
    cached_binary: Mutex<CloudflaredBinaryInfo>,
    download_state: Arc<Mutex<CloudflaredDownloadState>>,
    download_in_flight: AtomicBool,
    last_error: Mutex<Option<String>>,
    reconcile_lock: tokio::sync::Mutex<()>,
}

impl DedicatedChannelManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            relay_server: Mutex::new(None),
            active_tunnel: Mutex::new(None),
            cached_binary: Mutex::new(CloudflaredBinaryInfo::default()),
            download_state: Arc::new(Mutex::new(CloudflaredDownloadState::default())),
            download_in_flight: AtomicBool::new(false),
            last_error: Mutex::new(None),
            reconcile_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Reconciles both the embedded loopback `iroh-relay` and the managed `cloudflared` tunnel
    /// against `cfg`, starting, restarting, or stopping each component as required.
    pub async fn reconcile(
        &self,
        cfg: &AppConfig,
        authorizer: RelayAccessAuthorizer,
        force_restart_tunnel: bool,
    ) -> DedicatedChannelStatus {
        let _guard = self.reconcile_lock.lock().await;
        self.reconcile_locked(cfg, authorizer, force_restart_tunnel)
            .await
    }

    async fn reconcile_locked(
        &self,
        cfg: &AppConfig,
        authorizer: RelayAccessAuthorizer,
        force_restart_tunnel: bool,
    ) -> DedicatedChannelStatus {
        let emb = &cfg.network.embedded_relay;
        let mode_allows_relay = matches!(cfg.network.mode, NetworkMode::Auto | NetworkMode::Private);

        // Always refresh cached binary status so UI displays accurate availability even when disabled
        let bin_info = detect_cloudflared_binary(&self.data_dir, &emb.cloudflared_path).await;
        *self.cached_binary.lock() = bin_info.clone();

        if !emb.enabled || !mode_allows_relay {
            self.stop_components_async().await;
            *self.last_error.lock() = None;
            return self.status(cfg);
        }

        // 1. Ensure embedded loopback `iroh-relay` is listening on `127.0.0.1:<local_port>`
        let need_start_relay = {
            let guard = self.relay_server.lock();
            match guard.as_ref() {
                Some(srv) => srv.local_addr().port() != emb.local_port,
                None => true,
            }
        };

        if need_start_relay {
            self.stop_relay_async().await;
            match EmbeddedRelayServer::start(emb.local_port, authorizer).await {
                Ok(srv) => {
                    *self.relay_server.lock() = Some(srv);
                    *self.last_error.lock() = None;
                }
                Err(e) => {
                    warn!(error = %e, port = emb.local_port, "failed to start embedded iroh-relay");
                    *self.last_error.lock() = Some(e.to_string());
                    // Stop tunnel if local relay failed to bind
                    self.stop_tunnel_async().await;
                    return self.status(cfg);
                }
            }
        }

        // 2. Reconcile managed `cloudflared` tunnel subprocess
        if !emb.cloudflared_enabled {
            self.stop_tunnel_async().await;
            return self.status(cfg);
        }

        let token_opt = match load_cloudflare_tunnel_token(&self.data_dir) {
            Ok(opt) => opt,
            Err(e) => {
                warn!(error = %e, "failed to decrypt stored Cloudflare Tunnel token");
                *self.last_error.lock() = Some(e.to_string());
                self.stop_tunnel_async().await;
                return self.status(cfg);
            }
        };

        let Some(token) = token_opt else {
            self.stop_tunnel_async().await;
            return self.status(cfg);
        };

        let Some(bin_path) = bin_info.path.clone() else {
            self.stop_tunnel_async().await;
            return self.status(cfg);
        };

        let need_restart_tunnel = force_restart_tunnel || {
            let guard = self.active_tunnel.lock();
            match guard.as_ref() {
                Some(active) => {
                    active.binary_path != bin_path
                        || active.protocol != emb.tunnel_protocol
                        || matches!(
                            active.supervisor.status().phase,
                            TunnelRuntimePhase::Stopped | TunnelRuntimePhase::Error
                        )
                }
                None => true,
            }
        };

        if need_restart_tunnel {
            self.stop_tunnel_async().await;
            info!(
                binary = %bin_path,
                protocol = ?emb.tunnel_protocol,
                "starting supervised cloudflared tunnel for embedded iroh-relay"
            );
            let sup = CloudflaredSupervisor::spawn(
                PathBuf::from(&bin_path),
                token,
                emb.tunnel_protocol,
            );
            *self.active_tunnel.lock() = Some(ActiveTunnelMeta {
                binary_path: bin_path,
                protocol: emb.tunnel_protocol,
                supervisor: sup,
            });
        }

        self.status(cfg)
    }

    pub async fn detect_binary(&self, cfg: &AppConfig) -> DedicatedChannelStatus {
        let info =
            detect_cloudflared_binary(&self.data_dir, &cfg.network.embedded_relay.cloudflared_path)
                .await;
        *self.cached_binary.lock() = info;
        self.status(cfg)
    }

    pub async fn download_binary<F>(
        &self,
        cfg: &AppConfig,
        authorizer: RelayAccessAuthorizer,
        on_status: F,
    ) -> Result<DedicatedChannelStatus>
    where
        F: Fn(DedicatedChannelStatus) + Send + Sync + 'static,
    {
        if self
            .download_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(RdError::Network("cloudflared 正在下载中，请稍候".into()));
        }
        let _inflight_guard = DownloadInFlightGuard(&self.download_in_flight);

        let dl_state_slot = Arc::clone(&self.download_state);
        let cfg_snapshot = cfg.clone();
        let on_status_arc = Arc::new(on_status);
        let on_status_cb = Arc::clone(&on_status_arc);

        // Build a lightweight status builder using current manager snapshots for progress callbacks
        let data_dir_cb = self.data_dir.clone();
        let relay_snap = self
            .relay_server
            .lock()
            .as_ref()
            .map(EmbeddedRelayServer::stats)
            .unwrap_or_default();
        let bin_snap = self.cached_binary.lock().clone();
        let tunnel_snap = self
            .active_tunnel
            .lock()
            .as_ref()
            .map(|t| t.supervisor.status())
            .unwrap_or_default();
        let last_err_snap = self.last_error.lock().clone();

        let dl_res = download_cloudflared_binary(
            &self.data_dir,
            cfg.network.proxy_mode,
            move |progress| {
                *dl_state_slot.lock() = progress.clone();
                let st = build_status_snapshot(
                    &cfg_snapshot,
                    &data_dir_cb,
                    relay_snap.clone(),
                    bin_snap.clone(),
                    tunnel_snap.clone(),
                    progress,
                    last_err_snap.clone(),
                );
                on_status_cb(st);
            },
        )
        .await;

        match dl_res {
            Ok(bin_info) => {
                *self.cached_binary.lock() = bin_info;
                let final_status = self.reconcile(cfg, authorizer, true).await;
                on_status_arc(final_status.clone());
                Ok(final_status)
            }
            Err(e) => {
                *self.download_state.lock() = CloudflaredDownloadState {
                    phase: CloudflaredDownloadPhase::Error,
                    error: Some(e.to_string()),
                    ..Default::default()
                };
                let st = self.status(cfg);
                on_status_arc(st);
                Err(e)
            }
        }
    }

    pub async fn probe(
        &self,
        cfg: &AppConfig,
        public_url_override: Option<&str>,
    ) -> DedicatedChannelProbeResult {
        let emb = &cfg.network.embedded_relay;
        let port = self
            .relay_server
            .lock()
            .as_ref()
            .map(|s| s.local_addr().port())
            .unwrap_or(emb.local_port);
        let target_url = public_url_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| emb.public_url.trim());
        probe_dedicated_channel(port, target_url, cfg.network.proxy_mode).await
    }

    pub fn status(&self, cfg: &AppConfig) -> DedicatedChannelStatus {
        let relay_stats = self
            .relay_server
            .lock()
            .as_ref()
            .map(EmbeddedRelayServer::stats)
            .unwrap_or_default();
        let bin_info = self.cached_binary.lock().clone();
        let tunnel_status = self
            .active_tunnel
            .lock()
            .as_ref()
            .map(|t| t.supervisor.status())
            .unwrap_or_default();
        let download_state = self.download_state.lock().clone();
        let last_err = self.last_error.lock().clone();

        build_status_snapshot(
            cfg,
            &self.data_dir,
            relay_stats,
            bin_info,
            tunnel_status,
            download_state,
            last_err,
        )
    }

    /// Synchronously stops `cloudflared` (releasing its Windows Job Object) and drops the embedded relay.
    pub fn stop_sync(&self) {
        if let Some(active) = self.active_tunnel.lock().take() {
            active.supervisor.stop_sync();
        }
        let _ = self.relay_server.lock().take();
    }

    pub async fn shutdown(&self) {
        let _guard = self.reconcile_lock.lock().await;
        self.stop_components_async().await;
    }

    async fn stop_tunnel_async(&self) {
        let old = self.active_tunnel.lock().take();
        if let Some(active) = old {
            active.supervisor.shutdown().await;
        }
    }

    async fn stop_relay_async(&self) {
        let old = self.relay_server.lock().take();
        if let Some(srv) = old {
            srv.shutdown().await;
        }
    }

    async fn stop_components_async(&self) {
        self.stop_tunnel_async().await;
        self.stop_relay_async().await;
    }
}

fn build_status_snapshot(
    cfg: &AppConfig,
    data_dir: &std::path::Path,
    relay_stats: EmbeddedRelayStats,
    bin_info: CloudflaredBinaryInfo,
    mut tunnel_status: TunnelRuntimeStatus,
    download_state: CloudflaredDownloadState,
    last_error: Option<String>,
) -> DedicatedChannelStatus {
    let emb = &cfg.network.embedded_relay;
    let suppressed = emb.enabled && !matches!(cfg.network.mode, NetworkMode::Auto | NetworkMode::Private);
    let token_configured = has_cloudflare_tunnel_token(data_dir);

    if emb.enabled && !suppressed && emb.cloudflared_enabled && tunnel_status.phase == TunnelRuntimePhase::Stopped {
        if !bin_info.installed {
            tunnel_status.phase = TunnelRuntimePhase::WaitingBinary;
        } else if !token_configured {
            tunnel_status.phase = TunnelRuntimePhase::WaitingToken;
        }
    }

    DedicatedChannelStatus {
        enabled: emb.enabled,
        suppressed_by_network_mode: suppressed,
        local_port: emb.local_port,
        public_url: emb.public_url.trim().to_string(),
        cloudflared_enabled: emb.cloudflared_enabled,
        tunnel_protocol: emb.tunnel_protocol,
        access_mode: emb.access_mode,
        auto_register_local_relay: emb.auto_register_local_relay,
        token_configured,
        embedded_relay: relay_stats,
        cloudflared_binary: bin_info,
        tunnel: tunnel_status,
        download: download_state,
        last_error,
    }
}
