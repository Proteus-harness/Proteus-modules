use super::{EXIT_WAIT_INTERVAL, ExitHandle, wait_for};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

#[test]
fn exit_readiness_retains_child_status_and_a_live_child_can_time_out() {
    let mut child = Command::new("sh")
        .args(["-c", "read token; exit 7"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let wake = ExitHandle::open(child.id());
    wait_for(wake.as_ref(), Duration::from_millis(1), EXIT_WAIT_INTERVAL);
    assert!(child.try_wait().unwrap().is_none());
    let (started_tx, started_rx) = mpsc::sync_channel(0);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                done_tx.send(status.code()).unwrap();
                break;
            }
            wait_for(wake.as_ref(), Duration::from_secs(2), EXIT_WAIT_INTERVAL);
        }
    });
    started_rx.recv().unwrap();
    assert!(done_rx.recv_timeout(Duration::from_millis(30)).is_err());
    input.write_all(b"finish\n").unwrap();
    drop(input);
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        Some(7)
    );
    worker.join().unwrap();
}

#[test]
fn missing_pidfd_keeps_a_bounded_non_spinning_fallback() {
    let wake = ExitHandle::open(u32::MAX);
    assert!(wake.is_none());
    let started = Instant::now();
    wait_for(wake.as_ref(), Duration::from_millis(1), EXIT_WAIT_INTERVAL);
    assert!(started.elapsed() >= Duration::from_millis(1));
    wait_for(wake.as_ref(), Duration::ZERO, EXIT_WAIT_INTERVAL);
}
