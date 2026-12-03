use iroh::address_lookup::UserData;
use iroh::Endpoint;
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use parking_lot::RwLock;
use rd_core::{unix_ms, RdError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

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

pub struct LanDiscoveryHandle {
    peers: Arc<RwLock<HashMap<String, LanPeer>>>,
    task: Option<JoinHandle<()>>,
}

impl LanDiscoveryHandle {
    pub fn empty() -> Self {
        Self {
            peers: Arc::new(RwLock::new(HashMap::new())),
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

        let mdns = MdnsAddressLookup::builder()
            .build(endpoint.id())
            .map_err(|e| RdError::Network(format!("初始化 mDNS 发现失败: {e}")))?;

        let lookup_services = endpoint
            .address_lookup()
            .map_err(|e| RdError::Network(format!("挂载 mDNS 到 Endpoint 失败: {e}")))?;
        lookup_services.add(mdns.clone());

        let peers = Arc::new(RwLock::new(HashMap::new()));
        let peers_bg = peers.clone();
        let local_id = endpoint.id().to_string();

        let task = tokio::spawn(async move {
            let mut events = mdns.subscribe().await;
            while let Some(ev) = events.next().await {
                match ev {
                    DiscoveryEvent::Discovered { endpoint_info, .. } => {
                        let id = endpoint_info.endpoint_id.to_string();
                        if id == local_id {
                            continue;
                        }
                        let (name, plat) = endpoint_info
                            .user_data()
                            .and_then(|u| serde_json::from_str::<MdnsUserTag>(u.as_ref()).ok())
                            .map(|t| (t.n, t.p))
                            .unwrap_or_else(|| (format!("Peer-{}", &id[..8.min(id.len())]), "unknown".into()));
                        let addrs: Vec<String> = endpoint_info
                            .ip_addrs()
                            .filter(|sa: &&SocketAddr| {
                                !rd_platform_windows::network::is_proxy_tun_ip(sa.ip())
                                    && !rd_platform_windows::network::is_apipa_or_invalid_ip(sa.ip())
                            })
                            .map(|sa: &SocketAddr| sa.to_string())
                            .collect();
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
                    DiscoveryEvent::Expired { endpoint_id } => {
                        peers_bg.write().remove(&endpoint_id.to_string());
                    }
                    other => {
                        debug!(?other, "mDNS discovery event");
                    }
                }
            }
            warn!("mDNS discovery event stream ended");
        });

        Ok(Self {
            peers,
            task: Some(task),
        })
    }

    pub fn list(&self) -> Vec<LanPeer> {
        self.peers.read().values().cloned().collect()
    }

    pub fn shutdown(&mut self) {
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
