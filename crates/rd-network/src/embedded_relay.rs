//! In-process loopback `iroh-relay 1.5.0` server for zero-server dedicated channels
//! (designed to sit behind an outbound Cloudflare Tunnel terminating HTTPS at the edge).

use iroh::EndpointId;
use iroh_relay::server::{
    Access, AccessControl, ClientRequest, ConnectionId, RelayConfig as ServerRelayConfig,
    Server as RelayServer, ServerConfig as RelayServerConfig,
};
use rd_core::{RdError, Result};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

/// Dynamic authorization callback invoked by the embedded relay on every incoming client handshake.
/// Receives the cryptographically proven `EndpointId` (Ed25519 public key) from the relay handshake.
pub type RelayAccessAuthorizer = Arc<dyn Fn(EndpointId) -> bool + Send + Sync>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbeddedRelayStats {
    pub running: bool,
    pub listen_addr: Option<String>,
    pub allowed_connects: u64,
    pub denied_connects: u64,
    pub active_clients: u64,
}

#[derive(Clone)]
struct DynamicRelayAccess {
    authorizer: RelayAccessAuthorizer,
    allowed_connects: Arc<AtomicU64>,
    denied_connects: Arc<AtomicU64>,
    active_clients: Arc<AtomicU64>,
}

impl std::fmt::Debug for DynamicRelayAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicRelayAccess")
            .field(
                "allowed_connects",
                &self.allowed_connects.load(Ordering::Relaxed),
            )
            .field(
                "denied_connects",
                &self.denied_connects.load(Ordering::Relaxed),
            )
            .field(
                "active_clients",
                &self.active_clients.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl AccessControl for DynamicRelayAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let ep = request.endpoint_id();
        if (self.authorizer)(ep) {
            self.allowed_connects.fetch_add(1, Ordering::Relaxed);
            self.active_clients.fetch_add(1, Ordering::Relaxed);
            Access::Allow
        } else {
            self.denied_connects.fetch_add(1, Ordering::Relaxed);
            warn!(
                endpoint_id = %ep.fmt_short(),
                "embedded iroh-relay denied unauthorized endpoint"
            );
            Access::Deny {
                reason: Some("endpoint is not authorized on this private relay".into()),
            }
        }
    }

    fn on_disconnect(&self, _endpoint_id: EndpointId, _connection_id: ConnectionId) {
        let mut cur = self.active_clients.load(Ordering::Relaxed);
        while cur > 0 {
            match self.active_clients.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
}

/// Running in-process HTTP-only `iroh-relay` server bound strictly to `127.0.0.1:<port>`.
pub struct EmbeddedRelayServer {
    server: RelayServer,
    listen_addr: SocketAddr,
    allowed_connects: Arc<AtomicU64>,
    denied_connects: Arc<AtomicU64>,
    active_clients: Arc<AtomicU64>,
}

impl EmbeddedRelayServer {
    /// Spawns the embedded `iroh-relay` HTTP server strictly on loopback `127.0.0.1:<port>`.
    /// Pass `port = 0` in tests to allocate an ephemeral loopback port.
    pub async fn start(port: u16, authorizer: RelayAccessAuthorizer) -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let allowed_connects = Arc::new(AtomicU64::new(0));
        let denied_connects = Arc::new(AtomicU64::new(0));
        let active_clients = Arc::new(AtomicU64::new(0));

        let access = DynamicRelayAccess {
            authorizer,
            allowed_connects: Arc::clone(&allowed_connects),
            denied_connects: Arc::clone(&denied_connects),
            active_clients: Arc::clone(&active_clients),
        };

        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let mut relay_cfg = ServerRelayConfig::new(bind_addr);
        relay_cfg.tls = None;
        relay_cfg.access = Arc::new(access);

        let mut server_cfg = RelayServerConfig::default();
        server_cfg.relay = Some(relay_cfg);
        server_cfg.quic = None;
        server_cfg.metrics_addr = None;

        let server = RelayServer::spawn(server_cfg).await.map_err(|e| {
            RdError::Network(format!(
                "启动内置 iroh-relay 失败（127.0.0.1:{port} 可能已被占用）: {e}"
            ))
        })?;

        let listen_addr = server.http_addr().unwrap_or(bind_addr);
        info!(%listen_addr, "embedded loopback iroh-relay server started");

        Ok(Self {
            server,
            listen_addr,
            allowed_connects,
            denied_connects,
            active_clients,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn stats(&self) -> EmbeddedRelayStats {
        EmbeddedRelayStats {
            running: true,
            listen_addr: Some(self.listen_addr.to_string()),
            allowed_connects: self.allowed_connects.load(Ordering::Relaxed),
            denied_connects: self.denied_connects.load(Ordering::Relaxed),
            active_clients: self.active_clients.load(Ordering::Relaxed),
        }
    }

    pub async fn shutdown(self) {
        let addr = self.listen_addr;
        let _ = self.server.shutdown().await;
        info!(%addr, "embedded loopback iroh-relay server stopped");
    }
}
