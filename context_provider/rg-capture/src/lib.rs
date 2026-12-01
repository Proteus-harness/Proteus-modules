//! Shared capture and child lifecycle for ripgrep's line and JSON modes.

use std::{
    io::{self, BufReader, Read},
    process::{ChildStdout, Command, Stdio},
    sync::mpsc::{self, TryRecvError},
    time::{Duration, Instant},
};

/// Run the existing rg command with concurrent stderr draining (retain 8 KiB).
/// The parser returns its rows and whether it reached its result cap.
pub fn capture<T: Send + 'static>(
    mut command: Command,
    timeout: Duration,
    stdout_owner: &'static str,
    read: impl FnOnce(BufReader<ChildStdout>) -> io::Result<(Vec<T>, bool)> + Send + 'static,
) -> io::Result<Vec<T>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other(format!("failed to open {stdout_owner} stdout")))?;
    let (tx, rx) = mpsc::channel();
    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_reader = std::thread::spawn(move || {
        let mut reader = stderr;
        let mut captured = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            if captured.len() < 8192 {
                captured.extend_from_slice(&buffer[..count.min(8192 - captured.len())]);
            }
        }
        Ok::<_, io::Error>(captured)
    });
    std::thread::spawn(move || {
        let _ = tx.send(read(BufReader::new(stdout)));
    });

    let started = Instant::now();
    let mut pending_chunks = None;
    let result = loop {
        match rx.try_recv() {
            Ok(Ok((chunks, true))) => match child.try_wait()? {
                Some(status) if !status.success() && status.code() != Some(1) => {
                    break Err(io::Error::other(format!("rg exited with {status}")));
                }
                Some(_) => break Ok(chunks),
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Ok(chunks);
                }
            },
            Ok(Ok((chunks, false))) => {
                pending_chunks = Some(chunks);
            }
            Ok(Err(error)) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(error);
            }
            Err(TryRecvError::Disconnected) if pending_chunks.is_none() => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(io::Error::other(format!(
                    "{stdout_owner} stdout reader stopped"
                )));
            }
            Err(TryRecvError::Disconnected | TryRecvError::Empty) => {}
        }

        if let Some(status) = child.try_wait()?
            && let Some(chunks) = pending_chunks.take()
        {
            if status.success() || status.code() == Some(1) {
                break Ok(chunks);
            }
            break Err(io::Error::other(format!("rg exited with {status}")));
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break Err(io::Error::new(io::ErrorKind::TimedOut, "rg timed out"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stderr = stderr_reader
        .join()
        .map_err(|_| io::Error::other("rg stderr reader panicked"))??;
    result.map_err(|error| {
        if stderr.is_empty() {
            error
        } else {
            io::Error::new(
                error.kind(),
                format!("{error}: {}", String::from_utf8_lossy(&stderr).trim()),
            )
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::BufRead;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]).stdin(Stdio::null());
        command
    }

    #[test]
    fn drains_stderr_but_retains_only_the_first_eight_kib() {
        let script = format!("printf %s '{}' >&2; exit 2", "x".repeat(10_000));
        let error = capture(shell(&script), Duration::from_secs(2), "rg", |reader| {
            Ok((reader.lines().collect::<io::Result<Vec<_>>>()?, false))
        })
        .unwrap_err();
        let message = error.to_string();
        assert!(message.starts_with("rg exited with "));
        assert_eq!(message.split(": ").last().unwrap(), "x".repeat(8192));
    }

    #[test]
    fn a_capped_parser_returns_before_a_still_running_worker_can_finish() {
        let result = capture(
            shell("printf 'first\n'; while :; do :; done"),
            Duration::from_secs(2),
            "command",
            |mut reader| {
                let mut first = String::new();
                reader.read_line(&mut first)?;
                Ok((vec![first], true))
            },
        )
        .unwrap();
        assert_eq!(result, ["first\n"]);
    }

    #[test]
    fn timeout_does_not_return_pending_results() {
        let error = capture(
            shell("while :; do :; done"),
            Duration::from_millis(25),
            "rg",
            |_| Ok((vec!["not a finished command"], false)),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "rg timed out");
    }
}
