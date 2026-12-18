//! Read-only Git collection with bounded retained output and a local deadline.
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

#[cfg(all(test, target_os = "linux"))]
mod exit_wait;
use proteus_child_exit_wake::{ExitHandle, wait_for};

const EXIT_WAIT_INTERVAL: Duration = Duration::from_millis(10);

pub(super) fn output(cwd: &Path, args: &[&str], limit: usize) -> anyhow::Result<Option<String>> {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    capture(command, args, limit)
}

fn capture(mut command: Command, args: &[&str], limit: usize) -> anyhow::Result<Option<String>> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Err(error) = proteus_contracts::git_support::protect_readonly_git(&mut command) {
        // A global filter can make discovery require a worktree even for a
        // plain folder. Confirm that case without running the content command.
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        let probe = command
            .env("LC_ALL", "C")
            .args(["rev-parse", "--git-dir"])
            .stderr(Stdio::piped())
            .output()?;
        if probe.status.code() == Some(128)
            && probe.stderr.starts_with(b"fatal: not a git repository")
        {
            return Ok(None);
        }
        return Err(error.into());
    }
    command
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.external=",
            "-c",
            "diff.trustExitCode=false",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .args(args);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut stdout = child.stdout.take().unwrap();
    let exceeded = Arc::new(AtomicBool::new(false));
    let signal = exceeded.clone();
    let (finished, wake) = mpsc::sync_channel::<()>(0);
    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        // Closing the sender wakes the owner on EOF, budget or read error.
        let _notify_finished = finished;
        let mut bytes = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let count = stdout.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            let take = count.min(limit.saturating_sub(bytes.len()));
            bytes.extend_from_slice(&chunk[..take]);
            if take < count {
                signal.store(true, Ordering::Relaxed);
                break;
            }
        }
        Ok(bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut interrupted = false;
    let mut reader_done = false;
    let mut exit_wait = None;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if exceeded.load(Ordering::Relaxed) || Instant::now() >= deadline {
            interrupted = true;
            let _ = child.kill();
            break child.wait()?;
        }
        let pause = deadline
            .saturating_duration_since(Instant::now())
            .min(EXIT_WAIT_INTERVAL);
        if reader_done {
            // A process may close stdout before it exits. After the pipe
            // reader finishes, wait for child readiness within the deadline.
            let handle = exit_wait.get_or_insert_with(|| ExitHandle::open(child.id()));
            wait_for(handle.as_ref(), pause, EXIT_WAIT_INTERVAL);
        } else {
            reader_done = matches!(
                wake.recv_timeout(pause),
                Err(RecvTimeoutError::Disconnected)
            );
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("Git output reader panicked"))??;
    if !status.success() && !interrupted && !exceeded.load(Ordering::Relaxed) {
        return Ok(None);
    }
    Ok(format_captured_output(
        bytes,
        interrupted || exceeded.load(Ordering::Relaxed),
    ))
}

fn format_captured_output(bytes: Vec<u8>, truncated: bool) -> Option<String> {
    let mut text = String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    text.truncate(text.trim_end().len());
    let leading_bytes = text.len() - text.trim_start().len();
    if leading_bytes != 0 {
        text.drain(..leading_bytes);
    }
    if truncated {
        text.push_str("\n[Git context truncated: output budget or deadline reached]");
    }
    // Do not retain the capture buffer's capacity after trimming.
    text.shrink_to_fit();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_filters_do_not_require_an_ordinary_directory_to_be_a_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("global.config");
        std::fs::write(&config, "[filter \"globalprobe\"]\nclean = cat\n").unwrap();
        for args in [
            &["rev-parse", "--show-toplevel"],
            &["status", "--short"],
            &["diff", "HEAD"],
        ] {
            let mut git = Command::new("git");
            git.current_dir(dir.path())
                .env("GIT_CEILING_DIRECTORIES", dir.path().parent().unwrap())
                .env("GIT_CONFIG_GLOBAL", &config);
            assert_eq!(capture(git, args, 1024).unwrap(), None);
        }
    }

    #[test]
    fn captured_output_preserves_trim_lossy_and_truncation_order() {
        for (bytes, expected) in [
            (&b""[..], ""),
            (" \t\n　 ".as_bytes(), ""),
            ("　hello\nworld　\r\n".as_bytes(), "hello\nworld"),
            (&b"\t\xff output \xf0\x9f\n"[..], "� output �"),
        ] {
            let mut buffer = Vec::with_capacity(8192);
            buffer.extend_from_slice(bytes);
            let plain = format_captured_output(buffer.clone(), false);
            assert_eq!(plain.as_deref(), (!expected.is_empty()).then_some(expected));
            let marked = format_captured_output(buffer, true).unwrap();
            assert_eq!(
                marked,
                format!("{expected}\n[Git context truncated: output budget or deadline reached]")
            );
        }
    }

    #[test]
    fn successful_empty_and_failed_commands_keep_their_output_semantics() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            output(dir.path(), &["proteus-nonexistent-git-subcommand"], 1024)
                .unwrap()
                .is_none()
        );
        assert!(
            output(dir.path(), &["status", "--short"], 1024)
                .unwrap()
                .is_none()
        );
        std::fs::write(dir.path().join("new.txt"), "new file\n").unwrap();
        assert_eq!(
            output(dir.path(), &["status", "--short"], 1024)
                .unwrap()
                .as_deref(),
            Some("?? new.txt")
        );
        assert_eq!(
            output(dir.path(), &["status", "--short"], 0)
                .unwrap()
                .as_deref(),
            Some("\n[Git context truncated: output budget or deadline reached]")
        );
    }

    #[test]
    fn git_diff_is_bounded_and_filters_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(dir.path())
                    .status()
                    .unwrap()
                    .success()
            );
        };
        run(&["init", "--quiet"]);
        std::fs::write(dir.path().join("file"), "old\n").unwrap();
        run(&["add", "file"]);
        std::fs::write(dir.path().join("file"), "x".repeat(1000000)).unwrap();
        let text = output(
            dir.path(),
            &["diff", "--no-ext-diff", "--no-textconv"],
            1024,
        )
        .unwrap()
        .unwrap();
        assert!(text.len() < 1200);
        assert!(text.contains("truncated"));
        std::fs::write(dir.path().join(".gitattributes"), "file filter=marker\n").unwrap();
        run(&["config", "filter.marker.clean", "touch marker; cat"]);
        assert!(output(dir.path(), &["status", "--short"], 1024).is_err());
        assert!(!dir.path().join("marker").exists());
    }
}
