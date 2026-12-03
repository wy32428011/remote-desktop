use futures_util::StreamExt;
use iroh::endpoint::{Connection, PathEvent};
use iroh::{Endpoint, TransportAddr, Watcher};
use rd_telemetry::PathKind;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenPathEntry {
    pub path_id: String,
    pub is_selected: bool,
    pub path_kind: PathKind,
    pub remote_addr: String,
    pub rtt_ms: f32,
    pub lost_packets: u64,
    pub sent_packets: u64,
    pub sent_bytes: u64,
    pub current_mtu: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PathSnapshot {
    pub active_path_kind: PathKind,
    pub selected_remote_addr: String,
    pub selected_relay_url: Option<String>,
    pub selected_rtt_ms: Option<f32>,
    pub packet_loss_rate: f32,
    pub relay_traffic_ratio: f32,
    pub max_datagram_size: Option<usize>,
    pub datagram_send_buffer_space: usize,
    pub open_paths: Vec<OpenPathEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkDiagnostics {
    pub mode: String,
    pub endpoint_id: String,
    pub bound_sockets: Vec<String>,
    pub direct_addresses: Vec<String>,
    pub home_relay_url: Option<String>,
    pub home_relay_connected: bool,
    pub ipv4_available: bool,
    pub ipv6_available: bool,
    pub proxy_suspected: bool,
    pub mdns_active: bool,
    pub lan_peers_count: usize,
}

pub fn classify_transport_addr(addr: &TransportAddr) -> PathKind {
    match addr {
        TransportAddr::Relay(_) => PathKind::Relay,
        TransportAddr::Ip(sa) => match sa.ip() {
            IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_private() || v4.is_link_local() {
                    PathKind::LanDirect
                } else {
                    PathKind::Ipv4Direct
                }
            }
            IpAddr::V6(v6) => {
                if v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local() {
                    PathKind::LanDirect
                } else {
                    PathKind::Ipv6Direct
                }
            }
        },
        _ => PathKind::Unknown,
    }
}

pub fn collect_path_snapshot(conn: &Connection) -> PathSnapshot {
    let paths = conn.paths();
    let mut entries = Vec::with_capacity(paths.len());
    let mut active_kind = PathKind::Unknown;
    let mut selected_remote = String::new();
    let mut selected_relay = None;
    let mut selected_rtt = None;
    let mut total_sent_bytes = 0u64;
    let mut relay_sent_bytes = 0u64;
    let mut total_sent_pkts = 0u64;
    let mut total_lost_pkts = 0u64;

    for p in paths.iter() {
        let stats = p.stats();
        let kind = classify_transport_addr(p.remote_addr());
        let remote_str = p.remote_addr().to_string();
        let rtt_ms = stats.rtt.as_secs_f32() * 1000.0;
        let is_sel = p.is_selected();

        total_sent_bytes = total_sent_bytes.saturating_add(stats.sent_bytes);
        if kind == PathKind::Relay {
            relay_sent_bytes = relay_sent_bytes.saturating_add(stats.sent_bytes);
        }
        total_sent_pkts = total_sent_pkts.saturating_add(stats.sent_packets);
        total_lost_pkts = total_lost_pkts.saturating_add(stats.lost_packets);

        if is_sel {
            active_kind = kind;
            selected_remote = remote_str.clone();
            selected_rtt = Some(rtt_ms);
            if let TransportAddr::Relay(url) = p.remote_addr() {
                selected_relay = Some(url.to_string());
            }
        }

        entries.push(OpenPathEntry {
            path_id: format!("{:?}", p.id()),
            is_selected: is_sel,
            path_kind: kind,
            remote_addr: remote_str,
            rtt_ms,
            lost_packets: stats.lost_packets,
            sent_packets: stats.sent_packets,
            sent_bytes: stats.sent_bytes,
            current_mtu: stats.current_mtu,
        });
    }

    let loss_rate = if total_sent_pkts > 0 {
        (total_lost_pkts as f32 / total_sent_pkts as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let relay_ratio = if total_sent_bytes > 0 {
        (relay_sent_bytes as f32 / total_sent_bytes as f32).clamp(0.0, 1.0)
    } else if active_kind == PathKind::Relay {
        1.0
    } else {
        0.0
    };

    PathSnapshot {
        active_path_kind: active_kind,
        selected_remote_addr: selected_remote,
        selected_relay_url: selected_relay,
        selected_rtt_ms: selected_rtt,
        packet_loss_rate: loss_rate,
        relay_traffic_ratio: relay_ratio,
        max_datagram_size: conn.max_datagram_size(),
        datagram_send_buffer_space: conn.datagram_send_buffer_space(),
        open_paths: entries,
    }
}

pub struct PathWatcherHandle {
    rx: watch::Receiver<PathSnapshot>,
    task: JoinHandle<()>,
}

impl PathWatcherHandle {
    pub fn watch(conn: Connection) -> Self {
        let initial = collect_path_snapshot(&conn);
        let (tx, rx) = watch::channel(initial);

        let task = tokio::spawn(async move {
            let mut events = conn.path_events();
            let mut poll_tick = tokio::time::interval(std::time::Duration::from_millis(250));
            loop {
                tokio::select! {
                    ev = events.next() => {
                        match ev {
                            Some(PathEvent::Lagged { missed, .. }) => {
                                warn!(missed, "path_events lagged; resyncing from Connection::paths()");
                                let snap = collect_path_snapshot(&conn);
                                if tx.send(snap).is_err() {
                                    break;
                                }
                            }
                            Some(PathEvent::Selected { .. } | PathEvent::Opened { .. } | PathEvent::Closed { .. }) => {
                                let snap = collect_path_snapshot(&conn);
                                debug!(kind = ?snap.active_path_kind, addr = %snap.selected_remote_addr, "path state updated");
                                if tx.send(snap).is_err() {
                                    break;
                                }
                            }
                            Some(_) => {
                                let snap = collect_path_snapshot(&conn);
                                if tx.send(snap).is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = poll_tick.tick() => {
                        let snap = collect_path_snapshot(&conn);
                        if tx.send(snap).is_err() {
                            break;
                        }
                    }
                    _ = conn.closed() => break,
                }
            }
        });

        Self { rx, task }
    }

    pub fn receiver(&self) -> watch::Receiver<PathSnapshot> {
        self.rx.clone()
    }

    pub fn latest(&self) -> PathSnapshot {
        self.rx.borrow().clone()
    }
}

impl Drop for PathWatcherHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn detect_proxy_env_or_tun() -> bool {
    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        if std::env::var(var)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            let lower = iface.name.to_ascii_lowercase();
            if ["mihomo", "clash", "sing-box", "tun2socks", "nekobox"]
                .iter()
                .any(|kw| lower.contains(kw))
            {
                return true;
            }
        }
    }
    false
}

pub fn build_endpoint_diagnostics(
    endpoint: &Endpoint,
    mode_label: &str,
    mdns_active: bool,
    lan_peers_count: usize,
) -> NetworkDiagnostics {
    let ep_addr = endpoint.addr();
    let direct_addresses: Vec<String> = ep_addr.ip_addrs().map(|a| a.to_string()).collect();
    let bound_sockets: Vec<String> = endpoint
        .bound_sockets()
        .into_iter()
        .map(|s| s.to_string())
        .collect();

    let relay_statuses = endpoint.home_relay_status().get();
    let (home_relay_url, home_relay_connected) = match relay_statuses.first() {
        Some(st) => (Some(st.url().to_string()), st.is_connected()),
        None => (ep_addr.relay_urls().next().map(|u| u.to_string()), false),
    };

    let mut ipv4_available = false;
    let mut ipv6_available = false;
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            match iface.ip() {
                IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => {
                    ipv4_available = true;
                }
                IpAddr::V6(v6) if !v6.is_loopback() && !v6.is_unicast_link_local() => {
                    ipv6_available = true;
                }
                _ => {}
            }
        }
    }

    NetworkDiagnostics {
        mode: mode_label.to_string(),
        endpoint_id: endpoint.id().to_string(),
        bound_sockets,
        direct_addresses,
        home_relay_url,
        home_relay_connected,
        ipv4_available,
        ipv6_available,
        proxy_suspected: detect_proxy_env_or_tun(),
        mdns_active,
        lan_peers_count,
    }
}
