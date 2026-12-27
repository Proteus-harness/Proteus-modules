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
    let mut batchable = true;
    'rows: while accepted < max_results {
        // Most rg rows fit the BufRead window. Give the visitor that
        // exact slice rather than copying it through a scratch String.
        let buffered = loop {
            match reader.fill_buf() {
                Ok([]) => return Ok((accepted, false)),
                Ok(bytes) => {
                    let Some(end) = memchr::memchr(b'\n', bytes) else {
                        break None;
                    };
                    if bytes.len() >= 512
                        && end < 128
                        && max_results - accepted >= 2 * BUFFERED_BATCH
                        && batchable
                    {
                        let prefix = &bytes[..bytes.len().min(1024)];
                        if let Some((used, added, stop)) =
                            visit_buffered_batch(prefix, end, &mut accept)
                        {
                            // Do not eat buffered rows after a visitor break or result cap.
                            reader.consume(used);
                            accepted += added;
                            if stop {
                                return Ok((accepted, true));
                            }
                            continue 'rows;
                        }
                        // Do not repeatedly probe long, split or invalid rows on
                        // the fallback path.
                        batchable = false;
                    }
                    let data = &bytes[..end];
                    let data = data.strip_suffix(b"\r").unwrap_or(data);
                    let visited = std::str::from_utf8(data).map(&mut accept).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "stream did not contain valid UTF-8",
                        )
                    });
                    break Some((end + 1, visited));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        };
        let decision = if let Some((bytes, visited)) = buffered {
            reader.consume(bytes);
            visited?
        } else {
            // Cross-buffer or unterminated lines keep the previous scratch
            // policy and BufRead's UTF-8 validation.
            if line.capacity() > retained_line_capacity {
                line = String::new();
            } else {
                line.clear();
            }
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let text = match line.strip_suffix('\n') {
                Some(text) => text.strip_suffix('\r').unwrap_or(text),
                None => line.as_str(),
            };
            let decision = accept(text);
            // Release oversized scratch even if subsequent complete lines
            // stay on the borrowed path.
            if line.capacity() > retained_line_capacity {
                line = String::new();
            }
            decision
        };
        match decision {
            ControlFlow::Continue(include) => accepted += usize::from(include),
            ControlFlow::Break(()) => return Ok((accepted, true)),
        }
    }
    Ok((accepted, false))
}

const BUFFERED_BATCH: usize = 8;

// Validate one complete, small group of rows in the current BufRead window.
// Retain the delimiter positions from that scan. If any part of the group is
// invalid, the ordinary per-line path still owns validation and error order.
#[cold]
#[inline(never)]
fn visit_buffered_batch(
    bytes: &[u8],
    first_end: usize,
    accept: &mut impl FnMut(&str) -> ControlFlow<(), bool>,
) -> Option<(usize, usize, bool)> {
    let begin = first_end + 1;
    let mut ends = [first_end; BUFFERED_BATCH];
    let mut delimiters = memchr::memchr_iter(b'\n', &bytes[begin..]);
    for end in &mut ends[1..] {
        *end = begin + delimiters.next()?;
    }
    let block = std::str::from_utf8(&bytes[..=ends[BUFFERED_BATCH - 1]]).ok()?;
    let mut start = 0;
    let mut accepted = 0;
    for end in ends {
        let text = &block[start..end];
        let text = text.strip_suffix('\r').unwrap_or(text);
        start = end + 1;
        match accept(text) {
            ControlFlow::Continue(include) => accepted += usize::from(include),
            ControlFlow::Break(()) => return Some((start, accepted, true)),
        }
    }
    Some((start, accepted, false))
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
    // The reader can finish draining after the last wait-loop probe. A Stop
    // in that interval retires a successful result, but does not replace a
    // process or parser failure that already won.
    let result = result.and_then(|chunks| {
        if cancelled()? {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "rg canceled"));
        }
        Ok(chunks)
    });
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

    #[test]
    fn complete_search_lines_are_borrowed_from_the_reader() {
        let wire = "a/one.rs\r\nβ/two.rs\nend\r";
        let mut source = std::io::Cursor::new(wire.as_bytes());
        let offsets = [0, "a/one.rs\r\n".len()];
        let expected = ["a/one.rs", "β/two.rs", "end\r"];
        let mut index = 0;
        let counts = visit_bounded_lines_until(&mut source, 5, 32, |line| {
            assert_eq!(line, expected[index]);
            if index < 2 {
                assert_eq!(line.as_ptr(), wire.as_bytes()[offsets[index]..].as_ptr());
            }
            index += 1;
            ControlFlow::Continue(true)
        })
        .unwrap();
        assert_eq!(counts, (3, false));
        assert_eq!(source.position(), wire.len() as u64);
    }

    #[test]
    fn split_utf8_lines_preserve_eof_and_early_stop_positions() {
        let input = "abcé/one.rs\r\nβ/two.rs\nend\r";
        for capacity in [1, 4, 8, 128] {
            let mut reader = BufReader::with_capacity(capacity, input.as_bytes());
            let mut lines = Vec::new();
            let counts = visit_bounded_lines_until(&mut reader, 3, 8, |line| {
                lines.push(line.to_owned());
                if lines.len() == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(true)
                }
            })
            .unwrap();
            assert_eq!(counts, (1, true));
            assert_eq!(lines, ["abcé/one.rs", "β/two.rs"]);
            let mut remaining = String::new();
            reader.read_to_string(&mut remaining).unwrap();
            assert_eq!(remaining, "end\r");
        }
    }

    #[test]
    fn invalid_utf8_line_reports_the_same_error_in_borrowed_and_split_paths() {
        let input = b"some invalid \xff row\nvalid row\n";
        for capacity in [2, 128] {
            let mut reader = BufReader::with_capacity(capacity, input.as_slice());
            let error = visit_bounded_lines(&mut reader, 1, 8, |_| {
                panic!("an invalid line must not reach its visitor")
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let mut remaining = String::new();
            reader.read_to_string(&mut remaining).unwrap();
            assert_eq!(remaining, "valid row\n");
        }
    }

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

#[cfg(test)]
mod buffered_batch_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn buffered_batch_preserves_stop_and_utf8_error_order() {
        let row = "a UTF-8 line 🦀 with trailing CR\r\n";
        let bytes = row.repeat(32);
        let mut reader = Cursor::new(bytes.as_bytes());
        let mut seen = 0;
        let result = visit_bounded_lines_until(&mut reader, 20, 8192, |line| {
            assert_eq!(line, row.trim_end_matches(['\r', '\n']));
            seen += 1;
            if seen == 4 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(seen % 2 != 0)
            }
        })
        .unwrap();
        assert_eq!(
            (result, reader.position()),
            ((2, true), (row.len() * 4) as u64)
        );

        let mut invalid = row.repeat(5).into_bytes();
        invalid.extend([0xff, b'\n']);
        invalid.extend_from_slice(bytes.as_bytes());
        let mut visits = 0;
        let result = visit_bounded_lines_until(Cursor::new(&invalid), 20, 8192, |_| {
            visits += 1;
            if visits == 4 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(true)
            }
        })
        .unwrap();
        assert_eq!((result, visits), ((3, true), 4));

        let mut visits = 0;
        let error = visit_bounded_lines_until(Cursor::new(&invalid), 20, 8192, |_| {
            visits += 1;
            ControlFlow::Continue(true)
        })
        .unwrap_err();
        assert_eq!((error.kind(), visits), (io::ErrorKind::InvalidData, 5));
    }

    #[test]
    fn buffered_batch_keeps_result_limit_and_cross_window_rows() {
        let row = "é🦀 and text\r\n";
        let input = row.repeat(36) + "late\r";
        for capacity in [3, 17, 255, 256, 4096] {
            for limit in [0, 1, 7, 8, 9, 16, 23, 36, 37, 48] {
                let mut seen = Vec::new();
                let parsed = visit_bounded_lines_until(
                    BufReader::with_capacity(capacity, Cursor::new(&input)),
                    limit,
                    8192,
                    |line| {
                        seen.push(line.to_owned());
                        ControlFlow::Continue(true)
                    },
                )
                .unwrap();
                assert_eq!(seen, input.lines().take(limit).collect::<Vec<_>>());
                assert_eq!(parsed, (seen.len(), false));
            }
        }
    }
}
