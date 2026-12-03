//! Readiness is a hint: the collector retains its Child, budget, kill and reap.
//! Unsupported kernels retain the existing bounded observation cadence.

use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const FALLBACK_INTERVAL: Duration = Duration::from_millis(10);

pub(super) struct ChildExitWait {
    #[cfg(target_os = "linux")]
    descriptor: Option<OwnedFd>,
}

impl ChildExitWait {
    pub(super) fn new(pid: u32) -> Self {
        #[cfg(target_os = "linux")]
        let descriptor = {
            // SAFETY: the caller supplies its owned Child's PID. pidfd_open
            // sets close-on-exec; opening this handle neither signals nor reaps.
            let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
            if descriptor < 0 {
                None
            } else {
                Some(unsafe { OwnedFd::from_raw_fd(descriptor as i32) })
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
        if remaining.is_zero() {
            return;
        }
        let started = Instant::now();
        #[cfg(target_os = "linux")]
        if let Some(descriptor) = &self.descriptor {
            let mut pollfd = libc::pollfd {
                fd: descriptor.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = remaining
                .as_millis()
                .saturating_add(u128::from(remaining.subsec_nanos() % 1_000_000 != 0))
                .min(i32::MAX as u128) as i32;
            // SAFETY: this object owns the descriptor throughout the wait.
            // The collector rechecks its original deadline after timeout/EINTR.
            let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
            if ready == 0
                || (ready > 0 && pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0)
                || (ready < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted)
            {
                return;
            }
        }
        std::thread::sleep(
            remaining
                .saturating_sub(started.elapsed())
                .min(FALLBACK_INTERVAL),
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        io::Write,
        process::{Command, Stdio},
        sync::mpsc,
    };

    #[test]
    fn exit_readiness_retains_child_status_and_a_live_child_can_time_out() {
        let mut child = Command::new("sh")
            .args(["-c", "read token; exit 7"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let wake = ChildExitWait::new(child.id());
        wake.wait(Duration::from_millis(1));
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
                wake.wait(Duration::from_secs(2));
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
        let wake = ChildExitWait::new(u32::MAX);
        assert!(wake.descriptor.is_none());
        let started = Instant::now();
        wake.wait(Duration::from_millis(1));
        assert!(started.elapsed() >= Duration::from_millis(1));
        wake.wait(Duration::ZERO);
    }
}
