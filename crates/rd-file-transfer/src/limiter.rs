use parking_lot::Mutex;
use rd_core::{RdError, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Minimum non-zero transfer rate (1 KiB/s ≈ 8 kbps) so narrow links (100–300 kbps)
/// are never forced up to a high floor when file transfer is throttled.
pub const MIN_NONZERO_BYTES_PER_SEC: u64 = 1024;

/// Default pause window when realtime input/control activity signals background traffic to yield.
pub const DEFAULT_REALTIME_YIELD_DURATION: Duration = Duration::from_millis(250);

/// Dynamic chunk sizes tuned to avoid multi-second wire serialization bursts on low-bandwidth links.
pub const FILE_CHUNK_SIZE_LOW_BW: usize = 4 * 1024;
pub const FILE_CHUNK_SIZE_MID_BW: usize = 16 * 1024;
pub const FILE_CHUNK_SIZE_HIGH_BW: usize = 64 * 1024;

/// Selects a network-friendly single-write chunk size based on the current file-transfer budget.
/// - `<= 512 kbps` -> `4 KiB` (~320 ms at 100 kbps instead of 5.2 s for 64 KiB)
/// - `<= 2048 kbps` -> `16 KiB`
/// - `> 2048 kbps` (or unlimited) -> `64 KiB`
pub fn dynamic_chunk_size_for_kbps(budget_kbps: u32) -> usize {
    if budget_kbps <= 512 {
        FILE_CHUNK_SIZE_LOW_BW
    } else if budget_kbps <= 2_048 {
        FILE_CHUNK_SIZE_MID_BW
    } else {
        FILE_CHUNK_SIZE_HIGH_BW
    }
}

/// Dynamic file transfer rate limiter driven by `rd-qos` bandwidth budget and realtime activity.
/// When real-time video/input experiences congestion or active input bursts, budget can drop to `0`
/// (paused), shrink smoothly down to 1 KiB/s, or yield immediately via `notify_realtime_activity`.
pub struct TransferRateLimiter {
    /// Allowed throughput in bytes/sec; `u64::MAX` = unlimited, `0` = temporarily paused.
    budget_bytes_per_sec: AtomicU64,
    /// Explicit pause flag independent of numeric budget so unpausing restores the prior budget.
    paused: AtomicBool,
    /// Whether QoS adaptive throttling is enabled (`cfg.file_transfer.adaptive_limit`).
    adaptive_enabled: AtomicBool,
    /// Deadline until which file transfer yields to active realtime input/control traffic.
    realtime_yield_until: Mutex<Option<Instant>>,
    next_slot: Mutex<Instant>,
}

impl Default for TransferRateLimiter {
    fn default() -> Self {
        Self::new(8 * 1000) // 8 Mbps default
    }
}

impl TransferRateLimiter {
    pub fn new(initial_kbps: u32) -> Self {
        let bps = Self::kbps_to_bps(initial_kbps);
        Self {
            budget_bytes_per_sec: AtomicU64::new(bps),
            paused: AtomicBool::new(false),
            adaptive_enabled: AtomicBool::new(true),
            realtime_yield_until: Mutex::new(None),
            next_slot: Mutex::new(Instant::now()),
        }
    }

    fn kbps_to_bps(kbps: u32) -> u64 {
        if kbps == 0 {
            0
        } else {
            ((kbps as u64) * 1000 / 8).max(MIN_NONZERO_BYTES_PER_SEC)
        }
    }

    /// Sets allowed rate in kbps (`0` pauses transfer; non-zero allows fine-grained rates down to ~8 kbps / 1 KiB/s).
    pub fn set_budget_kbps(&self, kbps: u32) {
        self.budget_bytes_per_sec
            .store(Self::kbps_to_bps(kbps), Ordering::Relaxed);
    }

    /// Sets allowed rate directly in bytes/sec (`0` pauses; `u64::MAX` unlimited; non-zero floored at 1 KiB/s).
    pub fn set_budget_bytes_per_sec(&self, bps: u64) {
        let clamped = if bps == 0 || bps == u64::MAX {
            bps
        } else {
            bps.max(MIN_NONZERO_BYTES_PER_SEC)
        };
        self.budget_bytes_per_sec.store(clamped, Ordering::Relaxed);
    }

    /// Applies a QoS/ABR-driven budget only when `adaptive_enabled` is true.
    pub fn apply_qos_budget_kbps(&self, kbps: u32) {
        if self.adaptive_enabled.load(Ordering::Relaxed) {
            self.set_budget_kbps(kbps);
        }
    }

    pub fn set_adaptive_enabled(&self, enabled: bool) {
        self.adaptive_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_adaptive_enabled(&self) -> bool {
        self.adaptive_enabled.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
            || self.budget_bytes_per_sec.load(Ordering::Relaxed) == 0
    }

    pub fn set_unlimited(&self) {
        self.budget_bytes_per_sec
            .store(u64::MAX, Ordering::Relaxed);
    }

    /// Signals that realtime input/control traffic is active so file transfer yields immediately
    /// for `DEFAULT_REALTIME_YIELD_DURATION`.
    pub fn notify_realtime_activity(&self) {
        self.notify_realtime_activity_for(DEFAULT_REALTIME_YIELD_DURATION);
    }

    /// Signals realtime activity with an explicit yield duration (monotonic: never shortens an active window).
    pub fn notify_realtime_activity_for(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let deadline = Instant::now() + duration;
        let mut guard = self.realtime_yield_until.lock();
        if guard.is_none_or(|prev| deadline > prev) {
            *guard = Some(deadline);
        }
    }

    pub fn clear_realtime_yield(&self) {
        *self.realtime_yield_until.lock() = None;
    }

    pub fn is_yielding_to_realtime(&self) -> bool {
        let mut guard = self.realtime_yield_until.lock();
        match *guard {
            Some(until) if until > Instant::now() => true,
            Some(_) => {
                *guard = None;
                false
            }
            None => false,
        }
    }

    fn realtime_yield_remaining(&self) -> Option<Duration> {
        let mut guard = self.realtime_yield_until.lock();
        match *guard {
            Some(until) => {
                let now = Instant::now();
                if until > now {
                    Some(until.saturating_duration_since(now))
                } else {
                    *guard = None;
                    None
                }
            }
            None => None,
        }
    }

    pub fn budget_bytes_per_sec(&self) -> u64 {
        self.budget_bytes_per_sec.load(Ordering::Relaxed)
    }

    pub fn budget_kbps(&self) -> u32 {
        let bps = self.budget_bytes_per_sec.load(Ordering::Relaxed);
        if bps == u64::MAX {
            u32::MAX
        } else {
            ((bps * 8) / 1000) as u32
        }
    }

    /// Recommended single-write chunk size for the current budget.
    pub fn recommended_chunk_size(&self) -> usize {
        if self.paused.load(Ordering::Relaxed) || self.is_yielding_to_realtime() {
            return FILE_CHUNK_SIZE_LOW_BW;
        }
        dynamic_chunk_size_for_kbps(self.budget_kbps())
    }

    pub async fn wait_for_chunk(&self, chunk_bytes: usize, cancel: &AtomicBool) -> Result<()> {
        let mut yielded = false;
        let bps = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(RdError::Cancelled("文件传输已取消".into()));
            }
            if let Some(rem) = self.realtime_yield_remaining() {
                yielded = true;
                tokio::time::sleep(rem.min(Duration::from_millis(25))).await;
                continue;
            }
            if self.paused.load(Ordering::Relaxed) {
                yielded = true;
                tokio::time::sleep(Duration::from_millis(30)).await;
                continue;
            }
            let b = self.budget_bytes_per_sec.load(Ordering::Relaxed);
            if b == u64::MAX {
                if yielded {
                    *self.next_slot.lock() = Instant::now();
                }
                return Ok(());
            }
            if b > 0 {
                break b;
            }
            // Yield to real-time video/input during network congestion
            yielded = true;
            tokio::time::sleep(Duration::from_millis(30)).await;
        };

        let delay_ns = (chunk_bytes as u128 * 1_000_000_000u128) / (bps as u128);
        let step = Duration::from_nanos(delay_ns.min(10_000_000_000) as u64);
        let wait_until = {
            let mut next = self.next_slot.lock();
            let now = Instant::now();
            let scheduled = if yielded || *next <= now { now } else { *next };
            *next = scheduled + step;
            scheduled
        };

        while wait_until > Instant::now() {
            if cancel.load(Ordering::Relaxed) {
                return Err(RdError::Cancelled("文件传输已取消".into()));
            }
            if let Some(rem) = self.realtime_yield_remaining() {
                tokio::time::sleep(rem.min(Duration::from_millis(25))).await;
                continue;
            }
            if self.paused.load(Ordering::Relaxed)
                || self.budget_bytes_per_sec.load(Ordering::Relaxed) == 0
            {
                tokio::time::sleep(Duration::from_millis(30)).await;
                continue;
            }
            let rem = wait_until.saturating_duration_since(Instant::now());
            tokio::time::sleep(rem.min(Duration::from_millis(30))).await;
        }

        // Re-verify pause/yield once right before releasing the chunk onto the wire.
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(RdError::Cancelled("文件传输已取消".into()));
            }
            if let Some(rem) = self.realtime_yield_remaining() {
                tokio::time::sleep(rem.min(Duration::from_millis(25))).await;
                continue;
            }
            if self.paused.load(Ordering::Relaxed)
                || self.budget_bytes_per_sec.load(Ordering::Relaxed) == 0
            {
                tokio::time::sleep(Duration::from_millis(30)).await;
                continue;
            }
            break;
        }
        Ok(())
    }
}
