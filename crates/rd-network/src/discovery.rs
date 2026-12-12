use iroh::address_lookup::{
    AddrFilter, AddressLookup, EndpointData, Error as AddressLookupError,
    Item as AddressLookupItem, UserData,
};
use iroh::{Endpoint, EndpointId, TransportAddr};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::boxed::BoxStream;
use n0_future::StreamExt;
use parking_lot::RwLock;
use rd_core::{unix_ms, RdError, Result};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const MDNS_INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(500);
const MDNS_MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);
const MDNS_CLEANUP_INTERVAL: Duration = Duration::from_secs(15);
const LAN_PEER_STALE_TTL_MS: u64 = 90_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanPeer {
    pub endpoint_id: String,
    pub device_name: String,
    pub platform: String,
    pub direct_addrs: Vec<String>,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MdnsUserTag {
    n: String,
    p: String,
}

fn sanitize_lan_addrs<'a>(addrs: impl Iterator<Item = &'a SocketAddr>) -> Vec<String> {
    addrs
        .filter(|sa| {
            !rd_platform_windows::network::is_proxy_tun_ip(sa.ip())
                && !rd_platform_windows::network::is_apipa_or_invalid_ip(sa.ip())
        })
        .map(|sa| sa.to_string())
        .collect()
}

fn build_mdns_publish_filter() -> AddrFilter {
    AddrFilter::new(|addrs| {
        let filtered: Vec<TransportAddr> = addrs
            .iter()
            .filter(|a| match a {
                TransportAddr::Ip(sa) => {
                    !rd_platform_windows::network::is_proxy_tun_ip(sa.ip())
                        && !rd_platform_windows::network::is_apipa_or_invalid_ip(sa.ip())
                }
                // Never pollute local LAN mDNS TXT records with external Relay URLs
                TransportAddr::Relay(_) => false,
                _ => false,
            })
            .cloned()
            .collect();
        Cow::Owned(filtered)
    })
}

/// Self-healing `AddressLookup` proxy mounted once on an [`Endpoint`].
///
/// Allows the background supervisor to tear down and rebuild the underlying
/// [`MdnsAddressLookup`] UDP multicast sockets across NIC disconnects, offline startups,
/// or interface switches without leaking stale lookup services inside the `Endpoint`.
#[derive(Debug, Clone)]
struct ResilientMdnsLookup {
    inner: Arc<RwLock<Option<MdnsAddressLookup>>>,
    latest_published: Arc<RwLock<Option<EndpointData>>>,
    filter: AddrFilter,
}

impl ResilientMdnsLookup {
    fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(None)),
            latest_published: Arc::new(RwLock::new(None)),
            filter: build_mdns_publish_filter(),
        }
    }

    fn swap_instance(&self, next: Option<MdnsAddressLookup>) {
        let cached = self.latest_published.read().clone();
        if let (Some(ref mdns), Some(ref data)) = (&next, &cached) {
            mdns.publish(data);
        }
        *self.inner.write() = next;
    }
}

impl AddressLookup for ResilientMdnsLookup {
    fn publish(&self, data: &EndpointData) {
        let filtered = data.apply_filter(&self.filter).into_owned();
        *self.latest_published.write() = Some(filtered.clone());
        if let Some(mdns) = self.inner.read().clone() {
            mdns.publish(&filtered);
        }
    }

    fn resolve(
        &self,
        endpoint_id: EndpointId,
    ) -> Option<BoxStream<std::result::Result<AddressLookupItem, AddressLookupError>>> {
        let mdns = self.inner.read().clone()?;
        mdns.resolve(endpoint_id)
    }
}

fn compute_next_backoff(current: Duration) -> Duration {
    (current.saturating_mul(2)).clamp(MDNS_INITIAL_RETRY_BACKOFF, MDNS_MAX_RETRY_BACKOFF)
}

fn prune_stale_peers(peers: &RwLock<HashMap<String, LanPeer>>, now_ms: u64, ttl_ms: u64) -> usize {
    let mut guard = peers.write();
    let before = guard.len();
    guard.retain(|_, p| now_ms.saturating_sub(p.last_seen_ms) <= ttl_ms);
    before.saturating_sub(guard.len())
}

pub struct LanDiscoveryHandle {
    peers: Arc<RwLock<HashMap<String, LanPeer>>>,
    active: Arc<AtomicBool>,
    restart_count: Arc<AtomicU64>,
    refresh_notify: Arc<Notify>,
    proxy: Option<ResilientMdnsLookup>,
    task: Option<JoinHandle<()>>,
}

impl LanDiscoveryHandle {
    pub fn empty() -> Self {
        Self {
            peers: Arc::new(RwLock::new(HashMap::new())),
            active: Arc::new(AtomicBool::new(false)),
            restart_count: Arc::new(AtomicU64::new(0)),
            refresh_notify: Arc::new(Notify::new()),
            proxy: None,
            task: None,
        }
    }

    pub async fn start_on_endpoint(
        endpoint: &Endpoint,
        device_name: &str,
        platform: &str,
    ) -> Result<Self> {
        let tag = serde_json::to_string(&MdnsUserTag {
            n: device_name.chars().take(48).collect(),
            p: platform.chars().take(16).collect(),
        })
        .unwrap_or_default();
        if let Ok(ud) = tag.parse::<UserData>() {
            endpoint.set_user_data_for_address_lookup(Some(ud));
        }

        let lookup_services = endpoint
            .address_lookup()
            .map_err(|e| RdError::Network(format!("挂载 mDNS 到 Endpoint 失败: {e}")))?;

        let proxy = ResilientMdnsLookup::new();
        lookup_services.add(proxy.clone());

        let peers = Arc::new(RwLock::new(HashMap::new()));
        let active = Arc::new(AtomicBool::new(false));
        let restart_count = Arc::new(AtomicU64::new(0));
        let refresh_notify = Arc::new(Notify::new());

        let peers_bg = Arc::clone(&peers);
        let active_bg = Arc::clone(&active);
        let restart_bg = Arc::clone(&restart_count);
        let notify_bg = Arc::clone(&refresh_notify);
        let proxy_bg = proxy.clone();
        let ep_bg = endpoint.clone();
        let ep_id = endpoint.id();
        let local_id = ep_id.to_string();

        // Try initial synchronous build so `is_active()` reflects immediate availability when online,
        // while still succeeding and self-healing in the background if started offline!
        let mut initial_mdns = match MdnsAddressLookup::builder()
            .addr_filter(build_mdns_publish_filter())
            .build(ep_id)
        {
            Ok(mdns) => {
                proxy.swap_instance(Some(mdns.clone()));
                active.store(true, Ordering::Release);
                Some(mdns)
            }
            Err(e) => {
                warn!(
                    error = %e,
                    "initial mDNS socket bind failed (possibly offline); supervisor will retry automatically"
                );
                None
            }
        };

        let task = tokio::spawn(async move {
            let mut backoff = MDNS_INITIAL_RETRY_BACKOFF;
            let mut cleanup_tick = tokio::time::interval(MDNS_CLEANUP_INTERVAL);
            cleanup_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                if ep_bg.is_closed() {
                    break;
                }

                let mdns = match initial_mdns.take() {
                    Some(m) => {
                        backoff = MDNS_INITIAL_RETRY_BACKOFF;
                        m
                    }
                    None => match MdnsAddressLookup::builder()
                        .addr_filter(build_mdns_publish_filter())
                        .build(ep_id)
                    {
                        Ok(m) => {
                            proxy_bg.swap_instance(Some(m.clone()));
                            active_bg.store(true, Ordering::Release);
                            let seq = restart_bg.fetch_add(1, Ordering::Relaxed) + 1;
                            backoff = MDNS_INITIAL_RETRY_BACKOFF;
                            info!(restarts = seq, "mDNS LAN discovery recovered and rebound");
                            m
                        }
                        Err(e) => {
                            proxy_bg.swap_instance(None);
                            active_bg.store(false, Ordering::Release);
                            debug!(
                                error = %e,
                                retry_in_ms = backoff.as_millis() as u64,
                                "mDNS rebuild failed; backing off"
                            );
                            tokio::select! {
                                _ = ep_bg.closed() => break,
                                _ = notify_bg.notified() => {
                                    backoff = MDNS_INITIAL_RETRY_BACKOFF;
                                    continue;
                                }
                                _ = tokio::time::sleep(backoff) => {
                                    backoff = compute_next_backoff(backoff);
                                    continue;
                                }
                            }
                        }
                    },
                };

                let mut events = mdns.subscribe().await;
                let mut stream_failed = false;

                loop {
                    tokio::select! {
                        _ = ep_bg.closed() => {
                            proxy_bg.swap_instance(None);
                            active_bg.store(false, Ordering::Release);
                            return;
                        }
                        _ = notify_bg.notified() => {
                            debug!("mDNS received network change notification; rebuilding multicast sockets");
                            proxy_bg.swap_instance(None);
                            active_bg.store(false, Ordering::Release);
                            prune_stale_peers(&peers_bg, unix_ms(), LAN_PEER_STALE_TTL_MS);
                            break;
                        }
                        _ = cleanup_tick.tick() => {
                            prune_stale_peers(&peers_bg, unix_ms(), LAN_PEER_STALE_TTL_MS);
                        }
                        ev = events.next() => {
                            match ev {
                                Some(DiscoveryEvent::Discovered { endpoint_info, .. }) => {
                                    let id = endpoint_info.endpoint_id.to_string();
                                    if id == local_id {
                                        continue;
                                    }
                                    let (name, plat) = endpoint_info
                                        .user_data()
                                        .and_then(|u| serde_json::from_str::<MdnsUserTag>(u.as_ref()).ok())
                                        .map(|t| (t.n, t.p))
                                        .unwrap_or_else(|| {
                                            (
                                                format!("Peer-{}", &id[..8.min(id.len())]),
                                                "unknown".into(),
                                            )
                                        });
                                    let addrs = sanitize_lan_addrs(endpoint_info.ip_addrs());
                                    if addrs.is_empty() {
                                        continue;
                                    }
                                    peers_bg.write().insert(
                                        id.clone(),
                                        LanPeer {
                                            endpoint_id: id,
                                            device_name: name,
                                            platform: plat,
                                            direct_addrs: addrs,
                                            last_seen_ms: unix_ms(),
                                        },
                                    );
                                }
                                Some(DiscoveryEvent::Expired { endpoint_id }) => {
                                    peers_bg.write().remove(&endpoint_id.to_string());
                                }
                                Some(other) => {
                                    debug!(?other, "mDNS discovery event");
                                }
                                None => {
                                    warn!(
                                        retry_in_ms = backoff.as_millis() as u64,
                                        "mDNS discovery event stream ended unexpectedly; scheduling auto-recovery"
                                    );
                                    proxy_bg.swap_instance(None);
                                    active_bg.store(false, Ordering::Release);
                                    stream_failed = true;
                                    break;
                                }
                            }
                        }
                    }
                }

                if stream_failed {
                    tokio::select! {
                        _ = ep_bg.closed() => break,
                        _ = notify_bg.notified() => {
                            backoff = MDNS_INITIAL_RETRY_BACKOFF;
                        }
                        _ = tokio::time::sleep(backoff) => {
                            backoff = compute_next_backoff(backoff);
                        }
                    }
                }
            }

            proxy_bg.swap_instance(None);
            active_bg.store(false, Ordering::Release);
        });

        Ok(Self {
            peers,
            active,
            restart_count,
            refresh_notify,
            proxy: Some(proxy),
            task: Some(task),
        })
    }

    pub fn list(&self) -> Vec<LanPeer> {
        let now_ms = unix_ms();
        prune_stale_peers(&self.peers, now_ms, LAN_PEER_STALE_TTL_MS);
        self.peers.read().values().cloned().collect()
    }

    /// True if the mDNS multicast discovery supervisor currently holds a live bound instance.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Number of times the mDNS supervisor has rebuilt its multicast socket after network changes or errors.
    pub fn recovery_count(&self) -> u64 {
        self.restart_count.load(Ordering::Relaxed)
    }

    /// Triggers an immediate mDNS socket rebind & address re-announcement (e.g. after NIC switch).
    pub fn notify_network_change(&self) {
        self.refresh_notify.notify_one();
    }

    pub fn shutdown(&mut self) {
        if let Some(p) = self.proxy.take() {
            p.swap_instance(None);
        }
        self.active.store(false, Ordering::Release);
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.peers.write().clear();
    }
}

impl Drop for LanDiscoveryHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_backoff_and_peer_sanitization_behave_deterministically() {
        let b1 = compute_next_backoff(MDNS_INITIAL_RETRY_BACKOFF);
        assert_eq!(b1, Duration::from_secs(1));
        let b2 = compute_next_backoff(b1);
        assert_eq!(b2, Duration::from_secs(2));
        let b3 = compute_next_backoff(b2);
        assert_eq!(b3, Duration::from_secs(4));
        let b4 = compute_next_backoff(b3);
        assert_eq!(b4, MDNS_MAX_RETRY_BACKOFF);

        let raw: Vec<SocketAddr> = vec![
            "198.18.0.1:4433".parse().unwrap(),
            "169.254.10.20:4433".parse().unwrap(),
            "192.168.1.50:4433".parse().unwrap(),
        ];
        let clean = sanitize_lan_addrs(raw.iter());
        assert_eq!(clean, vec!["192.168.1.50:4433".to_string()]);

        let map = RwLock::new(HashMap::new());
        map.write().insert(
            "stale".into(),
            LanPeer {
                endpoint_id: "stale".into(),
                device_name: "Old".into(),
                platform: "windows".into(),
                direct_addrs: clean.clone(),
                last_seen_ms: 1_000,
            },
        );
        map.write().insert(
            "fresh".into(),
            LanPeer {
                endpoint_id: "fresh".into(),
                device_name: "New".into(),
                platform: "windows".into(),
                direct_addrs: clean,
                last_seen_ms: 95_000,
            },
        );
        assert_eq!(prune_stale_peers(&map, 100_000, LAN_PEER_STALE_TTL_MS), 1);
        assert!(map.read().contains_key("fresh"));
        assert!(!map.read().contains_key("stale"));
    }
}
