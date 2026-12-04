use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::snapshot::{PathKind, TelemetrySnapshot};

/// Sliding window for minimum QUIC RTT baseline tracking (45s: immune to sustained bufferbloat drift).
pub const RTT_BASELINE_WINDOW: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PercentileSummary {
    pub count: usize,
    pub p50: f32,
    pub p95: f32,
    pub p99: f32,
    pub min: f32,
    pub max: f32,
}

#[derive(Debug, Clone)]
pub struct LatencyWindow {
    cap: usize,
    samples: VecDeque<f32>,
}

impl LatencyWindow {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(16),
            samples: VecDeque::with_capacity(cap.max(16)),
        }
    }

    pub fn push(&mut self, value_ms: f32) {
        if !value_ms.is_finite() || value_ms < 0.0 {
            return;
        }
        if self.samples.len() >= self.cap {
            self.samples.pop_front();
        }
        self.samples.push_back(value_ms);
    }

    pub fn latest(&self) -> Option<f32> {
        self.samples.back().copied()
    }

    pub fn summary(&self) -> Option<PercentileSummary> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<f32> = self.samples.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let idx = |q: f32| -> usize {
            ((q * (n.saturating_sub(1)) as f32).round() as usize).min(n - 1)
        };
        Some(PercentileSummary {
            count: n,
            p50: sorted[idx(0.50)],
            p95: sorted[idx(0.95)],
            p99: sorted[idx(0.99)],
            min: sorted[0],
            max: sorted[n - 1],
        })
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

pub struct TelemetryHub {
    snapshot: RwLock<TelemetrySnapshot>,
    rtt_win: RwLock<LatencyWindow>,
    rtt_min_win: RwLock<VecDeque<(Instant, f32)>>,
    app_rtt_win: RwLock<LatencyWindow>,
    encode_win: RwLock<LatencyWindow>,
    decode_win: RwLock<LatencyWindow>,
    render_win: RwLock<LatencyWindow>,
}

impl Default for TelemetryHub {
    fn default() -> Self {
        Self::new(500)
    }
}

impl TelemetryHub {
    pub fn new(sample_window_ms: u64) -> Self {
        let snap = TelemetrySnapshot {
            sample_window_ms: sample_window_ms.max(100),
            ..Default::default()
        };
        Self {
            snapshot: RwLock::new(snap),
            rtt_win: RwLock::new(LatencyWindow::new(240)),
            rtt_min_win: RwLock::new(VecDeque::with_capacity(256)),
            app_rtt_win: RwLock::new(LatencyWindow::new(120)),
            encode_win: RwLock::new(LatencyWindow::new(240)),
            decode_win: RwLock::new(LatencyWindow::new(240)),
            render_win: RwLock::new(LatencyWindow::new(240)),
        }
    }

    pub fn reset_session(&self) {
        self.rtt_win.write().clear();
        self.rtt_min_win.write().clear();
        self.app_rtt_win.write().clear();
        self.encode_win.write().clear();
        self.decode_win.write().clear();
        self.render_win.write().clear();
        let win = self.snapshot.read().sample_window_ms;
        let fresh = TelemetrySnapshot {
            sample_window_ms: win,
            ..Default::default()
        };
        *self.snapshot.write() = fresh;
    }

    /// Records a transport-layer QUIC RTT sample at an explicit instant (deterministic for tests).
    /// Updates `rtt_baseline_ms` as the sliding 45-second minimum RTT (`min_rtt`) so sustained
    /// bufferbloat cannot pull the baseline upward and blind congestion detection.
    pub fn record_rtt_ms_at(&self, rtt_ms: f32, now: Instant) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        let summary = {
            let mut win = self.rtt_win.write();
            win.push(rtt_ms);
            win.summary()
        };
        let min_rtt = {
            let mut mwin = self.rtt_min_win.write();
            while mwin
                .front()
                .is_some_and(|(ts, _)| now.saturating_duration_since(*ts) > RTT_BASELINE_WINDOW)
            {
                mwin.pop_front();
            }
            mwin.push_back((now, rtt_ms));
            mwin.iter().map(|(_, v)| *v).reduce(f32::min)
        };
        let mut snap = self.snapshot.write();
        snap.rtt_ms = Some(rtt_ms);
        snap.rtt_p95_ms = summary.map(|s| s.p95);
        snap.rtt_baseline_ms = min_rtt;
        snap.recompute_annotations();
    }

    pub fn record_rtt_ms(&self, rtt_ms: f32) {
        self.record_rtt_ms_at(rtt_ms, Instant::now());
    }

    /// Records application-level Ping/Pong RTT separately without polluting transport `rtt_baseline_ms`.
    pub fn record_app_rtt_ms(&self, rtt_ms: f32) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        self.app_rtt_win.write().push(rtt_ms);
        let mut snap = self.snapshot.write();
        snap.app_rtt_ms = Some(rtt_ms);
    }

    pub fn record_encode_ms(&self, encode_ms: f32) {
        let mut win = self.encode_win.write();
        win.push(encode_ms);
        let summary = win.summary();
        let mut snap = self.snapshot.write();
        snap.encode_ms = Some(encode_ms);
        snap.encode_p95_ms = summary.map(|s| s.p95);
        snap.recompute_annotations();
    }

    pub fn record_decode_ms(&self, decode_ms: f32, render_ms: f32) {
        let dec_p95 = {
            let mut win = self.decode_win.write();
            win.push(decode_ms);
            win.summary().map(|s| s.p95)
        };
        {
            let mut rwin = self.render_win.write();
            rwin.push(render_ms);
        }
        let mut snap = self.snapshot.write();
        snap.decode_ms = Some(decode_ms);
        snap.decode_p95_ms = dec_p95;
        snap.render_ms = Some(render_ms);
        snap.recompute_annotations();
    }

    pub fn update_with<F: FnOnce(&mut TelemetrySnapshot)>(&self, f: F) {
        let mut snap = self.snapshot.write();
        f(&mut snap);
        snap.recompute_annotations();
    }

    pub fn tick_history(&self) {
        let mut snap = self.snapshot.write();
        snap.push_history_point(120);
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        self.snapshot.read().clone()
    }

    pub fn set_path(&self, kind: PathKind, remote_addr: String, relay_url: Option<String>) {
        let mut snap = self.snapshot.write();
        let path_switched =
            snap.path_kind != PathKind::Unknown && kind != PathKind::Unknown && snap.path_kind != kind;
        snap.path_kind = kind;
        snap.path_label = kind.label().to_string();
        snap.selected_remote_addr = remote_addr;
        snap.relay_url = relay_url;
        if path_switched {
            // Reset min_rtt window on path transitions (e.g. Direct <-> Relay) so baseline reflects the new path.
            self.rtt_min_win.write().clear();
            snap.rtt_baseline_ms = None;
        }
    }

    pub fn percentiles(&self) -> (Option<PercentileSummary>, Option<PercentileSummary>, Option<PercentileSummary>) {
        (
            self.rtt_win.read().summary(),
            self.encode_win.read().summary(),
            self.decode_win.read().summary(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_percentiles_and_missing_annotations() {
        let mut win = LatencyWindow::new(100);
        for v in 1..=100 {
            win.push(v as f32);
        }
        let s = win.summary().unwrap();
        assert_eq!(s.count, 100);
        assert!((s.p50 - 50.0).abs() <= 1.5);
        assert!((s.p95 - 95.0).abs() <= 1.5);

        let hub = TelemetryHub::new(500);
        hub.record_rtt_ms(8.4);
        hub.record_encode_ms(3.6);
        let snap = hub.snapshot();
        assert!(snap.missing_fields.contains(&"decode_ms".to_string()));
        assert!(snap.estimated_pipeline_latency_ms.is_none());

        hub.record_decode_ms(2.2, 1.5);
        let full = hub.snapshot();
        assert!(full.missing_fields.is_empty());
        assert!(full.estimated_pipeline_latency_ms.unwrap() > 10.0);
    }

    #[test]
    fn sliding_window_min_rtt_resists_bufferbloat_and_isolates_app_rtt() {
        let hub = TelemetryHub::new(500);
        let t0 = Instant::now();
        hub.set_path(PathKind::Ipv4Direct, "1.2.3.4:4433".into(), None);

        // Clean baseline 25ms
        hub.record_rtt_ms_at(25.0, t0);
        assert_eq!(hub.snapshot().rtt_baseline_ms, Some(25.0));

        // Sustained 200ms bufferbloat for 30 seconds: baseline MUST stay pinned at 25ms
        for sec in 1..=30 {
            hub.record_rtt_ms_at(200.0, t0 + Duration::from_secs(sec));
        }
        let bloated = hub.snapshot();
        assert_eq!(bloated.rtt_ms, Some(200.0));
        assert_eq!(bloated.rtt_baseline_ms, Some(25.0));

        // HoL-blocked app Pong RTT must NOT overwrite transport RTT or baseline
        hub.record_app_rtt_ms(950.0);
        let after_app = hub.snapshot();
        assert_eq!(after_app.app_rtt_ms, Some(950.0));
        assert_eq!(after_app.rtt_ms, Some(200.0));
        assert_eq!(after_app.rtt_baseline_ms, Some(25.0));

        // After >45s window expires, new steady RTT becomes the baseline
        hub.record_rtt_ms_at(60.0, t0 + Duration::from_secs(50));
        assert_eq!(hub.snapshot().rtt_baseline_ms, Some(60.0));

        // Path switch Direct -> Relay resets min_rtt baseline so Relay gets its own baseline
        hub.set_path(PathKind::Relay, "relay://node".into(), Some("https://relay".into()));
        assert_eq!(hub.snapshot().rtt_baseline_ms, None);
        hub.record_rtt_ms_at(85.0, t0 + Duration::from_secs(51));
        assert_eq!(hub.snapshot().rtt_baseline_ms, Some(85.0));
    }
}
