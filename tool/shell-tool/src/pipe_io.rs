//! Nonblocking reads let an owner close inherited pipes at its drain deadline.

use std::{
    io,
    os::fd::{AsRawFd, RawFd},
};

pub(super) fn set_nonblocking(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: the caller owns this live pipe; only its file flags change.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wake promptly for output/EOF while retaining the existing maximum pause
/// before the reader checks its exit-drain deadline again.
pub(super) fn wait_readable(descriptor: RawFd) -> io::Result<()> {
    let mut pollfd = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: read_pipe_output retains the owning reader while this callback
    // runs. poll observes readiness only and does not consume any pipe bytes.
    let ready = unsafe { libc::poll(&mut pollfd, 1, 5) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    } else if pollfd.revents & libc::POLLNVAL != 0 {
        return Err(io::Error::other("exec output descriptor is invalid"));
    }
    // Timeout or a signal is also a reason to re-check the drain budget.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    #[test]
    fn pipe_readiness_preserves_pending_data_and_eof() {
        let mut child = Command::new("sh")
            .args(["-c", "read token; printf ready"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = child.stdout.take().unwrap();
        set_nonblocking(&output).unwrap();
        let mut bytes = [0; 5];
        assert_eq!(
            output.read(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        wait_readable(output.as_raw_fd()).unwrap();
        // EINTR is allowed to return before the idle timeout so the caller can
        // re-check its drain deadline. A lower wall-time bound is not a contract.
        assert_eq!(
            output.read(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        child.stdin.take().unwrap().write_all(b"finish\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut read = 0;
        while read < bytes.len() {
            assert!(Instant::now() < deadline, "pipe data never became ready");
            wait_readable(output.as_raw_fd()).unwrap();
            match output.read(&mut bytes[read..]) {
                Ok(0) => panic!("EOF before complete output"),
                Ok(size) => read += size,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("pipe read failed: {error}"),
            }
        }
        assert_eq!(&bytes, b"ready");
        assert!(child.wait().unwrap().success());
        wait_readable(output.as_raw_fd()).unwrap();
        assert_eq!(output.read(&mut bytes).unwrap(), 0);
    }

    #[test]
    fn invalid_pipe_readiness_is_an_error() {
        assert!(wait_readable(i32::MAX).is_err());
    }
}
