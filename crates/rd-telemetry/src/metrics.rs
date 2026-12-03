use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

use crate::snapshot::{PathKind, TelemetrySnapshot};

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
            encode_win: RwLock::new(LatencyWindow::new(240)),
            decode_win: RwLock::new(LatencyWindow::new(240)),
            render_win: RwLock::new(LatencyWindow::new(240)),
        }
    }

    pub fn reset_session(&self) {
        self.rtt_win.write().clear();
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

    pub fn record_rtt_ms(&self, rtt_ms: f32) {
        let mut win = self.rtt_win.write();
        win.push(rtt_ms);
        let summary = win.summary();
        let mut snap = self.snapshot.write();
        snap.rtt_ms = Some(rtt_ms);
        snap.rtt_p95_ms = summary.map(|s| s.p95);
        snap.rtt_baseline_ms = Some(match snap.rtt_baseline_ms {
            Some(prev) => prev.min(rtt_ms) * 0.9 + rtt_ms * 0.1,
            None => rtt_ms,
        });
        snap.recompute_annotations();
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
        snap.path_kind = kind;
        snap.path_label = kind.label().to_string();
        snap.selected_remote_addr = remote_addr;
        snap.relay_url = relay_url;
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
}
