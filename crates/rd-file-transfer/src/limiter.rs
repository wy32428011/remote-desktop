use parking_lot::Mutex;
use rd_core::{RdError, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Dynamic file transfer rate limiter driven by `rd-qos` bandwidth budget.
/// When real-time video/input experiences congestion, budget can drop to `0` (paused)
/// or shrink cleanly to keep interactive latency low.
pub struct TransferRateLimiter {
    /// Allowed throughput in bytes/sec; `u64::MAX` = unlimited, `0` = temporarily paused.
    budget_bytes_per_sec: AtomicU64,
    next_slot: Mutex<Instant>,
}

impl Default for TransferRateLimiter {
    fn default() -> Self {
        Self::new(8 * 1000) // 8 Mbps default
    }
}

impl TransferRateLimiter {
    pub fn new(initial_kbps: u32) -> Self {
        let bps = if initial_kbps == 0 {
            0
        } else {
            (initial_kbps as u64) * 1000 / 8
        };
        Self {
            budget_bytes_per_sec: AtomicU64::new(bps),
            next_slot: Mutex::new(Instant::now()),
        }
    }

    pub fn set_budget_kbps(&self, kbps: u32) {
        let bps = if kbps == 0 {
            0
        } else {
            ((kbps as u64) * 1000 / 8).max(16 * 1024)
        };
        self.budget_bytes_per_sec.store(bps, Ordering::Relaxed);
    }

    pub fn set_unlimited(&self) {
        self.budget_bytes_per_sec
            .store(u64::MAX, Ordering::Relaxed);
    }

    pub fn budget_kbps(&self) -> u32 {
        let bps = self.budget_bytes_per_sec.load(Ordering::Relaxed);
        if bps == u64::MAX {
            u32::MAX
        } else {
            ((bps * 8) / 1000) as u32
        }
    }

    pub async fn wait_for_chunk(&self, chunk_bytes: usize, cancel: &AtomicBool) -> Result<()> {
        let bps = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(RdError::Cancelled("文件传输已取消".into()));
            }
            let b = self.budget_bytes_per_sec.load(Ordering::Relaxed);
            if b == u64::MAX {
                return Ok(());
            }
            if b > 0 {
                break b;
            }
            // Yield to real-time video/input during network congestion
            tokio::time::sleep(Duration::from_millis(40)).await;
        };

        let delay_ns = (chunk_bytes as u128 * 1_000_000_000u128) / (bps as u128);
        let step = Duration::from_nanos(delay_ns.min(2_000_000_000) as u64);
        let wait_until = {
            let mut next = self.next_slot.lock();
            let now = Instant::now();
            let scheduled = if *next > now { *next } else { now };
            *next = scheduled + step;
            scheduled
        };

        while wait_until > Instant::now() {
            if cancel.load(Ordering::Relaxed) {
                return Err(RdError::Cancelled("文件传输已取消".into()));
            }
            let rem = wait_until.saturating_duration_since(Instant::now());
            tokio::time::sleep(rem.min(Duration::from_millis(40))).await;
        }
        Ok(())
    }
}
