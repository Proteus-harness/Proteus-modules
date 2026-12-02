//! Readiness is only a hint. The caller retains Child, timeout, kill and reap.
//! Linux can wake on exit; unsupported hosts retain bounded polling.

use std::time::Duration;

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const POLL_FALLBACK: Duration = Duration::from_millis(20);

pub(super) struct ChildExitWait {
    #[cfg(target_os = "linux")]
    descriptor: Option<OwnedFd>,
}

impl ChildExitWait {
    pub(super) fn new(pid: u32) -> Self {
        #[cfg(target_os = "linux")]
        let descriptor = {
            // SAFETY: the caller supplies its Child's PID. This close-on-exec
            // descriptor is only a hint; opening it neither signals nor reaps.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
            if fd < 0 {
                None
            } else {
                Some(unsafe { OwnedFd::from_raw_fd(fd as i32) })
            }
        };
        #[cfg(not(target_os = "linux"))]
        let _ = pid;
        Self {
            #[cfg(target_os = "linux")]
            descriptor,
        }
    }

    pub(super) fn wait(&self, remaining: Duration) {
        #[cfg(target_os = "linux")]
        if let Some(descriptor) = &self.descriptor {
            let mut pollfd = libc::pollfd {
                fd: descriptor.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Round up sub-millisecond budgets, and never overflow poll's int.
            // The outer loop rechecks both exit and its original deadline.
            let millis = remaining
                .as_millis()
                .saturating_add(u128::from(remaining.subsec_nanos() % 1_000_000 != 0))
                .min(i32::MAX as u128) as i32;
            // SAFETY: this object owns the descriptor throughout the wait.
            let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
            if ready == 0
                || (ready > 0 && pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0)
                || (ready < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted)
            {
                return;
            }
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
