//! Exit readiness only: observing/reaping and process-group ownership stay with
//! the existing lifetime owner. Unsupported kernels retain the polling fallback.

use std::time::Duration;

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

const FALLBACK_INTERVAL: Duration = Duration::from_millis(10);

pub(super) struct ChildExitWake {
    #[cfg(target_os = "linux")]
    descriptor: Option<OwnedFd>,
}

impl ChildExitWake {
    pub(super) fn new(pid: Option<u32>) -> Self {
        #[cfg(target_os = "linux")]
        let descriptor = pid.and_then(|pid| {
            // SAFETY: this only opens a readiness handle for an owned child.
            // pidfd_open sets close-on-exec; it neither signals nor reaps it.
            let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
            if descriptor < 0 {
                // ENOSYS, restricted environments, resource limits, and a child
                // already lost to another reaper all retain existing behavior.
                None
            } else {
                Some(unsafe { OwnedFd::from_raw_fd(descriptor as RawFd) })
            }
        });
        #[cfg(not(target_os = "linux"))]
        let _ = pid;
        Self {
            #[cfg(target_os = "linux")]
            descriptor,
        }
    }

    pub(super) fn wait(&self) {
        #[cfg(target_os = "linux")]
        if let Some(descriptor) = &self.descriptor
            && wait_readable(descriptor.as_raw_fd())
        {
            return;
        }
        // A failed readiness wait must not turn the owner's fallback into a
        // busy loop. Other platforms keep their previous observation cadence.
        std::thread::sleep(FALLBACK_INTERVAL);
    }
}

#[cfg(target_os = "linux")]
fn wait_readable(descriptor: RawFd) -> bool {
    let mut pollfd = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: the owning ChildExitWake keeps this descriptor alive. The
        // owner never holds the lifetime lock here, so kill can wake this wait.
        let ready = unsafe { libc::poll(&mut pollfd, 1, -1) };
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        // HUP can mean somebody else reaped the child: the existing observer
        // handles ECHILD and revokes numeric signal authority on its next pass.
        return ready > 0 && pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0;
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
    fn exit_wake_waits_for_child_without_reaping_its_identity() {
        let mut child = Command::new("sh")
            .args(["-c", "read token; exit 7"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let wake = ChildExitWake::new(Some(pid));
        let event_driven = wake.descriptor.is_some();
        let (ready, started) = mpsc::sync_channel(0);
        let (done, finished) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            ready.send(()).unwrap();
            let mut waits = 0;
            loop {
                if let Some(status) = crate::child_status::observe_exit(pid).unwrap() {
                    done.send((status.code(), waits)).unwrap();
                    return;
                }
                wake.wait();
                waits += 1;
            }
        });
        started.recv().unwrap();
        assert!(finished.recv_timeout(Duration::from_millis(30)).is_err());
        child.stdin.take().unwrap().write_all(b"finish\n").unwrap();
        let (code, waits) = finished.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert_eq!(code, Some(7));
        if event_driven {
            assert_eq!(waits, 1, "ready child must wake the same blocking wait");
        }
        assert_eq!(
            crate::child_status::observe_exit(pid)
                .unwrap()
                .unwrap()
                .code(),
            Some(7)
        );
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn exit_wake_also_wakes_when_child_is_killed() {
        let mut child = Command::new("sleep").arg("20").spawn().unwrap();
        let pid = child.id();
        let wake = ChildExitWake::new(Some(pid));
        let (done, finished) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            while crate::child_status::observe_exit(pid).unwrap().is_none() {
                wake.wait();
            }
            done.send(()).unwrap();
        });
        child.kill().unwrap();
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn already_exited_child_remains_observable_after_opening_wake() {
        let mut child = Command::new("sh").args(["-c", "exit 11"]).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while crate::child_status::observe_exit(child.id())
            .unwrap()
            .is_none()
        {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        ChildExitWake::new(Some(child.id())).wait();
        assert_eq!(child.wait().unwrap().code(), Some(11));
    }

    #[test]
    fn absent_or_failed_wake_keeps_the_bounded_polling_fallback() {
        for wake in [ChildExitWake::new(None), ChildExitWake::new(Some(u32::MAX))] {
            assert!(wake.descriptor.is_none());
            let started = Instant::now();
            wake.wait();
            assert!(started.elapsed() >= FALLBACK_INTERVAL);
        }
        assert!(
            !wait_readable(i32::MAX),
            "POLLNVAL must not be treated as child exit"
        );
    }
}
