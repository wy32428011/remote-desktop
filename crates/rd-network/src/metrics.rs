use futures_util::StreamExt;
use iroh::endpoint::{Connection, PathEvent};
use iroh::{Endpoint, TransportAddr, Watcher};
use rd_telemetry::PathKind;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// Sliding window for selected-path loss / TX throughput / congestion-event delta calculation.
pub const PATH_METRICS_WINDOW: Duration = Duration::from_secs(2);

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
    #[serde(default)]
    pub cwnd_bytes: u64,
    #[serde(default)]
    pub bandwidth_estimate_kbps: Option<u32>,
    #[serde(default)]
    pub congestion_events: u64,
    #[serde(default)]
    pub sent_plpmtud_probes: u64,
    #[serde(default)]
    pub lost_plpmtud_probes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PathSnapshot {
    pub active_path_kind: PathKind,
    pub selected_remote_addr: String,
    pub selected_relay_url: Option<String>,
    pub selected_rtt_ms: Option<f32>,
    /// Selected-path packet loss rate excluding PLPMTUD probes (windowed delta when produced by `PathWatcherHandle`).
    pub packet_loss_rate: f32,
    pub relay_traffic_ratio: f32,
    pub max_datagram_size: Option<usize>,
    pub datagram_send_buffer_space: usize,
    pub open_paths: Vec<OpenPathEntry>,
    /// Explicitly named windowed selected-path packet loss rate excluding PLPMTUD probes.
    #[serde(default)]
    pub window_packet_loss_rate: f32,
    /// Current QUIC congestion window (bytes) of the selected path.
    #[serde(default)]
    pub cwnd_bytes: u64,
    /// Sustainable path bandwidth estimate (kbps) from QUIC CC or congestion-calibrated `cwnd / rtt`.
    #[serde(default)]
    pub bandwidth_estimate_kbps: Option<u32>,
    /// Number of QUIC congestion events on the selected path within the sliding window.
    #[serde(default)]
    pub congestion_events_delta: u64,
    /// Observed TX rate (kbps) on the selected path within the sliding window.
    #[serde(default)]
    pub tx_kbps: f32,
    /// Selected path identifier string for delta correlation.
    #[serde(default)]
    pub selected_path_id: Option<String>,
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
    pub datagram_enabled: bool,
    pub proxy_suspected: bool,
    pub proxy_bypass_active: bool,
    pub bound_physical_nic: Option<String>,
    pub proxy_tun_names: Vec<String>,
    pub mdns_active: bool,
    pub lan_peers_count: usize,
}

#[derive(Debug, Clone)]
pub struct SelectedPathSample {
    pub path_id: String,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub sent_plpmtud_probes: u64,
    pub lost_plpmtud_probes: u64,
    pub sent_bytes: u64,
    pub congestion_events: u64,
    pub cwnd_bytes: u64,
    pub rtt_ms: f32,
    pub raw_bandwidth_estimate_bps: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WindowedPathDeltas {
    pub window_packet_loss_rate: f32,
    pub tx_kbps: f32,
    pub congestion_events_delta: u64,
    pub bandwidth_estimate_kbps: Option<u32>,
}

/// Computes sliding-window delta loss rate (excluding PLPMTUD probes), TX throughput,
/// congestion-event deltas, and bandwidth estimate strictly for the currently selected path.
#[derive(Debug, Clone)]
pub struct SelectedPathWindowTracker {
    window: Duration,
    active_path_id: Option<String>,
    samples: VecDeque<(Instant, SelectedPathSample)>,
}

impl Default for SelectedPathWindowTracker {
    fn default() -> Self {
        Self::new(PATH_METRICS_WINDOW)
    }
}

impl SelectedPathWindowTracker {
    pub fn new(window: Duration) -> Self {
        Self {
            window: window.max(Duration::from_millis(250)),
            active_path_id: None,
            samples: VecDeque::with_capacity(32),
        }
    }

    pub fn derive_bandwidth_estimate_kbps(sample: &SelectedPathSample) -> Option<u32> {
        if let Some(bps) = sample.raw_bandwidth_estimate_bps {
            if bps > 0 {
                return Some(((bps / 1000) as u32).clamp(1, 1_000_000));
            }
        }
        // `noq-proto` Cubic/NewReno leave `bandwidth_estimate == None`.
        // Once at least one congestion event has occurred, `cwnd` reflects the bottleneck BDP,
        // so `cwnd_bytes * 8 / rtt_ms` (in kbps) gives a calibrated upper bound.
        if sample.congestion_events > 0
            && sample.cwnd_bytes > 0
            && sample.rtt_ms.is_finite()
            && sample.rtt_ms > 0.0
        {
            let rtt = sample.rtt_ms.max(1.0) as f64;
            let kbps = ((sample.cwnd_bytes as f64 * 8.0) / rtt).round();
            if kbps.is_finite() && kbps >= 1.0 {
                return Some((kbps as u64).min(1_000_000) as u32);
            }
        }
        None
    }

    pub fn push(&mut self, now: Instant, sample: SelectedPathSample) -> WindowedPathDeltas {
        if self.active_path_id.as_deref() != Some(sample.path_id.as_str()) {
            self.active_path_id = Some(sample.path_id.clone());
            self.samples.clear();
        }
        while self
            .samples
            .front()
            .is_some_and(|(ts, _)| now.saturating_duration_since(*ts) > self.window)
        {
            self.samples.pop_front();
        }

        let bw_est = Self::derive_bandwidth_estimate_kbps(&sample);
        let deltas = if let Some((old_ts, old)) = self.samples.front() {
            let cur_sent = sample.sent_packets.saturating_sub(sample.sent_plpmtud_probes);
            let old_sent = old.sent_packets.saturating_sub(old.sent_plpmtud_probes);
            let cur_lost = sample.lost_packets.saturating_sub(sample.lost_plpmtud_probes);
            let old_lost = old.lost_packets.saturating_sub(old.lost_plpmtud_probes);

            let d_sent = cur_sent.saturating_sub(old_sent);
            let d_lost = cur_lost.saturating_sub(old_lost);
            let loss_rate = if d_sent > 0 {
                (d_lost as f32 / d_sent as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };

            let d_bytes = sample.sent_bytes.saturating_sub(old.sent_bytes);
            let dt = now.saturating_duration_since(*old_ts).as_secs_f64();
            let tx_kbps = if dt >= 0.05 {
                ((d_bytes as f64 * 8.0) / dt / 1000.0) as f32
            } else {
                0.0
            };

            let d_cong = sample
                .congestion_events
                .saturating_sub(old.congestion_events);

            WindowedPathDeltas {
                window_packet_loss_rate: loss_rate,
                tx_kbps,
                congestion_events_delta: d_cong,
                bandwidth_estimate_kbps: bw_est,
            }
        } else {
            WindowedPathDeltas {
                window_packet_loss_rate: 0.0,
                tx_kbps: 0.0,
                congestion_events_delta: 0,
                bandwidth_estimate_kbps: bw_est,
            }
        };

        self.samples.push_back((now, sample));
        deltas
    }
}

pub fn classify_transport_addr(addr: &TransportAddr) -> PathKind {
    match addr {
        TransportAddr::Relay(_) => PathKind::Relay,
        TransportAddr::Ip(sa) => {
            if rd_platform_windows::network::is_proxy_tun_ip(sa.ip()) {
                return PathKind::Unknown;
            }
            match sa.ip() {
                IpAddr::V4(v4) => {
                    if v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() {
                        PathKind::Unknown
                    } else if v4.is_loopback() || v4.is_private() {
                        PathKind::LanDirect
                    } else {
                        PathKind::Ipv4Direct
                    }
                }
                IpAddr::V6(v6) => {
                    if v6.is_unspecified() || v6.is_multicast() {
                        PathKind::Unknown
                    } else if v6.is_loopback()
                        || v6.is_unique_local()
                        || v6.is_unicast_link_local()
                    {
                        PathKind::LanDirect
                    } else {
                        PathKind::Ipv6Direct
                    }
                }
            }
        }
        _ => PathKind::Unknown,
    }
}

fn collect_path_snapshot_inner(
    conn: &Connection,
    tracker: Option<&mut SelectedPathWindowTracker>,
    now: Instant,
) -> PathSnapshot {
    let paths = conn.paths();
    let mut entries = Vec::with_capacity(paths.len());
    let mut active_kind = PathKind::Unknown;
    let mut selected_remote = String::new();
    let mut selected_relay = None;
    let mut selected_rtt = None;
    let mut total_sent_bytes = 0u64;
    let mut relay_sent_bytes = 0u64;
    let mut selected_sample: Option<SelectedPathSample> = None;

    for p in paths.iter() {
        let stats = p.stats();
        let kind = classify_transport_addr(p.remote_addr());
        let remote_str = p.remote_addr().to_string();
        let path_id_str = format!("{:?}", p.id());
        let rtt_ms = stats.rtt.as_secs_f32() * 1000.0;
        let is_sel = p.is_selected();

        total_sent_bytes = total_sent_bytes.saturating_add(stats.sent_bytes);
        if kind == PathKind::Relay {
            relay_sent_bytes = relay_sent_bytes.saturating_add(stats.sent_bytes);
        }

        let sample = SelectedPathSample {
            path_id: path_id_str.clone(),
            sent_packets: stats.sent_packets,
            lost_packets: stats.lost_packets,
            sent_plpmtud_probes: stats.sent_plpmtud_probes,
            lost_plpmtud_probes: stats.lost_plpmtud_probes,
            sent_bytes: stats.sent_bytes,
            congestion_events: stats.congestion_events,
            cwnd_bytes: stats.cwnd,
            rtt_ms,
            raw_bandwidth_estimate_bps: stats.bandwidth_estimate,
        };
        let entry_bw = SelectedPathWindowTracker::derive_bandwidth_estimate_kbps(&sample);

        if is_sel {
            active_kind = kind;
            selected_remote = remote_str.clone();
            selected_rtt = Some(rtt_ms);
            if let TransportAddr::Relay(url) = p.remote_addr() {
                selected_relay = Some(url.to_string());
            }
            selected_sample = Some(sample);
        }

        entries.push(OpenPathEntry {
            path_id: path_id_str,
            is_selected: is_sel,
            path_kind: kind,
            remote_addr: remote_str,
            rtt_ms,
            lost_packets: stats.lost_packets,
            sent_packets: stats.sent_packets,
            sent_bytes: stats.sent_bytes,
            current_mtu: stats.current_mtu,
            cwnd_bytes: stats.cwnd,
            bandwidth_estimate_kbps: entry_bw,
            congestion_events: stats.congestion_events,
            sent_plpmtud_probes: stats.sent_plpmtud_probes,
            lost_plpmtud_probes: stats.lost_plpmtud_probes,
        });
    }

    let (loss_rate, tx_kbps, congestion_events_delta, bw_est, cwnd_bytes, selected_path_id) =
        if let Some(sel) = selected_sample {
            let cwnd = sel.cwnd_bytes;
            let pid = Some(sel.path_id.clone());
            if let Some(tr) = tracker {
                let d = tr.push(now, sel);
                (
                    d.window_packet_loss_rate,
                    d.tx_kbps,
                    d.congestion_events_delta,
                    d.bandwidth_estimate_kbps,
                    cwnd,
                    pid,
                )
            } else {
                // One-shot snapshot without tracker: still strictly selected-path only & excludes PLPMTUD probes.
                let non_probe_sent = sel.sent_packets.saturating_sub(sel.sent_plpmtud_probes);
                let non_probe_lost = sel.lost_packets.saturating_sub(sel.lost_plpmtud_probes);
                let lr = if non_probe_sent > 0 {
                    (non_probe_lost as f32 / non_probe_sent as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let bw = SelectedPathWindowTracker::derive_bandwidth_estimate_kbps(&sel);
                (lr, 0.0, 0, bw, cwnd, pid)
            }
        } else {
            (0.0, 0.0, 0, None, 0, None)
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
        window_packet_loss_rate: loss_rate,
        cwnd_bytes,
        bandwidth_estimate_kbps: bw_est,
        congestion_events_delta,
        tx_kbps,
        selected_path_id,
    }
}

pub fn collect_path_snapshot(conn: &Connection) -> PathSnapshot {
    collect_path_snapshot_inner(conn, None, Instant::now())
}

pub struct PathWatcherHandle {
    rx: watch::Receiver<PathSnapshot>,
    task: JoinHandle<()>,
}

impl PathWatcherHandle {
    pub fn watch(conn: Connection) -> Self {
        let mut tracker = SelectedPathWindowTracker::default();
        let initial = collect_path_snapshot_inner(&conn, Some(&mut tracker), Instant::now());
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
                                let snap = collect_path_snapshot_inner(&conn, Some(&mut tracker), Instant::now());
                                if tx.send(snap).is_err() {
                                    break;
                                }
                            }
                            Some(PathEvent::Selected { .. } | PathEvent::Opened { .. } | PathEvent::Closed { .. }) => {
                                let snap = collect_path_snapshot_inner(&conn, Some(&mut tracker), Instant::now());
                                debug!(kind = ?snap.active_path_kind, addr = %snap.selected_remote_addr, "path state updated");
                                if tx.send(snap).is_err() {
                                    break;
                                }
                            }
                            Some(_) => {
                                let snap = collect_path_snapshot_inner(&conn, Some(&mut tracker), Instant::now());
                                if tx.send(snap).is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = poll_tick.tick() => {
                        let snap = collect_path_snapshot_inner(&conn, Some(&mut tracker), Instant::now());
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
    if crate::proxy::original_env_proxy_detected()
        || rd_platform_windows::network::detect_env_proxy()
    {
        return true;
    }
    let plan = rd_platform_windows::network::probe_direct_network_plan();
    if plan.proxy_tun_detected {
        return true;
    }
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if rd_platform_windows::network::is_proxy_tun_ip(iface.ip())
                || rd_platform_windows::network::is_proxy_tun_name(&iface.name, "")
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
    datagram_enabled: bool,
    proxy_bypass_active: bool,
    bound_physical_nic: Option<String>,
) -> NetworkDiagnostics {
    let ep_addr = endpoint.addr();
    let direct_addresses: Vec<String> = ep_addr
        .ip_addrs()
        .filter(|sa| !rd_platform_windows::network::is_proxy_tun_ip(sa.ip()))
        .map(|a| a.to_string())
        .collect();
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

    let plan = rd_platform_windows::network::probe_direct_network_plan();
    let mut ipv4_available = plan.primary_ipv4.is_some();
    let mut ipv6_available = plan.primary_ipv6.is_some();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if rd_platform_windows::network::is_proxy_tun_ip(iface.ip()) {
                continue;
            }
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

    let proxy_suspected = plan.proxy_tun_detected
        || crate::proxy::original_env_proxy_detected()
        || rd_platform_windows::network::detect_env_proxy();

    NetworkDiagnostics {
        mode: mode_label.to_string(),
        endpoint_id: endpoint.id().to_string(),
        bound_sockets,
        direct_addresses,
        home_relay_url,
        home_relay_connected,
        ipv4_available,
        ipv6_available,
        datagram_enabled,
        proxy_suspected,
        proxy_bypass_active,
        bound_physical_nic,
        proxy_tun_names: plan.proxy_tun_names,
        mdns_active,
        lan_peers_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn mk_sample(
        path_id: &str,
        sent: u64,
        lost: u64,
        sent_probes: u64,
        lost_probes: u64,
        bytes: u64,
        cong: u64,
        cwnd: u64,
        rtt_ms: f32,
    ) -> SelectedPathSample {
        SelectedPathSample {
            path_id: path_id.into(),
            sent_packets: sent,
            lost_packets: lost,
            sent_plpmtud_probes: sent_probes,
            lost_plpmtud_probes: lost_probes,
            sent_bytes: bytes,
            congestion_events: cong,
            cwnd_bytes: cwnd,
            rtt_ms,
            raw_bandwidth_estimate_bps: None,
        }
    }

    #[test]
    fn windowed_tracker_excludes_plpmtud_probes_detects_late_burst_and_resets_on_path_switch() {
        let mut tracker = SelectedPathWindowTracker::new(Duration::from_secs(2));
        let t0 = Instant::now();

        // Initial clean traffic with 50,000 packets and 4 expected PLPMTUD probe drops:
        // non-probe loss must be 0.0!
        let _ = tracker.push(
            t0,
            mk_sample("p0", 50_004, 4, 4, 4, 50_000_000, 0, 14_720, 40.0),
        );
        let d1 = tracker.push(
            t0 + Duration::from_secs(1),
            mk_sample("p0", 50_106, 6, 6, 6, 50_100_000, 0, 14_720, 40.0),
        );
        assert_eq!(d1.window_packet_loss_rate, 0.0);
        assert!(d1.tx_kbps > 700.0 && d1.tx_kbps < 900.0);
        // No congestion events yet -> do not fabricate false cwnd-based cap during slow-start
        assert_eq!(d1.bandwidth_estimate_kbps, None);

        // Sudden late-session 30% packet loss burst (30 of 100 real packets lost) + 3 congestion events:
        // Lifetime loss would be ~0.06% (blind!), but windowed delta MUST immediately report ~30%!
        let d2 = tracker.push(
            t0 + Duration::from_secs(3),
            mk_sample("p0", 50_206, 36, 6, 6, 50_125_000, 3, 3_000, 100.0),
        );
        // Window pruned t0 sample (3s > 2s), comparing against t0+1s -> 30/100 = 0.30!
        assert!(
            (d2.window_packet_loss_rate - 0.30).abs() < 0.01,
            "expected ~0.30 windowed loss, got {}",
            d2.window_packet_loss_rate
        );
        assert_eq!(d2.congestion_events_delta, 3);
        // Calibrated cwnd estimate: 3000B * 8 / 100ms = 240 kbps
        assert_eq!(d2.bandwidth_estimate_kbps, Some(240));

        // After recovery (>2s later), loss returns to 0.0 immediately instead of sticking forever
        let _ = tracker.push(
            t0 + Duration::from_secs(6),
            mk_sample("p0", 50_306, 36, 6, 6, 50_200_000, 3, 12_000, 40.0),
        );
        let d3 = tracker.push(
            t0 + Duration::from_secs(7),
            mk_sample("p0", 50_406, 36, 6, 6, 50_300_000, 3, 12_000, 40.0),
        );
        assert_eq!(d3.window_packet_loss_rate, 0.0);
        assert_eq!(d3.congestion_events_delta, 0);

        // Switching selected path resets window cleanly
        let d4 = tracker.push(
            t0 + Duration::from_secs(8),
            mk_sample("p1_relay", 10, 0, 0, 0, 10_000, 0, 14_720, 90.0),
        );
        assert_eq!(d4.window_packet_loss_rate, 0.0);
        assert_eq!(d4.congestion_events_delta, 0);
    }
}
