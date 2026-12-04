use iroh::address_lookup::{AddrFilter, DnsAddressLookup, PkarrPublisher, PkarrResolver};
use iroh::endpoint::{
    presets, BindOpts, Connection, PortmapperConfig, QuicTransportConfig, VarInt,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr};
use parking_lot::Mutex;
use rd_core::{
    CapabilityManifest, DeviceIdentity, NetworkConfig, NetworkMode, ProxyMode, RdError, Result,
    SecuritySettings, TrustStatus,
};
use rd_platform_windows::network::{
    is_proxy_tun_ip, probe_direct_network_plan, DirectNetworkPlan,
};
use rd_protocol::{ChannelId, ALPN};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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
use crate::proxy::{apply_process_proxy_policy, build_direct_dns_resolver};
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

fn is_allowed_direct_ip(ip: IpAddr, excluded: &HashSet<IpAddr>) -> bool {
    if is_proxy_tun_ip(ip) || excluded.contains(&ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_link_local()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && !v4.is_broadcast()
        }
        IpAddr::V6(v6) => !v6.is_unspecified() && !v6.is_multicast(),
    }
}

fn is_lan_candidate(addr: &SocketAddr) -> bool {
    if is_proxy_tun_ip(addr.ip()) {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn build_addr_filter(mode: NetworkMode, excluded: Arc<HashSet<IpAddr>>) -> AddrFilter {
    AddrFilter::new(move |addrs| {
        let filtered: Vec<TransportAddr> = addrs
            .iter()
            .filter(|a| match a {
                TransportAddr::Ip(sa) => {
                    if !is_allowed_direct_ip(sa.ip(), &excluded) {
                        return false;
                    }
                    match mode {
                        NetworkMode::LanOnly => is_lan_candidate(sa),
                        _ => true,
                    }
                }
                TransportAddr::Relay(_) => {
                    !matches!(mode, NetworkMode::LanOnly | NetworkMode::DirectOnly)
                }
                _ => false,
            })
            .cloned()
            .collect();
        Cow::Owned(filtered)
    })
}

fn apply_physical_nic_bindings(
    mut builder: iroh::endpoint::Builder,
    net_cfg: &NetworkConfig,
    plan: &DirectNetworkPlan,
) -> std::result::Result<(iroh::endpoint::Builder, Option<String>), String> {
    let want_v4 = net_cfg.ipv4_enabled && plan.primary_ipv4.is_some();
    let want_v6 = net_cfg.ipv6_enabled && plan.primary_ipv6.is_some();
    if !want_v4 && !want_v6 {
        return Ok((builder, None));
    }

    builder = builder.clear_ip_transports();
    let mut bound_label: Option<String> = None;

    if net_cfg.ipv4_enabled {
        if let Some(primary) = &plan.primary_ipv4 {
            // Iroh 1.5 requires non-default IPv4 sockets to be registered BEFORE the default-route
            // IPv4 socket, otherwise `bind_addr_with_opts` rejects with `DuplicateDefaultAddr`.
            builder = builder
                .bind_addr_with_opts(
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    BindOpts::default()
                        .set_prefix_len(8)
                        .set_is_default_route(false)
                        .set_is_required(false),
                )
                .map_err(|e| format!("绑定 IPv4 Loopback 失败: {e}"))?;

            let mut seen_v4 = HashSet::new();
            seen_v4.insert(primary.ip);
            seen_v4.insert(IpAddr::V4(Ipv4Addr::LOCALHOST));

            for iface in plan
                .physical_interfaces
                .iter()
                .chain(plan.secondary_interfaces.iter())
            {
                if matches!(iface.ip, IpAddr::V4(_)) && seen_v4.insert(iface.ip) {
                    let prefix = if iface.prefix_len == 0 {
                        24
                    } else {
                        iface.prefix_len.min(32)
                    };
                    builder = builder
                        .bind_addr_with_opts(
                            SocketAddr::new(iface.ip, 0),
                            BindOpts::default()
                                .set_prefix_len(prefix)
                                .set_is_default_route(false)
                                .set_is_required(false),
                        )
                        .map_err(|e| format!("绑定备选 IPv4 网卡 {} 失败: {e}", iface.ip))?;
                }
            }

            let primary_prefix = if primary.prefix_len == 0 {
                24
            } else {
                primary.prefix_len.min(32)
            };
            builder = builder
                .bind_addr_with_opts(
                    SocketAddr::new(primary.ip, 0),
                    BindOpts::default()
                        .set_prefix_len(primary_prefix)
                        .set_is_default_route(true)
                        .set_is_required(false),
                )
                .map_err(|e| format!("绑定主物理 IPv4 网卡 {} 失败: {e}", primary.ip))?;
            bound_label = Some(format!("{} ({})", primary.name, primary.ip));
        } else {
            builder = builder
                .bind_addr("0.0.0.0:0")
                .map_err(|e| format!("绑定 IPv4 通配符地址失败: {e}"))?;
        }
    }

    if net_cfg.ipv6_enabled {
        if let Some(primary6) = &plan.primary_ipv6 {
            builder = builder
                .bind_addr_with_opts(
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
                    BindOpts::default()
                        .set_prefix_len(128)
                        .set_is_default_route(false)
                        .set_is_required(false),
                )
                .map_err(|e| format!("绑定 IPv6 Loopback 失败: {e}"))?;

            let prefix6 = if primary6.prefix_len == 0 {
                64
            } else {
                primary6.prefix_len.min(128)
            };
            builder = builder
                .bind_addr_with_opts(
                    SocketAddr::new(primary6.ip, 0),
                    BindOpts::default()
                        .set_prefix_len(prefix6)
                        .set_is_default_route(true)
                        .set_is_required(false),
                )
                .map_err(|e| format!("绑定主物理 IPv6 网卡 {} 失败: {e}", primary6.ip))?;
            if bound_label.is_none() {
                bound_label = Some(format!("{} ({})", primary6.name, primary6.ip));
            }
        } else {
            builder = builder
                .bind_addr_with_opts("[::]:0", BindOpts::default().set_is_required(false))
                .map_err(|e| format!("绑定 IPv6 通配符地址失败: {e}"))?;
        }
    }

    Ok((builder, bound_label))
}

/// Computes resilient QUIC keepalive & idle timeouts:
/// `(conn_keep_alive, conn_max_idle, path_keep_alive, path_max_idle)`.
///
/// Guarantees `conn_max_idle >= max(30s, 5 * heartbeat)` so high packet loss, high RTT,
/// or Relay path transitions never falsely kill an active session, while honoring `iroh 1.5`
/// per-path limits (`path_keep_alive <= 5s`, `path_max_idle <= 15s`).
pub fn compute_quic_timeouts(heartbeat_interval_ms: u64) -> (Duration, Duration, Duration, Duration) {
    let hb = Duration::from_millis(heartbeat_interval_ms.clamp(1000, 10_000));
    let conn_idle = (hb * 5).max(Duration::from_secs(30));
    let path_hb = hb.min(Duration::from_secs(3));
    let path_idle = Duration::from_secs(15);
    (hb, conn_idle, path_hb, path_idle)
}

/// Tightened QUIC datagram send buffer (64 KiB vs 1 MiB default) to prevent multi-second
/// stale frame queueing and datagram starvation of high-priority control/input streams.
pub const QUIC_DATAGRAM_SEND_BUFFER_BYTES: usize = 64 * 1024;
pub const QUIC_DATAGRAM_RECV_BUFFER_BYTES: usize = 256 * 1024;
/// Tightened QUIC send window (512 KiB vs 4 MiB) to cap weak-link bufferbloat while
/// sustaining high throughput on LAN / WAN direct paths.
pub const QUIC_SEND_WINDOW_BYTES: u64 = 512 * 1024;
pub const QUIC_STREAM_RECV_WINDOW_BYTES: u32 = 512 * 1024;
pub const QUIC_CONN_RECV_WINDOW_BYTES: u32 = 4 * 1024 * 1024;

fn build_quic_transport_config(net_cfg: &NetworkConfig) -> QuicTransportConfig {
    let (hb, conn_idle, path_hb, path_idle) =
        compute_quic_timeouts(net_cfg.quic.heartbeat_interval_ms);
    let mut builder = QuicTransportConfig::builder()
        .keep_alive_interval(hb)
        .default_path_keep_alive_interval(path_hb)
        .default_path_max_idle_timeout(path_idle)
        .receive_window(VarInt::from_u32(QUIC_CONN_RECV_WINDOW_BYTES))
        .stream_receive_window(VarInt::from_u32(QUIC_STREAM_RECV_WINDOW_BYTES))
        .send_window(QUIC_SEND_WINDOW_BYTES)
        .datagram_send_buffer_size(QUIC_DATAGRAM_SEND_BUFFER_BYTES)
        .max_concurrent_bidi_streams(VarInt::from_u32(32))
        .max_concurrent_uni_streams(VarInt::from_u32(128));
    if net_cfg.quic.datagram_enabled {
        builder = builder.datagram_receive_buffer_size(Some(QUIC_DATAGRAM_RECV_BUFFER_BYTES));
    } else {
        builder = builder.datagram_receive_buffer_size(None);
    }
    if let Ok(idle) = conn_idle.try_into() {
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
    excluded_ips: Arc<HashSet<IpAddr>>,
    proxy_bypass_active: bool,
    bound_physical_nic: Option<String>,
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

        let proxy_report = apply_process_proxy_policy(net_cfg.proxy_mode);
        let net_plan = probe_direct_network_plan();
        let excluded_ips = Arc::new(net_plan.excluded_ips.clone());
        let proxy_bypass_active = net_cfg.proxy_mode == ProxyMode::Direct;

        let app_cfg = rd_core::AppConfig {
            network: net_cfg.clone(),
            security: sec_cfg,
            ..Default::default()
        };
        let policy = app_cfg.effective_policy();
        let relay_mode = build_relay_mode(&policy)?;

        let build_endpoint = |use_physical_bind: bool| -> Result<(iroh::endpoint::Builder, Option<String>)> {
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
                    .portmapper_config(PortmapperConfig::Disabled),
                NetworkMode::Private | NetworkMode::DirectOnly => Endpoint::builder(presets::Minimal),
            };

            // Filter out proxy TUN (198.18.0.0/15), APIPA (169.254.0.0/16), and virtual noise NICs
            builder = builder.addr_filter(build_addr_filter(policy.mode, excluded_ips.clone()));

            if !policy.portmapper_enabled {
                builder = builder.portmapper_config(PortmapperConfig::Disabled);
            }

            if net_cfg.proxy_mode == ProxyMode::SystemEnv
                && policy.mode != NetworkMode::LanOnly
            {
                builder = builder.proxy_from_env();
            } else if net_cfg.proxy_mode == ProxyMode::Direct
                && policy.mode != NetworkMode::LanOnly
            {
                // Defeat local proxy TUN port-53 Fake-IP hijacking via anti-Fake-IP DoT resolver
                builder = builder.dns_resolver(build_direct_dns_resolver(net_plan.proxy_tun_detected));
            }

            builder = builder
                .secret_key(secret_key.clone())
                .alpns(vec![ALPN.to_vec()])
                .relay_mode(relay_mode.clone())
                .transport_config(build_quic_transport_config(&net_cfg));

            let mut bound_nic: Option<String> = None;
            if use_physical_bind
                && net_cfg.proxy_mode == ProxyMode::Direct
                && net_plan.proxy_tun_detected
                && (net_plan.primary_ipv4.is_some() || net_plan.primary_ipv6.is_some())
            {
                match apply_physical_nic_bindings(builder, &net_cfg, &net_plan) {
                    Ok((b, nic)) => {
                        builder = b;
                        bound_nic = nic;
                    }
                    Err(err_msg) => {
                        return Err(RdError::Network(err_msg));
                    }
                }
            } else if !net_cfg.ipv6_enabled && net_cfg.ipv4_enabled {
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
            Ok((builder, bound_nic))
        };

        let prefer_physical_bind = net_cfg.proxy_mode == ProxyMode::Direct
            && net_plan.proxy_tun_detected
            && (net_plan.primary_ipv4.is_some() || net_plan.primary_ipv6.is_some());

        let (endpoint, bound_physical_nic) = if prefer_physical_bind {
            match build_endpoint(true) {
                Ok((builder, nic)) => match builder.bind().await {
                    Ok(ep) => {
                        info!(
                            bound_nic = ?nic,
                            proxy_tuns = ?net_plan.proxy_tun_names,
                            cleared_env_proxy = ?proxy_report.env_vars_cleared,
                            "NetworkEngine bound directly to physical NIC to bypass proxy TUN"
                        );
                        (ep, nic)
                    }
                    Err(e) => {
                        warn!(
                            error = %e,
                            "physical NIC direct bind failed; falling back to standard bind"
                        );
                        let (fallback_builder, _) = build_endpoint(false)?;
                        let ep = fallback_builder
                            .bind()
                            .await
                            .map_err(|fe| RdError::Network(format!("启动 Iroh Endpoint 失败: {fe}")))?;
                        (ep, None)
                    }
                },
                Err(e) => {
                    warn!(
                        error = %e,
                        "physical NIC bind configuration failed; falling back to standard bind"
                    );
                    let (fallback_builder, _) = build_endpoint(false)?;
                    let ep = fallback_builder
                        .bind()
                        .await
                        .map_err(|fe| RdError::Network(format!("启动 Iroh Endpoint 失败: {fe}")))?;
                    (ep, None)
                }
            }
        } else {
            let (builder, nic) = build_endpoint(false)?;
            let ep = builder
                .bind()
                .await
                .map_err(|e| RdError::Network(format!("启动 Iroh Endpoint 失败: {e}")))?;
            (ep, nic)
        };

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
            excluded_ips,
            proxy_bypass_active,
            bound_physical_nic,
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
        let raw = st.endpoint.addr();
        let mut parts: Vec<TransportAddr> = Vec::new();
        if !matches!(
            st.net_cfg.mode,
            NetworkMode::LanOnly | NetworkMode::DirectOnly
        ) {
            for r in raw.relay_urls() {
                parts.push(TransportAddr::Relay(r.clone()));
            }
        }
        for sa in raw.ip_addrs() {
            if !is_allowed_direct_ip(sa.ip(), &st.excluded_ips) {
                continue;
            }
            if st.net_cfg.mode == NetworkMode::LanOnly && !is_lan_candidate(sa) {
                continue;
            }
            parts.push(TransportAddr::Ip(*sa));
        }
        Ok(EndpointAddr::from_parts(raw.id, parts))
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
        let (ep, timeout_ms, mode, lan_peers) = {
            let guard = self.state.lock();
            let st = guard
                .as_ref()
                .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
            (
                st.endpoint.clone(),
                st.net_cfg.connection_timeout_ms.max(2000),
                st.net_cfg.mode,
                st.discovery.list(),
            )
        };

        let raw_addr = target.into_endpoint_addr();
        let expected_id = raw_addr.id;
        let expected_id_str = expected_id.to_string();
        let empty_excluded = HashSet::new();

        let mut parts: Vec<TransportAddr> = Vec::new();
        let mut seen_ips: HashSet<SocketAddr> = HashSet::new();

        if !matches!(mode, NetworkMode::LanOnly | NetworkMode::DirectOnly) {
            for r in raw_addr.relay_urls() {
                parts.push(TransportAddr::Relay(r.clone()));
            }
        }
        for sa in raw_addr.ip_addrs() {
            if !is_allowed_direct_ip(sa.ip(), &empty_excluded) {
                continue;
            }
            if mode == NetworkMode::LanOnly && !is_lan_candidate(sa) {
                continue;
            }
            if seen_ips.insert(*sa) {
                parts.push(TransportAddr::Ip(*sa));
            }
        }

        // Automatically enrich bare EndpointId / invite with LAN mDNS direct addresses when discovered
        if let Some(peer) = lan_peers.iter().find(|p| p.endpoint_id == expected_id_str) {
            let mut merged = 0usize;
            for s in &peer.direct_addrs {
                if let Ok(sa) = s.parse::<SocketAddr>() {
                    if !is_allowed_direct_ip(sa.ip(), &empty_excluded) {
                        continue;
                    }
                    if mode == NetworkMode::LanOnly && !is_lan_candidate(&sa) {
                        continue;
                    }
                    if seen_ips.insert(sa) {
                        parts.push(TransportAddr::Ip(sa));
                        merged += 1;
                    }
                }
            }
            if merged > 0 {
                info!(
                    endpoint_id = %expected_id_str,
                    merged_lan_addrs = merged,
                    "merged LAN mDNS direct addresses for faster direct connect"
                );
            }
        }

        let addr = EndpointAddr::from_parts(expected_id, parts);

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
            st.net_cfg.quic.datagram_enabled,
            st.proxy_bypass_active,
            st.bound_physical_nic.clone(),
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

    #[test]
    fn addr_filter_rejects_proxy_tun_apipa_and_excluded_ips() {
        let mut excluded = HashSet::new();
        excluded.insert(IpAddr::V4(Ipv4Addr::new(172, 30, 192, 1)));
        let excluded = Arc::new(excluded);

        assert!(!is_allowed_direct_ip(
            IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
            &excluded
        ));
        assert!(!is_allowed_direct_ip(
            IpAddr::V4(Ipv4Addr::new(198, 19, 12, 34)),
            &excluded
        ));
        assert!(!is_allowed_direct_ip(
            IpAddr::V4(Ipv4Addr::new(169, 254, 173, 86)),
            &excluded
        ));
        assert!(!is_allowed_direct_ip(
            IpAddr::V4(Ipv4Addr::new(172, 30, 192, 1)),
            &excluded
        ));
        assert!(is_allowed_direct_ip(
            IpAddr::V4(Ipv4Addr::new(192, 168, 50, 18)),
            &excluded
        ));
        assert!(is_allowed_direct_ip(
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            &excluded
        ));
        assert!(is_allowed_direct_ip(
            IpAddr::V4(Ipv4Addr::new(172, 16, 3, 23)),
            &excluded
        ));

        let apipa: SocketAddr = "169.254.1.2:4433".parse().unwrap();
        let tun: SocketAddr = "198.18.0.1:4433".parse().unwrap();
        let lan: SocketAddr = "192.168.50.18:4433".parse().unwrap();
        assert!(!is_lan_candidate(&apipa));
        assert!(!is_lan_candidate(&tun));
        assert!(is_lan_candidate(&lan));
    }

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

    #[test]
    fn quic_timeouts_guarantee_resilient_idle_and_path_bounds() {
        let (hb2, idle2, phb2, pidle2) = compute_quic_timeouts(2000);
        assert_eq!(hb2, Duration::from_secs(2));
        assert!(idle2 >= Duration::from_secs(30));
        assert!(idle2 >= hb2 * 5);
        assert!(phb2 <= Duration::from_secs(5));
        assert!(pidle2 <= Duration::from_secs(15));

        let (hb10, idle10, phb10, pidle10) = compute_quic_timeouts(10_000);
        assert_eq!(hb10, Duration::from_secs(10));
        assert_eq!(idle10, Duration::from_secs(50));
        assert!(phb10 <= Duration::from_secs(5));
        assert!(pidle10 <= Duration::from_secs(15));
    }

    #[tokio::test]
    async fn quic_stream_priorities_tight_datagram_buffer_and_tracked_short_streams() {
        use crate::connection::channel_stream_priority;
        use crate::datagram::send_video_fragments_datagram;
        use crate::stream::{
            recv_video_short_stream, send_video_short_stream_tracked, VideoShortStreamTracker,
        };
        use bytes::Bytes;
        use tokio::sync::Semaphore;

        let host = NetworkEngine::new();
        let client = NetworkEngine::new();
        let cfg = NetworkConfig {
            mode: NetworkMode::LanOnly,
            lan_discovery: false,
            ..Default::default()
        };

        host.start(
            SecretKey::generate(),
            "PrioHost".into(),
            CapabilityManifest::default(),
            cfg.clone(),
            SecuritySettings::default(),
        )
        .await
        .unwrap();
        client
            .start(
                SecretKey::generate(),
                "PrioClient".into(),
                CapabilityManifest::default(),
                cfg,
                SecuritySettings::default(),
            )
            .await
            .unwrap();

        let host_addr = host.get_address().unwrap();
        let accept_task = tokio::spawn(async move {
            let conn = host.accept().await.unwrap();
            let (hdr, send, _recv) = conn.accept_bi_with_header().await.unwrap();
            assert_eq!(hdr.channel, ChannelId::SessionControl);
            assert_eq!(
                send.priority().unwrap(),
                channel_stream_priority(ChannelId::SessionControl)
            );
            // Drain earlier uni streams opened for priority checks until the tracked Video IDR arrives
            loop {
                let (uhdr, urecv) = conn.accept_uni_with_header().await.unwrap();
                if uhdr.channel == ChannelId::Video {
                    let payload = recv_video_short_stream(urecv, 64 * 1024, Duration::from_secs(2))
                        .await
                        .unwrap();
                    assert_eq!(payload.len(), 2048);
                    break;
                }
            }
            (host, conn)
        });

        let c_conn = client
            .connect(EndpointConnectTarget::Addr(host_addr))
            .await
            .unwrap();

        // 1. Verify tightened datagram send buffer (64 KiB vs old 1 MiB default)
        let dgram_space = c_conn.datagram_send_buffer_space();
        assert!(
            dgram_space <= QUIC_DATAGRAM_SEND_BUFFER_BYTES,
            "expected tightened datagram buffer <= {}, got {}",
            QUIC_DATAGRAM_SEND_BUFFER_BYTES,
            dgram_space
        );

        // 2. Verify atomic datagram admission drops oversized frame burst cleanly without partial queueing
        let max_dg = c_conn.max_datagram_size().unwrap();
        let frag_sz = max_dg.min(1000);
        let huge_frags: Vec<Bytes> = (0..100).map(|_| Bytes::from(vec![0xAB; frag_sz])).collect();
        let dg_res = send_video_fragments_datagram(
            &c_conn,
            &huge_frags,
            std::time::Instant::now(),
            Duration::from_millis(200),
        );
        assert!(
            dg_res.is_err(),
            "frame exceeding 64KiB datagram buffer MUST be atomically rejected"
        );

        // 3. Verify QUIC stream priorities per ChannelId
        let (ctrl_s, _ctrl_r) = c_conn
            .open_channel_bi(ChannelId::SessionControl, 1)
            .await
            .unwrap();
        assert_eq!(ctrl_s.priority().unwrap(), 80);

        let kb_s = c_conn
            .open_channel_uni(ChannelId::KeyboardButton, 1)
            .await
            .unwrap();
        assert_eq!(kb_s.priority().unwrap(), 100);

        let ptr_s = c_conn
            .open_channel_uni(ChannelId::PointerMotion, 1)
            .await
            .unwrap();
        assert_eq!(ptr_s.priority().unwrap(), 40);

        let clip_s = c_conn
            .open_channel_uni(ChannelId::Clipboard, 1)
            .await
            .unwrap();
        assert_eq!(clip_s.priority().unwrap(), -50);

        let file_s = c_conn
            .open_channel_uni(ChannelId::FileTransfer, 1)
            .await
            .unwrap();
        assert_eq!(file_s.priority().unwrap(), -100);

        // 4. Verify tracked video short stream confirmed delivery with await_peer_ack=true
        let limiter = Arc::new(Semaphore::new(4));
        let tracker = Arc::new(VideoShortStreamTracker::new(2));
        send_video_short_stream_tracked(
            &c_conn,
            1,
            Bytes::from(vec![0x55; 2048]),
            true,
            Duration::from_secs(2),
            &limiter,
            &tracker,
            true,
        )
        .await
        .unwrap();
        assert_eq!(tracker.in_flight_count(), 0);
        assert_eq!(tracker.take_timed_out_keyframes(), 0);

        let (host, h_conn) = accept_task.await.unwrap();
        host.disconnect(&h_conn, "done");
        client.disconnect(&c_conn, "done");
        host.shutdown().await;
        client.shutdown().await;
    }
}
