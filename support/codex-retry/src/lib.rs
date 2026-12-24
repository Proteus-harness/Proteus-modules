//! Reconnect timing shared by the Codex sampling and compaction paths.

use rand::Rng;
use std::time::{Duration, Instant};

/// Local fallback starts at 200 ms with a factor of two and ±10% jitter.
/// Cap pathological retry waits at one minute, still with jitter. Explicit
/// server retry-after delays do not pass through this function.
pub fn retry_delay(attempt: u64) -> Duration {
    let exponent = attempt.saturating_sub(1).min(63);
    let base = 200u64.saturating_mul(1u64 << exponent);
    const LOCAL_MAX_MS: u64 = 60_000;
    let (base, jitter) = if base >= LOCAL_MAX_MS {
        (LOCAL_MAX_MS, 0.9..1.0)
    } else {
        (base, 0.9..1.1)
    };
    let jitter = rand::rng().random_range(jitter);
    Duration::from_millis((base as f64 * jitter) as u64)
}

/// Check cancellation before each sleep slice and once after the final slice.
pub fn wait_for_retry<E>(
    delay: Duration,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    let started = Instant::now();
    let mut remaining = delay;
    let slice = Duration::from_millis(20);
    while !remaining.is_zero() {
        check()?;
        // Host probes and scheduler delays also consume the requested backoff.
        let current = delay.saturating_sub(started.elapsed()).min(slice);
        if current.is_zero() {
            break;
        }
        std::thread::sleep(current);
        remaining = delay.saturating_sub(started.elapsed());
    }
    check()
}

#[test]
fn high_configured_retry_count_does_not_lead_to_unusable_local_backoff() {
    for _ in 0..8 {
        assert!((180..220).contains(&retry_delay(1).as_millis()));
        assert!((2880..3520).contains(&retry_delay(5).as_millis()));
        assert!(retry_delay(100) <= Duration::from_secs(60));
        assert!(retry_delay(100) >= Duration::from_secs(54));
    }
}
