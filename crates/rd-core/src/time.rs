use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static PROCESS_EPOCH: OnceLock<Instant> = OnceLock::new();

/// Returns monotonic microseconds since process start.
pub fn monotonic_us() -> u64 {
    let base = PROCESS_EPOCH.get_or_init(Instant::now);
    base.elapsed().as_micros() as u64
}

/// Returns Unix epoch milliseconds.
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
