use iroh::address_lookup::{AddrFilter, DnsAddressLookup, PkarrPublisher, PkarrResolver};
use iroh::endpoint::{presets, Connection, PortmapperConfig, QuicTransportConfig, VarInt};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr};
use parking_lot::Mutex;
use rd_core::{
    CapabilityManifest, DeviceIdentity, NetworkConfig, NetworkMode, ProxyMode, RdError, Result,
    SecuritySettings, TrustStatus,
};
use rd_protocol::{ChannelId, ALPN};
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

use crate::connection::PeerConnection;
use crate::discovery::{LanDiscoveryHandle, LanPeer};
use crate::metrics::{
    build_endpoint_diagnostics, collect_path_snapshot, NetworkDiagnostics, PathSnapshot,
    PathWatcherHandle,
};
use crate::relay::build_relay_mode;

#[derive(Debug, Clone)]
pub enum EndpointConnectTarget {
    EndpointId(EndpointId),
    Addr(EndpointAddr),
}

impl EndpointConnectTarget {
    pub fn parse(
        endpoint_id_str: &str,
        relay_urls: &[RelayUrl],
        direct_addrs: &[SocketAddr],
    ) -> Result<Self> {
        let id = EndpointId::from_str(endpoint_id_str.trim())
            .map_err(|e| RdError::Network(format!("无效的 EndpointId: {e}")))?;
        if relay_urls.is_empty() && direct_addrs.is_empty() {
            Ok(Self::EndpointId(id))
        } else {
            let mut parts = Vec::new();
            for r in relay_urls {
                parts.push(TransportAddr::Relay(r.clone()));
            }
            for sa in direct_addrs {
                parts.push(TransportAddr::Ip(*sa));
            }
            Ok(Self::Addr(EndpointAddr::from_parts(id, parts)))
        }
    }

    pub fn into_endpoint_addr(self) -> EndpointAddr {
        match self {
            Self::EndpointId(id) => EndpointAddr::new(id),
            Self::Addr(addr) => addr,
        }
    }
}

fn is_lan_candidate(addr: &SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn lan_only_addr_filter() -> AddrFilter {
    AddrFilter::new(|addrs| {
        let filtered: Vec<TransportAddr> = addrs
            .iter()
            .filter(|a| match a {
                TransportAddr::Ip(sa) => is_lan_candidate(sa),
                _ => false,
            })
            .cloned()
            .collect();
        Cow::Owned(filtered)
    })
}

fn build_quic_transport_config(net_cfg: &NetworkConfig) -> QuicTransportConfig {
    let hb = Duration::from_millis(net_cfg.quic.heartbeat_interval_ms.clamp(1000, 10000));
    let mut builder = QuicTransportConfig::builder()
        .keep_alive_interval(hb)
        .receive_window(VarInt::from_u32(8 * 1024 * 1024))
        .stream_receive_window(VarInt::from_u32(4 * 1024 * 1024))
        .send_window(4 * 1024 * 1024)
        .max_concurrent_bidi_streams(VarInt::from_u32(32))
        .max_concurrent_uni_streams(VarInt::from_u32(128));
    if !net_cfg.quic.datagram_enabled {
        builder = builder.datagram_receive_buffer_size(None);
    }
    if let Ok(idle) = Duration::from_secs(15).try_into() {
        builder = builder.max_idle_timeout(Some(idle));
    }
    builder.build()
}

struct RunningState {
    endpoint: Endpoint,
    discovery: LanDiscoveryHandle,
    device_name: String,
    capabilities: CapabilityManifest,
    net_cfg: NetworkConfig,
    connections: HashMap<usize, PeerConnection>,
}

/// Centralized Iroh 1.5 + QUIC network facade (spec section 4.6).
pub struct NetworkEngine {
    state: Arc<Mutex<Option<RunningState>>>,
}

impl Default for NetworkEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkEngine {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn start(
        &self,
        secret_key: SecretKey,
        device_name: String,
        capabilities: CapabilityManifest,
        net_cfg: NetworkConfig,
        sec_cfg: SecuritySettings,
    ) -> Result<DeviceIdentity> {
        self.shutdown().await;

        let app_cfg = rd_core::AppConfig {
            network: net_cfg.clone(),
            security: sec_cfg,
            ..Default::default()
        };
        let policy = app_cfg.effective_policy();
        let relay_mode = build_relay_mode(&policy)?;

        // Always start from Minimal or N0 per spec section 4.1
        let mut builder = match policy.mode {
            NetworkMode::Auto => {
                let mut b = Endpoint::builder(presets::Minimal);
                if policy.official_discovery_active {
                    b = b
                        .address_lookup(PkarrPublisher::n0_dns())
                        .address_lookup(PkarrResolver::n0_dns())
                        .address_lookup(DnsAddressLookup::n0_dns());
                }
                b
            }
            NetworkMode::LanOnly => Endpoint::builder(presets::Minimal)
                .portmapper_config(PortmapperConfig::Disabled)
                .addr_filter(lan_only_addr_filter()),
            NetworkMode::Private | NetworkMode::DirectOnly => Endpoint::builder(presets::Minimal),
        };

        if !policy.portmapper_enabled {
            builder = builder.portmapper_config(PortmapperConfig::Disabled);
        }

        if net_cfg.proxy_mode == ProxyMode::SystemEnv
            && policy.mode != NetworkMode::LanOnly
        {
            builder = builder.proxy_from_env();
        }

        builder = builder
            .secret_key(secret_key)
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(relay_mode)
            .transport_config(build_quic_transport_config(&net_cfg));

        // Respect IPv4/IPv6 preferences via explicit bind addresses if one family is disabled
        if !net_cfg.ipv6_enabled && net_cfg.ipv4_enabled {
            builder = builder
                .clear_ip_transports()
                .bind_addr("0.0.0.0:0")
                .map_err(|e| RdError::Network(format!("绑定 IPv4 地址失败: {e}")))?;
        } else if !net_cfg.ipv4_enabled && net_cfg.ipv6_enabled {
            builder = builder
                .clear_ip_transports()
                .bind_addr("[::]:0")
                .map_err(|e| RdError::Network(format!("绑定 IPv6 地址失败: {e}")))?;
        }

        let endpoint = builder
            .bind()
            .await
            .map_err(|e| RdError::Network(format!("启动 Iroh Endpoint 失败: {e}")))?;

        let discovery = if policy.lan_discovery_active {
            match LanDiscoveryHandle::start_on_endpoint(
                &endpoint,
                &device_name,
                DeviceIdentity::current_platform(),
            )
            .await
            {
                Ok(h) => h,
                Err(e) => {
                    warn!(error = %e, "mDNS LAN discovery unavailable; continuing without mDNS");
                    LanDiscoveryHandle::empty()
                }
            }
        } else {
            LanDiscoveryHandle::empty()
        };

        let endpoint_id = endpoint.id().to_string();
        info!(%endpoint_id, mode = ?policy.mode, "NetworkEngine started");

        let identity = DeviceIdentity {
            endpoint_id,
            device_name: device_name.clone(),
            device_code: None,
            platform: DeviceIdentity::current_platform().to_string(),
            capabilities: capabilities.clone(),
            trust_status: TrustStatus::Trusted,
        };

        *self.state.lock() = Some(RunningState {
            endpoint,
            discovery,
            device_name,
            capabilities,
            net_cfg,
            connections: HashMap::new(),
        });

        Ok(identity)
    }

    pub fn is_running(&self) -> bool {
        self.state.lock().is_some()
    }

    fn endpoint(&self) -> Result<Endpoint> {
        self.state
            .lock()
            .as_ref()
            .map(|s| s.endpoint.clone())
            .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))
    }

    pub fn get_identity(&self) -> Result<DeviceIdentity> {
        let guard = self.state.lock();
        let st = guard
            .as_ref()
            .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
        Ok(DeviceIdentity {
            endpoint_id: st.endpoint.id().to_string(),
            device_name: st.device_name.clone(),
            device_code: None,
            platform: DeviceIdentity::current_platform().to_string(),
            capabilities: st.capabilities.clone(),
            trust_status: TrustStatus::Trusted,
        })
    }

    pub fn get_address(&self) -> Result<EndpointAddr> {
        let guard = self.state.lock();
        let st = guard
            .as_ref()
            .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
        let mut addr = st.endpoint.addr();
        if st.net_cfg.mode == NetworkMode::LanOnly {
            let lan_only: Vec<TransportAddr> = addr
                .ip_addrs()
                .filter(|sa| is_lan_candidate(sa))
                .copied()
                .map(TransportAddr::Ip)
                .collect();
            addr = EndpointAddr::from_parts(addr.id, lan_only);
        }
        Ok(addr)
    }

    pub fn list_lan_peers(&self) -> Vec<LanPeer> {
        self.state
            .lock()
            .as_ref()
            .map(|s| s.discovery.list())
            .unwrap_or_default()
    }

    /// Connects to remote endpoint after full TLS 1.3 / QUIC handshake (no business 0-RTT).
    pub async fn connect(&self, target: EndpointConnectTarget) -> Result<PeerConnection> {
        let (ep, timeout_ms, mode) = {
            let guard = self.state.lock();
            let st = guard
                .as_ref()
                .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
            (
                st.endpoint.clone(),
                st.net_cfg.connection_timeout_ms.max(2000),
                st.net_cfg.mode,
            )
        };

        let mut addr = target.into_endpoint_addr();
        let expected_id = addr.id;
        if mode == NetworkMode::LanOnly {
            let filtered: Vec<TransportAddr> = addr
                .ip_addrs()
                .filter(|sa| is_lan_candidate(sa))
                .copied()
                .map(TransportAddr::Ip)
                .collect();
            addr = EndpointAddr::from_parts(expected_id, filtered);
        } else if mode == NetworkMode::DirectOnly {
            let filtered: Vec<TransportAddr> = addr
                .ip_addrs()
                .copied()
                .map(TransportAddr::Ip)
                .collect();
            addr = EndpointAddr::from_parts(expected_id, filtered);
        }

        let conn: Connection = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            ep.connect(addr, ALPN),
        )
        .await
        .map_err(|_| RdError::Timeout(format!("连接远端 {} 超时 ({timeout_ms}ms)", expected_id)))?
        .map_err(|e| RdError::Network(format!("建立 QUIC 连接失败: {e}")))?;

        if conn.remote_id() != expected_id {
            conn.close(10u32.into(), b"endpoint_id_mismatch");
            return Err(RdError::Security("握手后远端 EndpointId 与预期不一致".into()));
        }
        if conn.alpn() != ALPN {
            conn.close(11u32.into(), b"alpn_mismatch");
            return Err(RdError::Protocol("ALPN 协商不匹配".into()));
        }

        let peer = PeerConnection::new(conn);
        if let Some(st) = self.state.lock().as_mut() {
            st.connections.insert(peer.stable_id(), peer.clone());
        }
        Ok(peer)
    }

    /// Accepts the next incoming connection completing full handshake (no business 0-RTT).
    pub async fn accept(&self) -> Result<PeerConnection> {
        let ep = self.endpoint()?;
        loop {
            let incoming = ep
                .accept()
                .await
                .ok_or_else(|| RdError::Network("Endpoint 已关闭，停止接收连接".into()))?;
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    warn!(error = %e, "incoming QUIC handshake failed");
                    continue;
                }
            };
            if conn.alpn() != ALPN {
                warn!("rejected incoming connection with unexpected ALPN");
                conn.close(11u32.into(), b"invalid_alpn");
                continue;
            }
            let peer = PeerConnection::new(conn);
            if let Some(st) = self.state.lock().as_mut() {
                st.connections.insert(peer.stable_id(), peer.clone());
            }
            return Ok(peer);
        }
    }

    pub async fn open_stream(
        &self,
        conn: &PeerConnection,
        channel: ChannelId,
        session_epoch: u32,
    ) -> Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)> {
        conn.open_channel_bi(channel, session_epoch).await
    }

    pub fn send_datagram(&self, conn: &PeerConnection, data: bytes::Bytes) -> Result<()> {
        conn.send_datagram(data)
    }

    pub fn watch_paths(&self, conn: &PeerConnection) -> PathWatcherHandle {
        PathWatcherHandle::watch(conn.raw().clone())
    }

    pub fn get_metrics(&self, conn: &PeerConnection) -> PathSnapshot {
        collect_path_snapshot(conn.raw())
    }

    pub fn diagnostics(&self) -> Result<NetworkDiagnostics> {
        let guard = self.state.lock();
        let st = guard
            .as_ref()
            .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
        let mode_label = format!("{:?}", st.net_cfg.mode);
        let lan_peers = st.discovery.list();
        Ok(build_endpoint_diagnostics(
            &st.endpoint,
            &mode_label,
            st.net_cfg.lan_discovery,
            lan_peers.len(),
        ))
    }

    pub fn disconnect(&self, conn: &PeerConnection, reason: &str) {
        conn.close(0u32, reason.as_bytes());
        if let Some(st) = self.state.lock().as_mut() {
            st.connections.remove(&conn.stable_id());
        }
    }

    pub async fn shutdown(&self) {
        let prev = self.state.lock().take();
        if let Some(mut st) = prev {
            st.discovery.shutdown();
            for (_, conn) in st.connections.drain() {
                conn.close(0u32, b"shutdown");
            }
            st.endpoint.close().await;
            info!("NetworkEngine shut down cleanly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_core::CapabilityManifest;

    #[tokio::test]
    async fn dual_instance_iroh_lan_only_connects_and_exchanges_stream_and_datagram() {
        let host = NetworkEngine::new();
        let client = NetworkEngine::new();

        let cfg = NetworkConfig {
            mode: NetworkMode::LanOnly,
            lan_discovery: false,
            ..Default::default()
        };

        let host_key = SecretKey::generate();
        let client_key = SecretKey::generate();

        let host_id = host
            .start(
                host_key,
                "HostInst".into(),
                CapabilityManifest::default(),
                cfg.clone(),
                SecuritySettings::default(),
            )
            .await
            .unwrap();
        let _client_id = client
            .start(
                client_key,
                "ClientInst".into(),
                CapabilityManifest::default(),
                cfg,
                SecuritySettings::default(),
            )
            .await
            .unwrap();

        let host_addr = host.get_address().unwrap();
        // Verify LanOnly does NOT expose any relay URLs
        assert_eq!(host_addr.relay_urls().count(), 0);

        let accept_task = tokio::spawn(async move {
            let conn = host.accept().await.unwrap();
            let (hdr, mut send, mut recv) = conn.accept_bi_with_header().await.unwrap();
            assert_eq!(hdr.channel, ChannelId::SessionControl);
            let mut buf = [0u8; 4];
            tokio::io::AsyncReadExt::read_exact(&mut recv, &mut buf)
                .await
                .unwrap();
            assert_eq!(&buf, b"ping");
            tokio::io::AsyncWriteExt::write_all(&mut send, b"pong")
                .await
                .unwrap();
            let _ = send.finish();

            let dgram = conn.read_datagram().await.unwrap();
            assert_eq!(dgram.as_ref(), b"dgram-hello");
            (host, conn)
        });

        let c_conn = client
            .connect(EndpointConnectTarget::Addr(host_addr))
            .await
            .unwrap();
        assert_eq!(c_conn.remote_endpoint_id(), host_id.endpoint_id);

        let watcher = client.watch_paths(&c_conn);
        let (mut send, mut recv) = client
            .open_stream(&c_conn, ChannelId::SessionControl, 0)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut send, b"ping")
            .await
            .unwrap();
        let mut rbuf = [0u8; 4];
        tokio::io::AsyncReadExt::read_exact(&mut recv, &mut rbuf)
            .await
            .unwrap();
        assert_eq!(&rbuf, b"pong");

        client
            .send_datagram(&c_conn, bytes::Bytes::from_static(b"dgram-hello"))
            .unwrap();

        let snap = watcher.latest();
        assert!(snap.active_path_kind.is_direct());
        assert_eq!(snap.relay_traffic_ratio, 0.0);

        let (host, h_conn) = accept_task.await.unwrap();
        host.disconnect(&h_conn, "done");
        client.disconnect(&c_conn, "done");
        host.shutdown().await;
        client.shutdown().await;
    }
}
