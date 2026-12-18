//! Reconnect timing shared by the Codex sampling and compaction paths.

use rand::Rng;
use std::time::Duration;

/// Pinned Codex uses a 200ms exponential backoff (factor 2) and jitter in [0.9, 1.1).
pub fn retry_delay(attempt: u64) -> Duration {
    let exponent = attempt.saturating_sub(1).min(63);
    let base = 200u64.saturating_mul(1u64 << exponent);
    let jitter = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((base as f64 * jitter) as u64)
}

/// Check cancellation before each sleep slice and once after the final slice.
pub fn wait_for_retry<E>(delay: Duration, mut check: impl FnMut() -> Result<(), E>) -> Result<(), E> {
    let mut remaining = delay;
    let slice = Duration::from_millis(20);
    while !remaining.is_zero() {
        check()?;
        let current = remaining.min(slice);
        std::thread::sleep(current);
        remaining = remaining.saturating_sub(current);
    }
    check()
}
