use std::thread::sleep;
use std::time::{Duration, Instant};

use proteus_codex_retry::wait_for_retry;

#[test]
fn time_in_a_slow_host_probe_counts_toward_retry_delay() {
    let delay = Duration::from_millis(80);
    let started = Instant::now();
    let mut checks = 0;
    wait_for_retry(delay, || {
        checks += 1;
        if checks == 1 {
            // Emulate a cancellation query whose reply arrives after the backoff.
            sleep(delay + Duration::from_millis(20));
        }
        Ok::<_, ()>(())
    })
    .unwrap();
    let elapsed = started.elapsed();
    eprintln!("scheduled {delay:?}, completed in {elapsed:?}, host probes: {checks}");
    assert!(
        elapsed >= delay,
        "must respect the provider's minimum delay"
    );
    assert_eq!(
        checks, 2,
        "one initial and one final probe, no extra sleep slices"
    );
}

#[test]
fn normal_and_zero_delays_preserve_the_final_cancellation_probe() {
    let delay = Duration::from_millis(45);
    let started = Instant::now();
    let mut checks = 0;
    wait_for_retry(delay, || {
        checks += 1;
        Ok::<_, ()>(())
    })
    .unwrap();
    assert!(started.elapsed() >= delay);
    assert!(checks >= 2);
    let mut zero_checks = 0;
    assert_eq!(
        wait_for_retry(Duration::ZERO, || {
            zero_checks += 1;
            Err("already stopped")
        }),
        Err("already stopped")
    );
    assert_eq!(zero_checks, 1);
    let mut late_checks = 0;
    assert_eq!(
        wait_for_retry(delay, || {
            late_checks += 1;
            if late_checks == 1 {
                sleep(delay);
                Ok(())
            } else {
                Err("stopped before retry")
            }
        }),
        Err("stopped before retry")
    );
    assert_eq!(late_checks, 2);
}
