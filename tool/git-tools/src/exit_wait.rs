//! Readiness is only a hint. The caller retains Child, timeout, kill and reap.
//! Linux can wake on exit; unsupported hosts retain bounded polling.

use proteus_child_exit_wake::{ExitHandle, Wake};
use std::time::Duration;

const POLL_FALLBACK: Duration = Duration::from_millis(20);

pub(super) struct ChildExitWait {
    descriptor: Option<ExitHandle>,
}

impl ChildExitWait {
    pub(super) fn new(pid: u32) -> Self {
        Self {
            descriptor: ExitHandle::open(pid),
        }
    }

    pub(super) fn wait(&self, remaining: Duration) {
        if let Some(descriptor) = &self.descriptor
            && descriptor.poll(Some(remaining)) != Wake::Fallback
        {
            return;
        }
        // ENOSYS, permission/descriptor limits and a failed poll keep the old
        // cadence instead of spinning. A short timeout need not sleep past it.
        std::thread::sleep(remaining.min(POLL_FALLBACK));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        io::Write,
        process::{Command, Stdio},
        sync::mpsc,
        time::Instant,
    };

    #[test]
    fn owned_child_exit_readiness_preserves_status() {
        let mut child = Command::new("sh")
            .args(["-c", "read token; exit 7"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let wake = ChildExitWait::new(child.id());
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut waits = 0;
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    done_tx.send((status.code(), waits)).unwrap();
                    return;
                }
                wake.wait(Duration::from_secs(2));
                waits += 1;
            }
        });
        started_rx.recv().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(30)).is_err());
        input.write_all(b"finish\n").unwrap();
        drop(input);
        let (status, _) = done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        worker.join().unwrap();
        assert_eq!(status, Some(7));
    }

    #[test]
    fn missing_pidfd_uses_a_bounded_wait() {
        let wake = ChildExitWait::new(u32::MAX);
        assert!(wake.descriptor.is_none());
        let started = Instant::now();
        wake.wait(Duration::from_millis(1));
        assert!(started.elapsed() >= Duration::from_millis(1));
    }
}
