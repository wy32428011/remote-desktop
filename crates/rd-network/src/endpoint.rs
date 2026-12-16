use iroh::address_lookup::{
    AddrFilter, DnsAddressLookup, MemoryLookup, PkarrPublisher, PkarrResolver,
};
use iroh::endpoint::{
    presets, BindOpts, Connection, PortmapperConfig, QuicTransportConfig, VarInt,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr, Watcher};
use parking_lot::{Mutex, RwLock};
use rd_core::{
    AppConfig, CapabilityManifest, DeviceIdentity, EffectivePolicy, NetworkConfig, NetworkMode,
    ProxyMode, RdError, Result, SecuritySettings, TrustStatus,
};
use rd_platform_windows::network::{
    is_apipa_or_invalid_ip, is_proxy_tun_ip, probe_direct_network_plan, DirectNetworkPlan,
};
use rd_protocol::{ChannelId, ALPN};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::connection::PeerConnection;
use crate::discovery::{LanDiscoveryHandle, LanPeer};
use crate::metrics::{
    build_endpoint_diagnostics, collect_path_snapshot, NetworkDiagnostics, PathSnapshot,
    PathWatcherHandle,
};
use crate::proxy::{apply_process_proxy_policy, build_direct_dns_resolver};
use crate::relay::{build_relay_mode, is_relay_url_allowed};

const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(3);
const PEER_ADDR_CACHE_CAPACITY: usize = 256;
const PEER_ADDR_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_CACHED_DIRECT_ADDRS_PER_PEER: usize = 8;
const MAX_CACHED_RELAYS_PER_PEER: usize = 4;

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

    pub fn endpoint_id(&self) -> EndpointId {
        match self {
            Self::EndpointId(id) => *id,
            Self::Addr(addr) => addr.id,
        }
    }

    pub fn into_endpoint_addr(self) -> EndpointAddr {
        match self {
            Self::EndpointId(id) => EndpointAddr::new(id),
            Self::Addr(addr) => addr,
        }
    }
}

/// Snapshot of local physical/virtual network interfaces used to detect NIC switches,
/// DHCP IP changes, offline -> online transitions, and proxy TUN appearance/disappearance.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkTopologyFingerprint {
    pub primary_ipv4: Option<IpAddr>,
    pub primary_ipv6: Option<IpAddr>,
    pub usable_ips: BTreeSet<IpAddr>,
    pub excluded_ips: BTreeSet<IpAddr>,
    pub proxy_tun_detected: bool,
}

impl NetworkTopologyFingerprint {
    pub fn from_plan(plan: &DirectNetworkPlan) -> Self {
        let mut usable = BTreeSet::new();
        for iface in plan
            .physical_interfaces
            .iter()
            .chain(plan.secondary_interfaces.iter())
        {
            if !is_proxy_tun_ip(iface.ip) && !is_apipa_or_invalid_ip(iface.ip) {
                usable.insert(iface.ip);
            }
        }
        if let Ok(ifaces) = if_addrs::get_if_addrs() {
            for iface in ifaces {
                let ip = iface.ip();
                if !is_proxy_tun_ip(ip)
                    && !is_apipa_or_invalid_ip(ip)
                    && !plan.excluded_ips.contains(&ip)
                {
                    usable.insert(ip);
                }
            }
        }
        Self {
            primary_ipv4: plan.primary_ipv4.as_ref().map(|i| i.ip),
            primary_ipv6: plan.primary_ipv6.as_ref().map(|i| i.ip),
            usable_ips: usable,
            excluded_ips: plan.excluded_ips.iter().copied().collect(),
            proxy_tun_detected: plan.proxy_tun_detected,
        }
    }
}

/// Result of a [`NetworkEngine::rebind`] / health recovery operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebindReport {
    /// True if the underlying `iroh::Endpoint` was hot-recreated (e.g. static physical NIC disappeared).
    pub recreated_endpoint: bool,
    /// True if `Endpoint::network_change()` was triggered in-place to rebind sockets, re-STUN, and reconnect Relay.
    pub notified_network_change: bool,
    /// True if LAN mDNS discovery was refreshed or recovered.
    pub mdns_refreshed: bool,
    pub bound_physical_nic: Option<String>,
    pub bound_sockets: Vec<String>,
}

#[derive(Debug, Clone)]
struct CachedPeerEntry {
    direct_addrs: Vec<SocketAddr>,
    relay_urls: Vec<RelayUrl>,
    updated_at: Instant,
}

#[derive(Debug, Default)]
struct PeerAddrCache {
    entries: HashMap<EndpointId, CachedPeerEntry>,
}

impl PeerAddrCache {
    fn prune_expired(&mut self, now: Instant) {
        self.entries
            .retain(|_, v| now.saturating_duration_since(v.updated_at) <= PEER_ADDR_CACHE_TTL);
        while self.entries.len() > PEER_ADDR_CACHE_CAPACITY {
            let Some(oldest_id) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.updated_at)
                .map(|(k, _)| *k)
            else {
                break;
            };
            self.entries.remove(&oldest_id);
        }
    }

    fn upsert(
        &mut self,
        endpoint_id: EndpointId,
        direct_addrs: Vec<SocketAddr>,
        relay_urls: Vec<RelayUrl>,
        now: Instant,
    ) -> Option<EndpointAddr> {
        self.prune_expired(now);
        if direct_addrs.is_empty() && relay_urls.is_empty() {
            return self.get(endpoint_id, now);
        }

        let entry = self
            .entries
            .entry(endpoint_id)
            .or_insert_with(|| CachedPeerEntry {
                direct_addrs: Vec::new(),
                relay_urls: Vec::new(),
                updated_at: now,
            });
        entry.updated_at = now;

        // MRU ordering: newly verified addresses go to the front
        let mut merged_ips = Vec::with_capacity(MAX_CACHED_DIRECT_ADDRS_PER_PEER);
        for sa in direct_addrs
            .into_iter()
            .chain(entry.direct_addrs.drain(..))
        {
            if !merged_ips.contains(&sa) {
                merged_ips.push(sa);
                if merged_ips.len() >= MAX_CACHED_DIRECT_ADDRS_PER_PEER {
                    break;
                }
            }
        }
        entry.direct_addrs = merged_ips;

        let mut merged_relays = Vec::with_capacity(MAX_CACHED_RELAYS_PER_PEER);
        for url in relay_urls.into_iter().chain(entry.relay_urls.drain(..)) {
            if !merged_relays.contains(&url) {
                merged_relays.push(url);
                if merged_relays.len() >= MAX_CACHED_RELAYS_PER_PEER {
                    break;
                }
            }
        }
        entry.relay_urls = merged_relays;

        self.get(endpoint_id, now)
    }

    fn get(&mut self, endpoint_id: EndpointId, now: Instant) -> Option<EndpointAddr> {
        self.prune_expired(now);
        let entry = self.entries.get(&endpoint_id)?;
        let mut parts = Vec::with_capacity(entry.relay_urls.len() + entry.direct_addrs.len());
        for r in &entry.relay_urls {
            parts.push(TransportAddr::Relay(r.clone()));
        }
        for sa in &entry.direct_addrs {
            parts.push(TransportAddr::Ip(*sa));
        }
        if parts.is_empty() {
            None
        } else {
            Some(EndpointAddr::from_parts(endpoint_id, parts))
        }
    }

    fn remove(&mut self, endpoint_id: &EndpointId) {
        self.entries.remove(endpoint_id);
    }

    fn all_valid(&mut self, now: Instant) -> Vec<EndpointAddr> {
        self.prune_expired(now);
        let ids: Vec<EndpointId> = self.entries.keys().copied().collect();
        ids.into_iter()
            .filter_map(|id| self.get(id, now))
            .collect()
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

fn is_allowed_direct_ip(ip: IpAddr, excluded: &HashSet<IpAddr>) -> bool {
    if is_proxy_tun_ip(ip) || (!ip.is_loopback() && excluded.contains(&ip)) {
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

fn sanitize_transport_addrs_by_policy<'a>(
    policy: &EffectivePolicy,
    excluded: &HashSet<IpAddr>,
    relays: impl IntoIterator<Item = &'a RelayUrl>,
    ips: impl IntoIterator<Item = &'a SocketAddr>,
) -> (Vec<RelayUrl>, Vec<SocketAddr>) {
    let mut out_relays = Vec::new();
    for r in relays {
        if is_relay_url_allowed(r, policy) && !out_relays.contains(r) {
            out_relays.push(r.clone());
        }
    }

    let mut out_ips = Vec::new();
    for sa in ips {
        if !is_allowed_direct_ip(sa.ip(), excluded) {
            continue;
        }
        if policy.mode == NetworkMode::LanOnly && !is_lan_candidate(sa) {
            continue;
        }
        if !out_ips.contains(sa) {
            out_ips.push(*sa);
        }
    }

    (out_relays, out_ips)
}

fn build_dynamic_addr_filter(
    policy: EffectivePolicy,
    excluded: Arc<RwLock<HashSet<IpAddr>>>,
) -> AddrFilter {
    AddrFilter::new(move |addrs| {
        let ex_guard = excluded.read();
        let filtered: Vec<TransportAddr> = addrs
            .iter()
            .filter(|a| match a {
                TransportAddr::Ip(sa) => {
                    if !is_allowed_direct_ip(sa.ip(), &ex_guard) {
                        return false;
                    }
                    match policy.mode {
                        NetworkMode::LanOnly => is_lan_candidate(sa),
                        _ => true,
                    }
                }
                TransportAddr::Relay(url) => is_relay_url_allowed(url, &policy),
                _ => false,
            })
            .cloned()
            .collect();
        Cow::Owned(filtered)
    })
}

#[derive(Debug, Clone, Default)]
struct PhysicalBindMeta {
    used_physical_bind: bool,
    bound_label: Option<String>,
    primary_v4: Option<IpAddr>,
    primary_v6: Option<IpAddr>,
}

fn apply_wildcard_bindings(
    mut builder: iroh::endpoint::Builder,
    net_cfg: &NetworkConfig,
) -> Result<iroh::endpoint::Builder> {
    builder = builder.clear_ip_transports();
    match (net_cfg.ipv4_enabled, net_cfg.ipv6_enabled) {
        (true, true) => {
            builder = builder
                .bind_addr_with_opts("0.0.0.0:0", BindOpts::default().set_is_required(false))
                .map_err(|e| RdError::Network(format!("绑定 IPv4 通配地址失败: {e}")))?
                .bind_addr_with_opts("[::]:0", BindOpts::default().set_is_required(false))
                .map_err(|e| RdError::Network(format!("绑定 IPv6 通配地址失败: {e}")))?;
        }
        (true, false) => {
            builder = builder
                .bind_addr("0.0.0.0:0")
                .map_err(|e| RdError::Network(format!("绑定 IPv4 地址失败: {e}")))?;
        }
        (false, true) => {
            builder = builder
                .bind_addr("[::]:0")
                .map_err(|e| RdError::Network(format!("绑定 IPv6 地址失败: {e}")))?;
        }
        (false, false) => {}
    }
    Ok(builder)
}

fn apply_physical_nic_bindings(
    mut builder: iroh::endpoint::Builder,
    net_cfg: &NetworkConfig,
    plan: &DirectNetworkPlan,
) -> std::result::Result<(iroh::endpoint::Builder, PhysicalBindMeta), String> {
    let want_v4 = net_cfg.ipv4_enabled && plan.primary_ipv4.is_some();
    let want_v6 = net_cfg.ipv6_enabled && plan.primary_ipv6.is_some();
    if !want_v4 && !want_v6 {
        let fb = apply_wildcard_bindings(builder, net_cfg).map_err(|e| e.to_string())?;
        return Ok((fb, PhysicalBindMeta::default()));
    }

    builder = builder.clear_ip_transports();
    let mut meta = PhysicalBindMeta {
        used_physical_bind: true,
        ..Default::default()
    };

    if net_cfg.ipv4_enabled {
        if let Some(primary) = &plan.primary_ipv4 {
            // Iroh 1.5 requires non-default IPv4 sockets to be registered BEFORE the default-route
            // IPv4 socket, otherwise `bind_addr_with_opts` rejects with `DuplicateDefaultAddr`.
            match builder.bind_addr_with_opts(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                BindOpts::default()
                    .set_prefix_len(8)
                    .set_is_default_route(false)
                    .set_is_required(false),
            ) {
                Ok(b) => builder = b,
                Err(e) => return Err(format!("绑定 IPv4 Loopback 失败: {e}")),
            }

            let mut seen_v4 = HashSet::new();
            seen_v4.insert(primary.ip);
            seen_v4.insert(IpAddr::V4(Ipv4Addr::LOCALHOST));

            for iface in plan
                .physical_interfaces
                .iter()
                .chain(plan.secondary_interfaces.iter())
            {
                if matches!(iface.ip, IpAddr::V4(_))
                    && is_allowed_direct_ip(iface.ip, &plan.excluded_ips)
                    && seen_v4.insert(iface.ip)
                {
                    let prefix = if iface.prefix_len == 0 {
                        24
                    } else {
                        iface.prefix_len.min(32)
                    };
                    match builder.bind_addr_with_opts(
                        SocketAddr::new(iface.ip, 0),
                        BindOpts::default()
                            .set_prefix_len(prefix)
                            .set_is_default_route(false)
                            .set_is_required(false),
                    ) {
                        Ok(b) => builder = b,
                        Err(e) => {
                            warn!(ip = %iface.ip, error = %e, "skipping invalid secondary IPv4 NIC during physical bind");
                            return Err(format!("绑定备选 IPv4 网卡 {} 失败: {e}", iface.ip));
                        }
                    }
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
                        .set_is_required(true),
                )
                .map_err(|e| format!("绑定主物理 IPv4 网卡 {} 失败: {e}", primary.ip))?;
            meta.primary_v4 = Some(primary.ip);
            meta.bound_label = Some(format!("{} ({})", primary.name, primary.ip));
        } else {
            builder = builder
                .bind_addr_with_opts("0.0.0.0:0", BindOpts::default().set_is_required(false))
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

            let mut seen_v6 = HashSet::new();
            seen_v6.insert(primary6.ip);
            seen_v6.insert(IpAddr::V6(Ipv6Addr::LOCALHOST));

            for iface in plan
                .physical_interfaces
                .iter()
                .chain(plan.secondary_interfaces.iter())
            {
                if matches!(iface.ip, IpAddr::V6(_))
                    && is_allowed_direct_ip(iface.ip, &plan.excluded_ips)
                    && seen_v6.insert(iface.ip)
                {
                    let prefix = if iface.prefix_len == 0 {
                        64
                    } else {
                        iface.prefix_len.min(128)
                    };
                    builder = builder
                        .bind_addr_with_opts(
                            SocketAddr::new(iface.ip, 0),
                            BindOpts::default()
                                .set_prefix_len(prefix)
                                .set_is_default_route(false)
                                .set_is_required(false),
                        )
                        .map_err(|e| format!("绑定备选 IPv6 网卡 {} 失败: {e}", iface.ip))?;
                }
            }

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
                        .set_is_required(true),
                )
                .map_err(|e| format!("绑定主物理 IPv6 网卡 {} 失败: {e}", primary6.ip))?;
            meta.primary_v6 = Some(primary6.ip);
            if meta.bound_label.is_none() {
                meta.bound_label = Some(format!("{} ({})", primary6.name, primary6.ip));
            }
        } else {
            builder = builder
                .bind_addr_with_opts("[::]:0", BindOpts::default().set_is_required(false))
                .map_err(|e| format!("绑定 IPv6 通配符地址失败: {e}"))?;
        }
    }

    Ok((builder, meta))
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
    let path_idle = Duration::from_secs(12);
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

#[allow(clippy::too_many_arguments)]
async fn bind_resilient_endpoint(
    secret_key: &SecretKey,
    net_cfg: &NetworkConfig,
    policy: &EffectivePolicy,
    net_plan: &DirectNetworkPlan,
    excluded_ips: &Arc<RwLock<HashSet<IpAddr>>>,
    memory_lookup: &MemoryLookup,
) -> Result<(Endpoint, PhysicalBindMeta)> {
    let relay_mode = build_relay_mode(policy)?;

    let build_candidate = |use_physical_bind: bool| -> Result<(iroh::endpoint::Builder, PhysicalBindMeta)> {
        let mut builder = match policy.mode {
            NetworkMode::Auto => {
                let mut b = Endpoint::builder(presets::Minimal)
                    .address_lookup(memory_lookup.clone());
                if policy.official_discovery_active {
                    b = b
                        .address_lookup(PkarrPublisher::n0_dns())
                        .address_lookup(PkarrResolver::n0_dns())
                        .address_lookup(DnsAddressLookup::n0_dns());
                }
                b
            }
            NetworkMode::LanOnly => Endpoint::builder(presets::Minimal)
                .address_lookup(memory_lookup.clone())
                .portmapper_config(PortmapperConfig::Disabled),
            NetworkMode::Private | NetworkMode::DirectOnly => Endpoint::builder(presets::Minimal)
                .address_lookup(memory_lookup.clone()),
        };

        // Dynamic AddrFilter strips proxy TUN (198.18.0.0/15), APIPA (169.254.0.0/16),
        // virtual noise NICs, and disallowed Relay URLs even when wildcard-bound!
        builder = builder.addr_filter(build_dynamic_addr_filter(
            policy.clone(),
            Arc::clone(excluded_ips),
        ));

        if !policy.portmapper_enabled {
            builder = builder.portmapper_config(PortmapperConfig::Disabled);
        }

        if net_cfg.proxy_mode == ProxyMode::SystemEnv && policy.mode != NetworkMode::LanOnly {
            builder = builder.proxy_from_env();
        } else if net_cfg.proxy_mode == ProxyMode::Direct && policy.mode != NetworkMode::LanOnly {
            builder = builder.dns_resolver(build_direct_dns_resolver(net_plan.proxy_tun_detected));
        }

        builder = builder
            .secret_key(secret_key.clone())
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(relay_mode.clone())
            .transport_config(build_quic_transport_config(net_cfg));

        if use_physical_bind {
            let (b, meta) = apply_physical_nic_bindings(builder, net_cfg, net_plan)
                .map_err(RdError::Network)?;
            Ok((b, meta))
        } else {
            let b = apply_wildcard_bindings(builder, net_cfg)?;
            Ok((b, PhysicalBindMeta::default()))
        }
    };

    let prefer_physical_bind = net_cfg.proxy_mode == ProxyMode::Direct
        && net_plan.proxy_tun_detected
        && ((net_cfg.ipv4_enabled && net_plan.primary_ipv4.is_some())
            || (net_cfg.ipv6_enabled && net_plan.primary_ipv6.is_some()));

    if prefer_physical_bind {
        match build_candidate(true) {
            Ok((builder, meta)) => match builder.bind().await {
                Ok(ep) => {
                    let sockets = ep.bound_sockets();
                    let v4_ok = meta
                        .primary_v4
                        .is_none_or(|ip| sockets.iter().any(|sa| sa.ip() == ip));
                    let v6_ok = meta
                        .primary_v6
                        .is_none_or(|ip| sockets.iter().any(|sa| sa.ip() == ip));
                    let has_non_loopback = sockets.iter().any(|sa| !sa.ip().is_loopback());
                    if v4_ok && v6_ok && has_non_loopback {
                        info!(
                            bound_nic = ?meta.bound_label,
                            proxy_tuns = ?net_plan.proxy_tun_names,
                            "NetworkEngine bound directly to physical NIC to bypass proxy TUN"
                        );
                        return Ok((ep, meta));
                    }
                    warn!(
                        ?sockets,
                        expected_v4 = ?meta.primary_v4,
                        expected_v6 = ?meta.primary_v6,
                        "physical NIC bind missing primary interface socket; closing and falling back to dual-stack wildcard bind"
                    );
                    ep.close().await;
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "physical NIC direct bind failed; falling back to dual-stack wildcard bind + AddrFilter"
                    );
                }
            },
            Err(e) => {
                warn!(
                    error = %e,
                    "physical NIC bind configuration failed; falling back to dual-stack wildcard bind + AddrFilter"
                );
            }
        }
    }

    let (fallback_builder, meta) = build_candidate(false)?;
    let ep = fallback_builder
        .bind()
        .await
        .map_err(|fe| RdError::Network(format!("启动 Iroh Endpoint 失败: {fe}")))?;
    Ok((ep, meta))
}

struct RunningState {
    secret_key: SecretKey,
    endpoint: Endpoint,
    discovery: LanDiscoveryHandle,
    memory_lookup: MemoryLookup,
    device_name: String,
    capabilities: CapabilityManifest,
    net_cfg: NetworkConfig,
    policy: EffectivePolicy,
    excluded_ips: Arc<RwLock<HashSet<IpAddr>>>,
    proxy_bypass_active: bool,
    bind_meta: PhysicalBindMeta,
    last_fingerprint: NetworkTopologyFingerprint,
    connections: HashMap<usize, PeerConnection>,
    health_cancel: CancellationToken,
    health_task: Option<JoinHandle<()>>,
}

struct EngineInner {
    state: Mutex<Option<RunningState>>,
    peer_cache: Mutex<PeerAddrCache>,
    rebind_lock: tokio::sync::Mutex<()>,
}

/// Centralized Iroh 1.5 + QUIC network facade with automatic NIC switch self-healing,
/// wildcard + anti-TUN `AddrFilter` fallback, and peer address caching (spec section 4.6).
#[derive(Clone)]
pub struct NetworkEngine {
    inner: Arc<EngineInner>,
}

impl Default for NetworkEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkEngine {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(EngineInner {
                state: Mutex::new(None),
                peer_cache: Mutex::new(PeerAddrCache::default()),
                rebind_lock: tokio::sync::Mutex::new(()),
            }),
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
        let _rebind_guard = self.inner.rebind_lock.lock().await;
        self.shutdown_locked().await;

        let _proxy_report = apply_process_proxy_policy(net_cfg.proxy_mode);
        let net_plan = probe_direct_network_plan();
        let fingerprint = NetworkTopologyFingerprint::from_plan(&net_plan);
        let excluded_ips = Arc::new(RwLock::new(net_plan.excluded_ips.clone()));
        let proxy_bypass_active = net_cfg.proxy_mode == ProxyMode::Direct;

        let app_cfg = AppConfig {
            network: net_cfg.clone(),
            security: sec_cfg.clone(),
            ..Default::default()
        };
        let policy = app_cfg.effective_policy();

        let memory_lookup = MemoryLookup::new();
        self.sync_cache_to_memory_lookup(&memory_lookup, &policy, &net_plan.excluded_ips);

        let (endpoint, bind_meta) = bind_resilient_endpoint(
            &secret_key,
            &net_cfg,
            &policy,
            &net_plan,
            &excluded_ips,
            &memory_lookup,
        )
        .await?;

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
        info!(
            %endpoint_id,
            mode = ?policy.mode,
            physical_bind = bind_meta.used_physical_bind,
            bound_nic = ?bind_meta.bound_label,
            "NetworkEngine started"
        );

        let identity = DeviceIdentity {
            endpoint_id,
            device_name: device_name.clone(),
            device_code: None,
            platform: DeviceIdentity::current_platform().to_string(),
            capabilities: capabilities.clone(),
            trust_status: TrustStatus::Trusted,
        };

        let health_cancel = CancellationToken::new();
        let health_task = Some(Self::spawn_health_monitor(
            Arc::downgrade(&self.inner),
            health_cancel.clone(),
        ));

        *self.inner.state.lock() = Some(RunningState {
            secret_key,
            endpoint,
            discovery,
            memory_lookup,
            device_name,
            capabilities,
            net_cfg,
            policy,
            excluded_ips,
            proxy_bypass_active,
            bind_meta,
            last_fingerprint: fingerprint,
            connections: HashMap::new(),
            health_cancel,
            health_task,
        });

        Ok(identity)
    }

    fn spawn_health_monitor(
        weak_inner: Weak<EngineInner>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(HEALTH_CHECK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick right at startup
            interval.tick().await;

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let Some(inner) = weak_inner.upgrade() else {
                            break;
                        };
                        let Ok(_guard) = inner.rebind_lock.try_lock() else {
                            // Another manual rebind/start/shutdown is in progress; skip this cycle
                            continue;
                        };
                        let engine = NetworkEngine { inner: Arc::clone(&inner) };
                        if let Err(e) = engine.check_health_locked().await {
                            debug!(error = %e, "periodic network health check reported error");
                        }
                    }
                }
            }
        })
    }

    pub fn is_running(&self) -> bool {
        self.inner.state.lock().is_some()
    }

    fn endpoint(&self) -> Result<Endpoint> {
        self.inner
            .state
            .lock()
            .as_ref()
            .map(|s| s.endpoint.clone())
            .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))
    }

    /// Returns the number of currently alive (non-closed) QUIC peer connections, pruning closed handles.
    pub fn active_connection_count(&self) -> usize {
        let mut guard = self.inner.state.lock();
        let Some(st) = guard.as_mut() else {
            return 0;
        };
        st.connections.retain(|_, c| c.is_alive());
        st.connections.len()
    }

    pub fn get_identity(&self) -> Result<DeviceIdentity> {
        let guard = self.inner.state.lock();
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
        let guard = self.inner.state.lock();
        let st = guard
            .as_ref()
            .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
        let raw = st.endpoint.addr();
        let ex_guard = st.excluded_ips.read();
        let relays_in: Vec<RelayUrl> = raw.relay_urls().cloned().collect();
        let ips_in: Vec<SocketAddr> = raw.ip_addrs().copied().collect();
        let (relays, ips) =
            sanitize_transport_addrs_by_policy(&st.policy, &ex_guard, &relays_in, &ips_in);

        let mut parts: Vec<TransportAddr> = Vec::with_capacity(relays.len() + ips.len());
        for r in relays {
            parts.push(TransportAddr::Relay(r));
        }
        for sa in ips {
            parts.push(TransportAddr::Ip(sa));
        }
        Ok(EndpointAddr::from_parts(raw.id, parts))
    }

    pub fn list_lan_peers(&self) -> Vec<LanPeer> {
        self.inner
            .state
            .lock()
            .as_ref()
            .map(|s| s.discovery.list())
            .unwrap_or_default()
    }

    /// Manually seeds or updates the in-memory peer address cache (Direct Addrs + Relay URLs)
    /// while strictly enforcing the active `NetworkMode` security isolation policy.
    pub fn cache_peer_addr(&self, addr: EndpointAddr) {
        let (policy_opt, excluded, mem_lookup_opt) = {
            let guard = self.inner.state.lock();
            match guard.as_ref() {
                Some(st) => {
                    let ex = st.excluded_ips.read().clone();
                    (
                        Some(st.policy.clone()),
                        ex,
                        Some(st.memory_lookup.clone()),
                    )
                }
                None => (None, HashSet::new(), None),
            }
        };

        let raw_relays: Vec<RelayUrl> = addr.relay_urls().cloned().collect();
        let raw_ips: Vec<SocketAddr> = addr.ip_addrs().copied().collect();

        let (relays, ips) = if let Some(ref policy) = policy_opt {
            sanitize_transport_addrs_by_policy(policy, &excluded, &raw_relays, &raw_ips)
        } else {
            let clean_ips: Vec<SocketAddr> = raw_ips
                .into_iter()
                .filter(|sa| is_allowed_direct_ip(sa.ip(), &excluded))
                .collect();
            (raw_relays, clean_ips)
        };

        let updated =
            self.inner
                .peer_cache
                .lock()
                .upsert(addr.id, ips, relays, Instant::now());
        if let (Some(mem), Some(ep_addr)) = (mem_lookup_opt, updated) {
            mem.add_endpoint_info(ep_addr);
        }
    }

    /// Returns the currently cached [`EndpointAddr`] for `endpoint_id`, filtered by active `NetworkMode`.
    pub fn cached_peer_addr(&self, endpoint_id: EndpointId) -> Option<EndpointAddr> {
        let raw = self.inner.peer_cache.lock().get(endpoint_id, Instant::now())?;
        let guard = self.inner.state.lock();
        if let Some(st) = guard.as_ref() {
            let ex = st.excluded_ips.read();
            let raw_relays: Vec<RelayUrl> = raw.relay_urls().cloned().collect();
            let raw_ips: Vec<SocketAddr> = raw.ip_addrs().copied().collect();
            let (relays, ips) =
                sanitize_transport_addrs_by_policy(&st.policy, &ex, &raw_relays, &raw_ips);
            let mut parts = Vec::with_capacity(relays.len() + ips.len());
            for r in relays {
                parts.push(TransportAddr::Relay(r));
            }
            for sa in ips {
                parts.push(TransportAddr::Ip(sa));
            }
            if parts.is_empty() {
                None
            } else {
                Some(EndpointAddr::from_parts(endpoint_id, parts))
            }
        } else {
            Some(raw)
        }
    }

    pub fn clear_peer_addr_cache(&self) {
        self.inner.peer_cache.lock().clear();
    }

    fn sync_cache_to_memory_lookup(
        &self,
        memory_lookup: &MemoryLookup,
        policy: &EffectivePolicy,
        excluded: &HashSet<IpAddr>,
    ) {
        let all = self.inner.peer_cache.lock().all_valid(Instant::now());
        for raw in all {
            let raw_relays: Vec<RelayUrl> = raw.relay_urls().cloned().collect();
            let raw_ips: Vec<SocketAddr> = raw.ip_addrs().copied().collect();
            let (relays, ips) =
                sanitize_transport_addrs_by_policy(policy, excluded, &raw_relays, &raw_ips);
            let mut parts = Vec::with_capacity(relays.len() + ips.len());
            for r in relays {
                parts.push(TransportAddr::Relay(r));
            }
            for sa in ips {
                parts.push(TransportAddr::Ip(sa));
            }
            if !parts.is_empty() {
                memory_lookup.add_endpoint_info(EndpointAddr::from_parts(raw.id, parts));
            }
        }
    }

    fn record_verified_connection_addrs(
        &self,
        endpoint_id: EndpointId,
        conn: &Connection,
        seed_relays: &[RelayUrl],
        seed_ips: &[SocketAddr],
    ) {
        let mut verified_ips = Vec::new();
        let mut verified_relays = Vec::new();

        // Selected open path goes first (MRU priority), followed by other open paths, then dial seeds
        for p in conn.paths().iter() {
            if p.is_selected() {
                match p.remote_addr() {
                    TransportAddr::Ip(sa) => verified_ips.push(*sa),
                    TransportAddr::Relay(r) => verified_relays.push(r.clone()),
                    _ => {}
                }
            }
        }
        for p in conn.paths().iter() {
            if !p.is_selected() {
                match p.remote_addr() {
                    TransportAddr::Ip(sa) if !verified_ips.contains(sa) => {
                        verified_ips.push(*sa);
                    }
                    TransportAddr::Relay(r) if !verified_relays.contains(r) => {
                        verified_relays.push(r.clone());
                    }
                    _ => {}
                }
            }
        }
        for sa in seed_ips {
            if !verified_ips.contains(sa) {
                verified_ips.push(*sa);
            }
        }
        for r in seed_relays {
            if !verified_relays.contains(r) {
                verified_relays.push(r.clone());
            }
        }

        let mut parts = Vec::with_capacity(verified_relays.len() + verified_ips.len());
        for r in verified_relays {
            parts.push(TransportAddr::Relay(r));
        }
        for sa in verified_ips {
            parts.push(TransportAddr::Ip(sa));
        }
        if !parts.is_empty() {
            self.cache_peer_addr(EndpointAddr::from_parts(endpoint_id, parts));
        }
    }

    /// Notifies the network engine of an interface/route change or triggers transport self-healing.
    pub async fn notify_network_change(&self) -> Result<RebindReport> {
        self.rebind_with_options(false).await
    }

    /// Re-probes host network interfaces, updates dynamic anti-TUN `AddrFilter`, and either
    /// triggers in-place Iroh `network_change()` (preserving live QUIC multipath sessions) or
    /// hot-recreates the `Endpoint` with the same `SecretKey`/`EndpointId` when a statically
    /// bound physical NIC IP has disappeared or changed.
    pub async fn rebind(&self) -> Result<RebindReport> {
        self.rebind_with_options(false).await
    }

    pub async fn rebind_with_options(&self, force_recreate_endpoint: bool) -> Result<RebindReport> {
        let _guard = self.inner.rebind_lock.lock().await;
        self.rebind_locked(force_recreate_endpoint).await
    }

    /// Runs one deterministic health inspection tick: compares current OS interface topology and
    /// mDNS/Relay health against the last snapshot, executing self-healing `rebind` only if needed.
    pub async fn check_health_once(&self) -> Result<Option<RebindReport>> {
        let _guard = self.inner.rebind_lock.lock().await;
        self.check_health_locked().await
    }

    async fn check_health_locked(&self) -> Result<Option<RebindReport>> {
        let plan = probe_direct_network_plan();
        let new_fp = NetworkTopologyFingerprint::from_plan(&plan);

        let needs_healing = {
            let mut guard = self.inner.state.lock();
            let Some(st) = guard.as_mut() else {
                return Ok(None);
            };
            st.connections.retain(|_, c| c.is_alive());
            // Always keep dynamic excluded IPs fresh
            *st.excluded_ips.write() = plan.excluded_ips.clone();

            let topology_changed = new_fp != st.last_fingerprint;
            let ep_unhealthy = st.endpoint.is_closed()
                || ((st.net_cfg.ipv4_enabled || st.net_cfg.ipv6_enabled)
                    && st.endpoint.bound_sockets().is_empty());
            let mdns_down_while_online = st.policy.lan_discovery_active
                && !st.discovery.is_active()
                && !new_fp.usable_ips.is_empty();
            let relay_expected = st.policy.official_relay_active || st.policy.custom_relay_active;
            let relay_disconnected_while_online = relay_expected
                && !new_fp.usable_ips.is_empty()
                && {
                    let statuses = st.endpoint.home_relay_status().get();
                    !statuses.is_empty() && !statuses.iter().any(|s| s.is_connected())
                };

            topology_changed || ep_unhealthy || mdns_down_while_online || relay_disconnected_while_online
        };

        if needs_healing {
            let report = self.rebind_locked(false).await?;
            Ok(Some(report))
        } else {
            Ok(None)
        }
    }

    async fn rebind_locked(&self, force_recreate_endpoint: bool) -> Result<RebindReport> {
        let net_plan = probe_direct_network_plan();
        let new_fp = NetworkTopologyFingerprint::from_plan(&net_plan);

        let (
            secret_key,
            device_name,
            net_cfg,
            policy,
            excluded_ips,
            current_ep,
            active_conns,
            should_recreate,
            lan_discovery_active,
        ) = {
            let mut guard = self.inner.state.lock();
            let st = guard
                .as_mut()
                .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;

            let _ = apply_process_proxy_policy(st.net_cfg.proxy_mode);
            *st.excluded_ips.write() = net_plan.excluded_ips.clone();
            st.connections.retain(|_, c| c.is_alive());
            let active_conns = st.connections.len();

            let ep_dead = st.endpoint.is_closed()
                || ((st.net_cfg.ipv4_enabled || st.net_cfg.ipv6_enabled)
                    && st.endpoint.bound_sockets().is_empty());

            // If we previously bound to a specific static physical NIC IP (to bypass a proxy TUN),
            // check whether that bound IP vanished or the primary physical NIC switched to another IP!
            let static_bind_stale = st.bind_meta.used_physical_bind
                && ((st.bind_meta.primary_v4.is_some()
                    && st.bind_meta.primary_v4 != new_fp.primary_ipv4)
                    || (st.bind_meta.primary_v6.is_some()
                        && st.bind_meta.primary_v6 != new_fp.primary_ipv6)
                    || st
                        .bind_meta
                        .primary_v4
                        .is_some_and(|ip| !new_fp.usable_ips.contains(&ip))
                    || st
                        .bind_meta
                        .primary_v6
                        .is_some_and(|ip| !new_fp.usable_ips.contains(&ip)));

            let want_physical_now = st.net_cfg.proxy_mode == ProxyMode::Direct
                && net_plan.proxy_tun_detected
                && ((st.net_cfg.ipv4_enabled && net_plan.primary_ipv4.is_some())
                    || (st.net_cfg.ipv6_enabled && net_plan.primary_ipv6.is_some()));

            // When idle (no active sessions), cleanly upgrade/downgrade between wildcard and physical bind if TUN state toggled.
            let idle_bind_mode_shift =
                active_conns == 0 && (want_physical_now != st.bind_meta.used_physical_bind);

            let recreate =
                force_recreate_endpoint || ep_dead || static_bind_stale || idle_bind_mode_shift;

            st.last_fingerprint = new_fp;

            (
                st.secret_key.clone(),
                st.device_name.clone(),
                st.net_cfg.clone(),
                st.policy.clone(),
                Arc::clone(&st.excluded_ips),
                st.endpoint.clone(),
                active_conns,
                recreate,
                st.policy.lan_discovery_active,
            )
        };

        if should_recreate {
            let new_mem_lookup = MemoryLookup::new();
            self.sync_cache_to_memory_lookup(&new_mem_lookup, &policy, &net_plan.excluded_ips);

            let (new_ep, new_meta) = bind_resilient_endpoint(
                &secret_key,
                &net_cfg,
                &policy,
                &net_plan,
                &excluded_ips,
                &new_mem_lookup,
            )
            .await?;

            let new_discovery = if lan_discovery_active {
                match LanDiscoveryHandle::start_on_endpoint(
                    &new_ep,
                    &device_name,
                    DeviceIdentity::current_platform(),
                )
                .await
                {
                    Ok(h) => h,
                    Err(e) => {
                        warn!(error = %e, "mDNS LAN discovery unavailable during endpoint rebind");
                        LanDiscoveryHandle::empty()
                    }
                }
            } else {
                LanDiscoveryHandle::empty()
            };

            let bound_sockets: Vec<String> = new_ep
                .bound_sockets()
                .into_iter()
                .map(|s| s.to_string())
                .collect();
            let bound_label = new_meta.bound_label.clone();

            let old_resources = {
                let mut guard = self.inner.state.lock();
                if let Some(st) = guard.as_mut() {
                    let old_ep = std::mem::replace(&mut st.endpoint, new_ep);
                    let mut old_disc = std::mem::replace(&mut st.discovery, new_discovery);
                    old_disc.shutdown();
                    st.memory_lookup = new_mem_lookup;
                    st.bind_meta = new_meta;
                    let old_conns: Vec<PeerConnection> =
                        st.connections.drain().map(|(_, c)| c).collect();
                    Some((old_ep, old_conns))
                } else {
                    None
                }
            };

            if let Some((old_ep, old_conns)) = old_resources {
                for c in old_conns {
                    c.close(0, b"network_rebind");
                }
                old_ep.close().await;
            }

            info!(
                active_conns_before = active_conns,
                bound_nic = ?bound_label,
                ?bound_sockets,
                "NetworkEngine hot-rebound underlying Iroh Endpoint with identical EndpointId"
            );

            Ok(RebindReport {
                recreated_endpoint: true,
                notified_network_change: false,
                mdns_refreshed: lan_discovery_active,
                bound_physical_nic: bound_label,
                bound_sockets,
            })
        } else {
            current_ep.network_change().await;
            let (bound_label, mdns_refreshed) = {
                let guard = self.inner.state.lock();
                if let Some(st) = guard.as_ref() {
                    if st.policy.lan_discovery_active {
                        st.discovery.notify_network_change();
                    }
                    (
                        st.bind_meta.bound_label.clone(),
                        st.policy.lan_discovery_active,
                    )
                } else {
                    (None, false)
                }
            };
            let bound_sockets: Vec<String> = current_ep
                .bound_sockets()
                .into_iter()
                .map(|s| s.to_string())
                .collect();

            info!(
                active_conns,
                bound_nic = ?bound_label,
                ?bound_sockets,
                "NetworkEngine notified Iroh Endpoint of network change in-place"
            );

            Ok(RebindReport {
                recreated_endpoint: false,
                notified_network_change: true,
                mdns_refreshed,
                bound_physical_nic: bound_label,
                bound_sockets,
            })
        }
    }

    /// Connects to remote endpoint after full TLS 1.3 / QUIC handshake (no business 0-RTT).
    ///
    /// Enriches dial candidates from explicit target hints, LAN mDNS discovery, and the local
    /// recently-verified [`PeerAddrCache`], strictly enforcing `NetworkMode` (`Auto`, `LanOnly`,
    /// `Private`, `DirectOnly`) isolation and falling back across stale cached hints or transient
    /// local interface shifts within the configured connection timeout budget.
    pub async fn connect(&self, target: EndpointConnectTarget) -> Result<PeerConnection> {
        let (ep, timeout_ms, policy, excluded_snapshot, lan_peers, mem_lookup) = {
            let guard = self.inner.state.lock();
            let st = guard
                .as_ref()
                .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
            let ex = st.excluded_ips.read().clone();
            (
                st.endpoint.clone(),
                st.net_cfg.connection_timeout_ms.clamp(2000, 60_000),
                st.policy.clone(),
                ex,
                st.discovery.list(),
                st.memory_lookup.clone(),
            )
        };

        let raw_addr = target.into_endpoint_addr();
        let expected_id = raw_addr.id;
        let expected_id_str = expected_id.to_string();

        // 1. Explicit target addresses + LAN mDNS discovered addresses (fresh authoritative hints)
        let explicit_relays: Vec<RelayUrl> = raw_addr.relay_urls().cloned().collect();
        let mut explicit_ips: Vec<SocketAddr> = raw_addr.ip_addrs().copied().collect();

        if let Some(peer) = lan_peers.iter().find(|p| p.endpoint_id == expected_id_str) {
            let mut merged = 0usize;
            for s in &peer.direct_addrs {
                if let Ok(sa) = s.parse::<SocketAddr>() {
                    if !explicit_ips.contains(&sa) {
                        explicit_ips.push(sa);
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

        let (mut fresh_relays, fresh_ips) = sanitize_transport_addrs_by_policy(
            &policy,
            &excluded_snapshot,
            &explicit_relays,
            &explicit_ips,
        );

        // When a private/custom relay is active (e.g. `NetworkMode::Private` or embedded dedicated channel)
        // and the caller dialed by bare `EndpointId` (unattended / device-book connect without invite hints),
        // seed the configured local custom relay URL(s) so peers sharing the same private relay can connect
        // without relying on public n0 DNS/Pkarr discovery.
        if policy.custom_relay_active && fresh_relays.is_empty() {
            for raw in &policy.active_custom_relays {
                if let Ok(url) = crate::relay::normalize_relay_url(raw) {
                    if !fresh_relays.contains(&url) {
                        fresh_relays.push(url);
                    }
                }
            }
        }

        // 2. Merge local MRU PeerAddrCache hints (resilience against Pkarr/DNS lookup jitter)
        let mut combined_relays = fresh_relays.clone();
        let mut combined_ips = fresh_ips.clone();
        let mut used_cached_hints = false;

        if let Some(cached) = self.inner.peer_cache.lock().get(expected_id, Instant::now()) {
            let c_relays: Vec<RelayUrl> = cached.relay_urls().cloned().collect();
            let c_ips: Vec<SocketAddr> = cached.ip_addrs().copied().collect();
            let (allowed_c_relays, allowed_c_ips) = sanitize_transport_addrs_by_policy(
                &policy,
                &excluded_snapshot,
                &c_relays,
                &c_ips,
            );
            for r in allowed_c_relays {
                if !combined_relays.contains(&r) {
                    combined_relays.push(r);
                    used_cached_hints = true;
                }
            }
            for sa in allowed_c_ips {
                if !combined_ips.contains(&sa) {
                    combined_ips.push(sa);
                    used_cached_hints = true;
                }
            }
        }

        // Strict `LanOnly` isolation guard: if the caller provided explicit addresses (e.g. only
        // public IPs / Relay URLs) and every single one was stripped by `LanOnly` policy while LAN
        // discovery has no LAN address for this peer, fail fast instead of stalling needlessly when
        // mDNS is disabled.
        let caller_supplied_any =
            raw_addr.relay_urls().next().is_some() || raw_addr.ip_addrs().next().is_some();
        if policy.mode == NetworkMode::LanOnly
            && caller_supplied_any
            && combined_ips.is_empty()
            && !policy.lan_discovery_active
        {
            return Err(RdError::Security(
                "LanOnly 模式已拦截非局域网直连地址与中继地址".into(),
            ));
        }

        let build_addr = |relays: &[RelayUrl], ips: &[SocketAddr]| -> EndpointAddr {
            let mut parts = Vec::with_capacity(relays.len() + ips.len());
            for r in relays {
                parts.push(TransportAddr::Relay(r.clone()));
            }
            for sa in ips {
                parts.push(TransportAddr::Ip(*sa));
            }
            EndpointAddr::from_parts(expected_id, parts)
        };

        let primary_addr = build_addr(&combined_relays, &combined_ips);
        let total_budget = Duration::from_millis(timeout_ms);
        let dial_started = Instant::now();

        // When cached hints were mixed in alongside fresh/discovery resolution, reserve time for a
        // clean fallback retry without stale cache entries if the first attempt fails/times out.
        let first_attempt_budget = if used_cached_hints {
            Duration::from_millis(((timeout_ms * 3) / 5).clamp(1200, 8000)).min(total_budget)
        } else {
            total_budget
        };

        let first_res =
            tokio::time::timeout(first_attempt_budget, ep.connect(primary_addr, ALPN)).await;

        let conn: Connection = match first_res {
            Ok(Ok(c)) => c,
            first_failure => {
                let remaining = total_budget.saturating_sub(dial_started.elapsed());
                if remaining >= Duration::from_millis(600) {
                    if used_cached_hints {
                        debug!(
                            endpoint_id = %expected_id_str,
                            "initial dial with cached peer hints did not succeed; evicting stale cache and retrying"
                        );
                        self.inner.peer_cache.lock().remove(&expected_id);
                        let _ = mem_lookup.remove_endpoint_info(expected_id);
                    }
                    // Refresh underlying Iroh sockets/DNS/Relay before fallback attempt
                    let active_ep = self.endpoint().unwrap_or_else(|_| ep.clone());
                    active_ep.network_change().await;

                    let fallback_addr = build_addr(&fresh_relays, &fresh_ips);
                    let rem_after_refresh = total_budget
                        .saturating_sub(dial_started.elapsed())
                        .max(Duration::from_millis(300));
                    tokio::time::timeout(
                        rem_after_refresh,
                        active_ep.connect(fallback_addr, ALPN),
                    )
                    .await
                    .map_err(|_| {
                        RdError::Timeout(format!(
                            "连接远端 {} 超时 ({timeout_ms}ms)",
                            expected_id
                        ))
                    })?
                    .map_err(|e| RdError::Network(format!("建立 QUIC 连接失败: {e}")))?
                } else {
                    match first_failure {
                        Err(_) => {
                            return Err(RdError::Timeout(format!(
                                "连接远端 {} 超时 ({timeout_ms}ms)",
                                expected_id
                            )))
                        }
                        Ok(Err(e)) => {
                            return Err(RdError::Network(format!("建立 QUIC 连接失败: {e}")))
                        }
                        Ok(Ok(_)) => unreachable!(),
                    }
                }
            }
        };

        if conn.remote_id() != expected_id {
            conn.close(10u32.into(), b"endpoint_id_mismatch");
            return Err(RdError::Security(
                "握手后远端 EndpointId 与预期不一致".into(),
            ));
        }
        if conn.alpn() != ALPN {
            conn.close(11u32.into(), b"alpn_mismatch");
            return Err(RdError::Protocol("ALPN 协商不匹配".into()));
        }

        // Persist verified live Direct Addrs + Relay URLs into MRU cache for resilient reconnects
        self.record_verified_connection_addrs(expected_id, &conn, &combined_relays, &combined_ips);

        let peer = PeerConnection::new(conn);
        if let Some(st) = self.inner.state.lock().as_mut() {
            st.connections.retain(|_, c| c.is_alive());
            st.connections.insert(peer.stable_id(), peer.clone());
        }
        Ok(peer)
    }

    /// Accepts the next incoming connection completing full handshake (no business 0-RTT).
    ///
    /// Transparently survives hot `Endpoint` rebinds without surfacing spurious errors to host accept loops.
    pub async fn accept(&self) -> Result<PeerConnection> {
        loop {
            let ep = self.endpoint()?;
            let Some(incoming) = ep.accept().await else {
                // Check whether the engine was hot-rebound to a fresh Endpoint vs actually shut down
                let switched = {
                    let guard = self.inner.state.lock();
                    guard.as_ref().is_some_and(|st| !st.endpoint.is_closed())
                };
                if switched {
                    debug!("NetworkEngine::accept transparently switched to hot-rebound Endpoint");
                    continue;
                }
                return Err(RdError::Network("Endpoint 已关闭，停止接收连接".into()));
            };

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

            let remote_id = conn.remote_id();
            self.record_verified_connection_addrs(remote_id, &conn, &[], &[]);

            let peer = PeerConnection::new(conn);
            if let Some(st) = self.inner.state.lock().as_mut() {
                st.connections.retain(|_, c| c.is_alive());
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
        let guard = self.inner.state.lock();
        let st = guard
            .as_ref()
            .ok_or_else(|| RdError::Network("网络引擎尚未启动".into()))?;
        let mode_label = format!("{:?}", st.net_cfg.mode);
        let lan_peers = st.discovery.list();
        Ok(build_endpoint_diagnostics(
            &st.endpoint,
            &mode_label,
            st.discovery.is_active(),
            lan_peers.len(),
            st.net_cfg.quic.datagram_enabled,
            st.proxy_bypass_active,
            st.bind_meta.bound_label.clone(),
        ))
    }

    pub fn disconnect(&self, conn: &PeerConnection, reason: &str) {
        conn.close(0u32, reason.as_bytes());
        if let Some(st) = self.inner.state.lock().as_mut() {
            st.connections.remove(&conn.stable_id());
        }
    }

    pub async fn shutdown(&self) {
        // Cancel periodic health task before acquiring rebind_lock so there is zero chance of lock contention
        if let Some(st) = self.inner.state.lock().as_ref() {
            st.health_cancel.cancel();
        }
        let _rebind_guard = self.inner.rebind_lock.lock().await;
        self.shutdown_locked().await;
    }

    async fn shutdown_locked(&self) {
        let prev = self.inner.state.lock().take();
        if let Some(mut st) = prev {
            st.health_cancel.cancel();
            if let Some(h) = st.health_task.take() {
                h.abort();
            }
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
    use crate::connection::ConnectionCloseKind;
    use rd_core::CapabilityManifest;
    use rd_platform_windows::network::HostInterfaceInfo;

    #[test]
    fn addr_filter_rejects_proxy_tun_apipa_and_excluded_ips() {
        let mut excluded = HashSet::new();
        excluded.insert(IpAddr::V4(Ipv4Addr::new(172, 30, 192, 1)));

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
    async fn physical_nic_bind_smoothly_falls_back_to_wildcard_when_unroutable_or_offline() {
        let net_cfg = NetworkConfig {
            mode: NetworkMode::LanOnly,
            lan_discovery: false,
            proxy_mode: ProxyMode::Direct,
            ..Default::default()
        };
        let app_cfg = AppConfig {
            network: net_cfg.clone(),
            ..Default::default()
        };
        let policy = app_cfg.effective_policy();
        let excluded = Arc::new(RwLock::new(HashSet::new()));
        let mem = MemoryLookup::new();

        // Case 1: Proxy TUN detected while completely offline (no physical IPv4/IPv6 at startup)
        let offline_plan = DirectNetworkPlan {
            proxy_tun_detected: true,
            proxy_tun_names: vec!["Mihomo".into()],
            ..Default::default()
        };
        let (ep_offline, meta_offline) = bind_resilient_endpoint(
            &SecretKey::generate(),
            &net_cfg,
            &policy,
            &offline_plan,
            &excluded,
            &mem,
        )
        .await
        .expect("offline startup must smoothly fall back to wildcard bind");
        assert!(!meta_offline.used_physical_bind);
        assert!(!ep_offline.bound_sockets().is_empty());
        ep_offline.close().await;

        // Case 2: Stale/non-existent local physical IP in plan (simulating NIC disappearing mid-bind)
        // `203.0.113.250` (TEST-NET-3) is not assigned on the local machine so binding it fails
        // or yields no non-loopback socket, triggering automatic fallback to dual-stack wildcard!
        let stale_nic_plan = DirectNetworkPlan {
            primary_ipv4: Some(HostInterfaceInfo {
                name: "Wi-Fi".into(),
                description: "Stale Wi-Fi".into(),
                ip: IpAddr::V4(Ipv4Addr::new(203, 0, 113, 250)),
                prefix_len: 24,
                if_index: 7,
                has_gateway: true,
                is_physical: true,
                is_proxy_tun: false,
                is_virtual_noise: false,
                metric: 10,
            }),
            proxy_tun_detected: true,
            proxy_tun_names: vec!["Clash".into()],
            ..Default::default()
        };
        let (ep_fallback, meta_fallback) = bind_resilient_endpoint(
            &SecretKey::generate(),
            &net_cfg,
            &policy,
            &stale_nic_plan,
            &excluded,
            &mem,
        )
        .await
        .expect("unassignable physical IP must smoothly fall back to wildcard bind");
        assert!(!meta_fallback.used_physical_bind);
        assert!(!ep_fallback.bound_sockets().is_empty());
        ep_fallback.close().await;
    }

    #[test]
    fn sanitize_policy_enforces_lan_only_direct_only_and_private_relay_isolation() {
        let excluded = HashSet::new();
        let pub_ip: SocketAddr = "8.8.8.8:4433".parse().unwrap();
        let lan_ip: SocketAddr = "192.168.1.20:4433".parse().unwrap();
        let tun_ip: SocketAddr = "198.18.0.10:4433".parse().unwrap();
        let official_relay: RelayUrl = "https://euc1-1.relay.n0.iroh-canary.iroh.link"
            .parse()
            .unwrap();
        let private_relay: RelayUrl = "https://relay.internal.corp".parse().unwrap();

        // 1. LanOnly strips ALL relays and ALL public IPs + TUN IPs
        let mut cfg = AppConfig::default();
        cfg.network.mode = NetworkMode::LanOnly;
        let lan_pol = cfg.effective_policy();
        let (r, ips) = sanitize_transport_addrs_by_policy(
            &lan_pol,
            &excluded,
            &[official_relay.clone(), private_relay.clone()],
            &[pub_ip, lan_ip, tun_ip],
        );
        assert!(r.is_empty());
        assert_eq!(ips, vec![lan_ip]);

        // 2. DirectOnly strips ALL relays, allows LAN + Public direct IPs (never TUN)
        cfg.network.mode = NetworkMode::DirectOnly;
        let dir_pol = cfg.effective_policy();
        let (r, ips) = sanitize_transport_addrs_by_policy(
            &dir_pol,
            &excluded,
            &[official_relay.clone(), private_relay.clone()],
            &[pub_ip, lan_ip, tun_ip],
        );
        assert!(r.is_empty());
        assert_eq!(ips, vec![pub_ip, lan_ip]);

        // 3. Private strips official/untrusted relays, keeps whitelisted custom relay + direct IPs
        cfg.network.mode = NetworkMode::Private;
        cfg.network.relay.custom_enabled = true;
        cfg.network.relay.custom_urls = vec![private_relay.to_string()];
        let priv_pol = cfg.effective_policy();
        let (r, ips) = sanitize_transport_addrs_by_policy(
            &priv_pol,
            &excluded,
            &[official_relay, private_relay.clone()],
            &[pub_ip, lan_ip, tun_ip],
        );
        assert_eq!(r, vec![private_relay]);
        assert_eq!(ips, vec![pub_ip, lan_ip]);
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
        assert!(c_conn.is_alive());
        assert!(c_conn.has_usable_path());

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

    #[tokio::test]
    async fn peer_addr_cache_dials_bare_endpoint_id_survives_hot_rebind_and_reports_close_reason() {
        let host = NetworkEngine::new();
        let client = NetworkEngine::new();

        // Disable both LAN mDNS and official Pkarr/DNS discovery so bare EndpointId dialing
        // MUST rely 100% on the local PeerAddrCache!
        let cfg = NetworkConfig {
            mode: NetworkMode::DirectOnly,
            lan_discovery: false,
            official_discovery: false,
            connection_timeout_ms: 4000,
            ..Default::default()
        };

        let host_ident = host
            .start(
                SecretKey::generate(),
                "ResilientHost".into(),
                CapabilityManifest::default(),
                cfg.clone(),
                SecuritySettings::default(),
            )
            .await
            .unwrap();
        client
            .start(
                SecretKey::generate(),
                "ResilientClient".into(),
                CapabilityManifest::default(),
                cfg,
                SecuritySettings::default(),
            )
            .await
            .unwrap();

        let host_ep_id = EndpointId::from_str(&host_ident.endpoint_id).unwrap();
        let host_addr_1 = host.get_address().unwrap();

        // 1. Initial connect with full EndpointAddr populates client's PeerAddrCache automatically
        let host_for_acc1 = host.clone();
        let acc1 = tokio::spawn(async move { host_for_acc1.accept().await.unwrap() });
        let c_conn_1 = client
            .connect(EndpointConnectTarget::Addr(host_addr_1))
            .await
            .unwrap();
        let h_conn_1 = acc1.await.unwrap();
        assert!(client.cached_peer_addr(host_ep_id).is_some());

        // 2. Verify structured ApplicationClosed detection when host closes with application code 42
        h_conn_1.close(42, b"host_maintenance");
        let close_info = tokio::time::timeout(Duration::from_secs(2), c_conn_1.wait_closed_info())
            .await
            .expect("client must detect peer close promptly");
        assert!(c_conn_1.is_closed());
        assert!(!c_conn_1.is_alive());
        assert_eq!(
            close_info.kind,
            ConnectionCloseKind::ApplicationClosed {
                error_code: 42,
                reason: "host_maintenance".into(),
            }
        );
        assert_eq!(close_info.application_error_code(), Some(42));

        // 3. Reconnect using ONLY bare `EndpointId` (no Direct IP, no Relay, no DNS/Pkarr/mDNS):
        //    must succeed immediately via cached direct address!
        let host_for_acc2 = host.clone();
        let acc2 = tokio::spawn(async move { host_for_acc2.accept().await.unwrap() });
        let c_conn_2 = client
            .connect(EndpointConnectTarget::EndpointId(host_ep_id))
            .await
            .expect("bare EndpointId connect must succeed via PeerAddrCache");
        let h_conn_2 = acc2.await.unwrap();
        assert!(c_conn_2.is_alive());
        // In-place network_change rebind preserves active connection!
        let in_place_report = client.notify_network_change().await.unwrap();
        assert!(in_place_report.notified_network_change);
        assert!(!in_place_report.recreated_endpoint);

        // Verify stream traffic still flows after in-place network_change notification
        let ping_task = tokio::spawn(async move {
            let (_hdr, mut s, mut r) = h_conn_2.accept_bi_with_header().await.unwrap();
            let mut b = [0u8; 2];
            tokio::io::AsyncReadExt::read_exact(&mut r, &mut b)
                .await
                .unwrap();
            assert_eq!(&b, b"ok");
            tokio::io::AsyncWriteExt::write_all(&mut s, b"ak")
                .await
                .unwrap();
            let _ = s.finish();
            h_conn_2
        });
        let (mut s2, mut r2) = c_conn_2
            .open_channel_bi(ChannelId::SessionControl, 1)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut s2, b"ok")
            .await
            .unwrap();
        let mut ack = [0u8; 2];
        tokio::io::AsyncReadExt::read_exact(&mut r2, &mut ack)
            .await
            .unwrap();
        assert_eq!(&ack, b"ak");
        let h_conn_2 = ping_task.await.unwrap();
        host.disconnect(&h_conn_2, "done2");
        client.disconnect(&c_conn_2, "done2");

        // 4. Verify hot Endpoint recreate (`rebind_with_options(true)`) while `host.accept()` is already waiting!
        //    `host.accept()` MUST transparently switch to the new Endpoint with identical EndpointId,
        //    and client (having stale old port in cache + fresh new port in target) MUST connect cleanly!
        let host_for_acc3 = host.clone();
        let acc3 = tokio::spawn(async move { host_for_acc3.accept().await.unwrap() });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let recreate_rep = host.rebind_with_options(true).await.unwrap();
        assert!(recreate_rep.recreated_endpoint);
        assert_eq!(host.get_identity().unwrap().endpoint_id, host_ident.endpoint_id);

        let host_addr_after_rebind = host.get_address().unwrap();
        let c_conn_3 = client
            .connect(EndpointConnectTarget::Addr(host_addr_after_rebind))
            .await
            .expect("connect after host hot-rebind must succeed despite stale port in cache");
        let h_conn_3 = tokio::time::timeout(Duration::from_secs(3), acc3)
            .await
            .expect("host.accept() must transparently survive hot Endpoint rebind")
            .unwrap();
        assert!(c_conn_3.is_alive());
        assert!(h_conn_3.is_alive());

        client.disconnect(&c_conn_3, "bye");
        assert!(c_conn_3.close_info().unwrap().is_locally_closed());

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
