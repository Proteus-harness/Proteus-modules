//! An optional exit notification for an owned child. The caller retains
//! the child, its deadline, fallback cadence and sole responsibility for wait.

use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub struct ExitHandle {
    #[cfg(target_os = "linux")]
    descriptor: OwnedFd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// Recheck the child: a hangup may also mean it was already reaped.
    Readable,
    TimedOut,
    Interrupted,
    Fallback,
}

/// Wait until exit readiness, caller deadline, or its fallback cadence.
pub fn wait_for(handle: Option<&ExitHandle>, remaining: Duration, fallback_interval: Duration) {
    if remaining.is_zero() {
        return;
    }
    let started = Instant::now();
    if let Some(handle) = handle
        && handle.poll(Some(remaining)) != Wake::Fallback
    {
        return;
    }
    std::thread::sleep(
        remaining
            .saturating_sub(started.elapsed())
            .min(fallback_interval),
    );
}

#[cfg(not(target_os = "linux"))]
impl ExitHandle {
    pub fn open(_: u32) -> Option<Self> {
        None
    }

    pub fn poll(&self, _: Option<Duration>) -> Wake {
        Wake::Fallback
    }
}

#[cfg(target_os = "linux")]
impl ExitHandle {
    pub fn open(pid: u32) -> Option<Self> {
        // SAFETY: pidfd_open takes scalar arguments and returns a fresh,
        // close-on-exec descriptor. It neither signals nor reaps the child.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        (fd >= 0).then(|| Self {
            // SAFETY: take unique ownership of the successful result once.
            descriptor: unsafe { OwnedFd::from_raw_fd(fd as RawFd) },
        })
    }

    /// One poll only. None means unbounded; the owner decides whether to retry.
    pub fn poll(&self, remaining: Option<Duration>) -> Wake {
        poll_descriptor(self.descriptor.as_raw_fd(), remaining)
    }
}

#[cfg(target_os = "linux")]
fn poll_descriptor(fd: RawFd, remaining: Option<Duration>) -> Wake {
    let mut entry = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = remaining.map_or(-1, |d| {
        d.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
    });
    // SAFETY: entry is writable for one element; no descriptor is consumed.
    let ready = unsafe { libc::poll(&mut entry, 1, millis) };
    if ready == 0 {
        Wake::TimedOut
    } else if ready > 0 && entry.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
        Wake::Readable
    } else if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
    {
        Wake::Interrupted
    } else {
        Wake::Fallback
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn invalid_descriptor_is_not_an_exit_notification() {
    assert_eq!(poll_descriptor(i32::MAX, None), Wake::Fallback);
    assert_eq!(
        poll_descriptor(i32::MAX, Some(Duration::ZERO)),
        Wake::Fallback
    );
}
