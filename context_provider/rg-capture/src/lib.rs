//! Shared capture and child lifecycle for ripgrep's line and JSON modes.

use proteus_child_exit_wake::{ExitHandle, wait_for};
use std::{
    io::{self, BufRead, BufReader, Read},
    ops::ControlFlow,
    process::{ChildStdout, Command, ExitStatus, Stdio},
    sync::mpsc::{self, TryRecvError},
    time::{Duration, Instant},
};

/// Visit decoded lines until `max_results` have been accepted or EOF is reached.
pub fn visit_bounded_lines(
    reader: impl BufRead,
    max_results: usize,
    retained_line_capacity: usize,
    mut accept: impl FnMut(&str) -> bool,
) -> io::Result<usize> {
    visit_bounded_lines_until(reader, max_results, retained_line_capacity, |line| {
        ControlFlow::Continue(accept(line))
    })
    .map(|(count, _)| count)
}

/// Like visit_bounded_lines, with an early stop that does not count the current line.
pub fn visit_bounded_lines_until(
    mut reader: impl BufRead,
    max_results: usize,
    retained_line_capacity: usize,
    mut accept: impl FnMut(&str) -> ControlFlow<(), bool>,
) -> io::Result<(usize, bool)> {
    let mut line = String::new();
    let mut accepted = 0;
    while accepted < max_results {
        if line.capacity() > retained_line_capacity {
            line = String::new();
        } else {
            line.clear();
        }
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        // Match BufRead::lines: CR is stripped only immediately before LF.
        let text = match line.strip_suffix('\n') {
            Some(text) => text.strip_suffix('\r').unwrap_or(text),
            None => line.as_str(),
        };
        match accept(text) {
            ControlFlow::Continue(include) => accepted += usize::from(include),
            ControlFlow::Break(()) => return Ok((accepted, true)),
        }
    }
    Ok((accepted, false))
}

/// Run the existing rg command with concurrent stderr draining (retain 8 KiB).
/// The parser returns its result and whether it reached its result cap.
pub fn capture<T: Send + 'static>(
    command: Command,
    timeout: Duration,
    stdout_owner: &'static str,
    read: impl FnOnce(BufReader<ChildStdout>) -> io::Result<(T, bool)> + Send + 'static,
) -> io::Result<T> {
    capture_cancellable(command, timeout, stdout_owner, || Ok(false), read)
}

const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub fn capture_cancellable<T: Send + 'static>(
    command: Command,
    timeout: Duration,
    stdout_owner: &'static str,
    cancelled: impl Fn() -> io::Result<bool>,
    read: impl FnOnce(BufReader<ChildStdout>) -> io::Result<(T, bool)> + Send + 'static,
) -> io::Result<T> {
    capture_with_interval(
        command,
        timeout,
        stdout_owner,
        cancelled,
        read,
        EXIT_POLL_INTERVAL,
    )
}

fn capture_with_interval<T: Send + 'static>(
    mut command: Command,
    timeout: Duration,
    stdout_owner: &'static str,
    cancelled: impl Fn() -> io::Result<bool>,
    read: impl FnOnce(BufReader<ChildStdout>) -> io::Result<(T, bool)> + Send + 'static,
    poll_interval: Duration,
) -> io::Result<T> {
    if cancelled()? {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "rg canceled"));
    }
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
    let mut received = None;
    let mut exit_wait = None;
    let result = loop {
        match cancelled() {
            Ok(false) => {}
            canceled => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(canceled
                    .err()
                    .unwrap_or_else(|| io::Error::new(io::ErrorKind::Interrupted, "rg canceled")));
            }
        }
        match received.take().map_or_else(|| rx.try_recv(), Ok) {
            Ok(Ok((chunks, true))) => match child.try_wait()? {
                Some(status) => break completed_capture(status, chunks),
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
            break completed_capture(status, chunks);
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break Err(io::Error::new(io::ErrorKind::TimedOut, "rg timed out"));
        }
        let pause = timeout.saturating_sub(started.elapsed()).min(poll_interval);
        if pending_chunks.is_some() {
            // EOF may precede process exit. The parser has dropped its sender,
            // so recv_timeout would return Disconnected immediately and spin.
            // Wake for this owned child when possible. The same wait bound
            // still controls deadline and cancellation checks.
            let handle = exit_wait.get_or_insert_with(|| ExitHandle::open(child.id()));
            wait_for(handle.as_ref(), pause, poll_interval);
        } else {
            // The existing completion channel can wake us as soon as parsing
            // finishes or reaches its cap, without a full polling interval.
            // Timeout/disconnect are rechecked by try_recv on the next pass,
            // preserving priority for a result that became ready meanwhile.
            received = rx.recv_timeout(pause).ok();
        }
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

// ripgrep also exits normally with code 1 when it finds no matches.
fn completed_capture<T>(status: ExitStatus, chunks: T) -> io::Result<T> {
    if status.success() || status.code() == Some(1) {
        Ok(chunks)
    } else {
        Err(io::Error::other(format!("rg exited with {status}")))
    }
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
    fn canceling_one_capture_does_not_interrupt_the_other() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let (ready, started) = mpsc::channel();
            let canceled = scope.spawn(|| {
                capture_cancellable(
                    shell("printf 'started\\n'; while :; do :; done"),
                    Duration::from_secs(2),
                    "rg",
                    || Ok(stop.load(Ordering::Acquire)),
                    move |mut reader| {
                        let mut line = String::new();
                        reader.read_line(&mut line)?;
                        ready.send(()).unwrap();
                        reader.read_to_string(&mut line)?;
                        Ok((line, false))
                    },
                )
            });
            let sibling = scope.spawn(|| {
                capture(
                    shell("sleep 0.15; printf other"),
                    Duration::from_secs(2),
                    "rg",
                    |mut reader| {
                        let mut output = String::new();
                        reader.read_to_string(&mut output)?;
                        Ok((output, false))
                    },
                )
            });
            started.recv_timeout(Duration::from_secs(1)).unwrap();
            let before = Instant::now();
            stop.store(true, Ordering::Release);
            assert_eq!(
                canceled.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            assert!(before.elapsed() < Duration::from_millis(250));
            assert_eq!(sibling.join().unwrap().unwrap(), "other");
        });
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

    #[test]
    fn early_stdout_eof_does_not_hide_a_late_process_failure() {
        let error = capture(
            shell("exec 1>&-; sleep 0.02; printf late-error >&2; exit 2"),
            Duration::from_secs(2),
            "rg",
            |reader| Ok((reader.lines().collect::<io::Result<Vec<_>>>()?, false)),
        )
        .unwrap_err();
        assert!(error.to_string().starts_with("rg exited with "));
        assert!(error.to_string().ends_with(": late-error"));
    }

    #[test]
    fn early_stdout_eof_waits_for_successful_exit() {
        let started = Instant::now();
        let result = capture(
            shell("exec 1>&-; sleep 0.02; exit 0"),
            Duration::from_secs(2),
            "rg",
            |reader| Ok((reader.lines().collect::<io::Result<Vec<_>>>()?, false)),
        )
        .unwrap();
        assert!(result.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(20));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exit_after_stdout_eof_wakes_before_the_fallback_poll_interval() {
        if ExitHandle::open(std::process::id()).is_none() {
            return;
        }
        let before = Instant::now();
        let rows = capture_with_interval(
            shell("printf 'complete\n'; exec 1>&-; sleep 0.15"),
            Duration::from_secs(4),
            "rg",
            || Ok(false),
            |reader| Ok((reader.lines().collect::<io::Result<Vec<_>>>()?, false)),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(rows, ["complete"]);
        let elapsed = before.elapsed();
        eprintln!("child exit returned after {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(1500),
            "child exit waited for the fallback interval: {elapsed:?}"
        );
    }

    #[test]
    fn parser_failure_stops_a_live_process_without_returning_pending_rows() {
        let error = capture::<String>(
            shell("while :; do :; done"),
            Duration::from_secs(2),
            "rg",
            |_| {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "parser rejected rows",
                ))
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "parser rejected rows");
    }
}
