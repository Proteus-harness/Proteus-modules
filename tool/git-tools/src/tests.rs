use super::*;
use proteus_contracts::{
    contracts::ExecutionAttribution, domain::new_execution_id, process_module::ToolModuleHost,
};

const _: () = assert!(TIMEOUT_MS >= 60_000);

fn invoke(tool_name: &str, cwd: &Path, args: Value) -> Value {
    let tool: &dyn ToolModule = if tool_name == "git_status" {
        &GitCommand::Status
    } else {
        &GitCommand::Diff
    };
    let call = json!({"id": "call_test", "name": tool_name, "args": args});
    let context = ToolModuleInvocationContext {
        cwd: cwd.to_path_buf(),
        skills: Default::default(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        config: json!({}),
    };
    struct Host;
    impl ToolModuleHost for Host {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(false)
        }
    }
    let result = tool
        .invoke_json(
            call.to_string(),
            serde_json::to_string(&context).unwrap(),
            &mut Host,
        )
        .expect("tool result json");
    serde_json::from_str(&result).expect("result json")
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

#[test]
fn git_status_reports_modified_file() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().expect("workspace");
    git(dir.path(), &["init"]);
    std::fs::write(dir.path().join("notes.txt"), "one\n").expect("write file");

    let result = invoke("git_status", dir.path(), json!({}));

    assert_eq!(result["ok"], true);
    assert!(result["output"].as_str().unwrap().contains("notes.txt"));
}

#[test]
fn git_diff_supports_path_filter() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().expect("workspace");
    git(dir.path(), &["init"]);
    git(dir.path(), &["config", "user.email", "test@example.com"]);
    git(dir.path(), &["config", "user.name", "Test"]);
    std::fs::write(dir.path().join("a.txt"), "one\n").expect("write a");
    std::fs::write(dir.path().join("b.txt"), "one\n").expect("write b");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "initial"]);
    std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("modify a");
    std::fs::write(dir.path().join("b.txt"), "one\nthree\n").expect("modify b");

    let result = invoke("git_diff", dir.path(), json!({ "path": "a.txt" }));

    assert_eq!(result["ok"], true);
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("a.txt"), "{output}");
    assert!(!output.contains("b.txt"), "{output}");

    let zero = invoke(
        "git_diff",
        dir.path(),
        json!({"path":"a.txt", "context_lines":0}),
    );
    assert_eq!(zero["ok"], true);
    let zero_output = zero["output"].as_str().unwrap();
    assert!(zero_output.contains("+two"), "{zero_output}");
    assert!(
        !zero_output.lines().any(|line| line == " one"),
        "{zero_output}"
    );
    assert!(
        output.lines().any(|line| line == " one"),
        "default context lost: {output}"
    );
    let call = ToolCallDto {
        id: "zero-bytes".into(),
        name: "git_diff".into(),
        args: json!({"max_bytes":0}),
    };
    assert!(
        invoke_impl(&call, dir.path(), GitCommand::Diff, || Ok(false))
            .unwrap_err()
            .contains("greater than zero")
    );
}

#[test]
fn captured_git_output_keeps_lossy_decoding_and_channel_separator() {
    for (stdout, stderr, expected) in [
        (&b""[..], &b""[..], ""),
        (&b"out\n"[..], &b"err\n"[..], "out\n\nerr\n"),
        (&b""[..], &b"err\xff\n"[..], "err�\n"),
        (&b"out\xf0\x9f"[..], &b""[..], "out�"),
        (&b"out\xff"[..], &b"err\xff"[..], "out�\nerr�"),
    ] {
        assert_eq!(
            render_git_output(stdout.to_vec(), stderr.to_vec()),
            expected
        );
    }
}

#[test]
fn pathspec_rejects_parent_escape() {
    let error = validate_relative_pathspec("../outside.txt").expect_err("reject parent");
    assert!(error.contains("parent traversal"), "{error}");
}

#[cfg(unix)]
#[test]
fn readonly_git_invocations_refuse_matching_clean_and_process_filters() {
    for kind in ["clean", "process"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        std::fs::write(root.join("tracked.txt"), "before\n").unwrap();
        git(root, &["add", "tracked.txt"]);
        std::fs::write(root.join("tracked.txt"), "different contents\n").unwrap();
        let marker = root.join("filter-ran");
        let script = root.join("filter.sh");
        std::fs::write(
            &script,
            format!("printf called > '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        git(
            root,
            &[
                "config",
                &format!("filter.probe.{kind}"),
                &format!("sh '{}'", script.display()),
            ],
        );
        git(root, &["config", "filter.probe.required", "true"]);
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();

        // An unrelated configured executable driver must not disable ordinary reads.
        std::fs::write(root.join(".gitattributes"), "tracked.txt filter=unknown\n").unwrap();
        for name in ["git_status", "git_diff"] {
            let result = invoke(name, root, json!({"path": "tracked.txt"}));
            assert_eq!(result["ok"], true, "{name}: {result}");
        }
        std::fs::write(root.join(".gitattributes"), "tracked.txt filter=probe\n").unwrap();
        for cwd in [root, nested.as_path()] {
            for name in ["git_status", "git_diff"] {
                // Unscoped tools can inspect repository content outside a nested cwd.
                let result = invoke(name, cwd, json!({}));
                assert_eq!(
                    result["ok"],
                    false,
                    "{kind}/{name}/{}: {result}",
                    cwd.display()
                );
                assert!(
                    result
                        .to_string()
                        .contains("read-only Git refuses executable filter 'probe'"),
                    "{result}"
                );
                assert!(!marker.exists(), "{kind}/{name} executed the filter");
            }
        }
        // Prove that the exact fixture reaches the driver without our consumer's guard.
        let _ = Command::new("git")
            .current_dir(root)
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                "tracked.txt",
            ])
            .output()
            .unwrap();
        assert!(
            marker.exists(),
            "{kind} fixture never exercised its executable driver"
        );
    }
}

#[cfg(unix)]
#[test]
fn child_exit_wait_preserves_both_bounded_output_streams_and_exit_status() {
    let child = Command::new("sh")
        .args(["-c", "i=0; while [ $i -lt 1024 ]; do printf 0123456789abcdef; printf stderr-0123456789 >&2; i=$((i+1)); done; exit 7"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn().unwrap();
    let (output, timed_out) =
        wait_with_timeout(child, Duration::from_secs(5), 31, || Ok(false)).unwrap();
    assert!(!timed_out);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout.bytes, b"0123456789abcdef0123456789abcde");
    assert_eq!(output.stderr.bytes, b"stderr-0123456789stderr-0123456");
    assert_eq!(output.stdout.original_len, 16 * 1024);
    assert_eq!(output.stderr.original_len, 17 * 1024);
    assert!(output.stdout.truncated && output.stderr.truncated);
}

#[cfg(unix)]
#[test]
fn child_exit_wait_still_kills_at_timeout_and_drains_pipes() {
    let child = Command::new("sh")
        .args([
            "-c",
            "printf before-timeout; printf error-before-timeout >&2; exec sleep 1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (output, timed_out) =
        wait_with_timeout(child, Duration::from_millis(100), 1024, || Ok(false)).unwrap();
    assert!(timed_out);
    assert!(!output.status.success());
    assert_eq!(output.stdout.bytes, b"before-timeout");
    assert_eq!(output.stderr.bytes, b"error-before-timeout");
    assert!(!output.stdout.truncated && !output.stderr.truncated);
}

#[cfg(unix)]
#[test]
fn already_observed_child_keeps_its_cached_exit_status() {
    let mut child = Command::new("sh")
        .args(["-c", "printf done; exit 3"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(3));
    let (output, timed_out) = wait_with_timeout(child, Duration::ZERO, 1024, || Ok(false)).unwrap();
    assert!(!timed_out);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stdout.bytes, b"done");
    assert!(output.stderr.bytes.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_reaps_owned_child_without_waiting_for_its_native_exit() {
    let child = Command::new("sh")
        .args([
            "-c",
            "printf before-stop; printf warning-before-stop >&2; exec sleep 1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let start = Instant::now();
    let result = wait_with_timeout(child, Duration::from_secs(2), 1024, || {
        Ok(start.elapsed() >= Duration::from_millis(35))
    });
    let elapsed = start.elapsed();
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
    println!(
        "owned subprocess wait: elapsed={elapsed:?}, canceled={}",
        result.is_err()
    );
    let error = result
        .err()
        .expect("cancellation should win during the wait");
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "git command canceled");
    assert!(elapsed < Duration::from_millis(700));
}

#[test]
fn canceled_git_status_returns_no_stale_output_and_next_call_succeeds() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    std::fs::write(dir.path().join("note.txt"), "a short note\n").unwrap();
    let call = json!({"id":"call_stop","name":"git_status","args":{}});
    let context = ToolModuleInvocationContext {
        cwd: dir.path().to_path_buf(),
        skills: Default::default(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        config: json!({}),
    };
    struct Stopped;
    impl ToolModuleHost for Stopped {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(true)
        }
    }
    let result: Value = serde_json::from_str(
        &GitCommand::Status
            .invoke_json(
                call.to_string(),
                serde_json::to_string(&context).unwrap(),
                &mut Stopped,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"], "git command canceled");
    assert_eq!(result["output"], "");
    let next = invoke("git_status", dir.path(), json!({}));
    assert_eq!(next["ok"], true);
    assert!(next["output"].as_str().unwrap().contains("note.txt"));
}

#[test]
fn git_render_moves_stderr_only_output_and_sizes_mixed_output_once() {
    let diagnostic = "подробности ⚙\n".repeat(8_000).into_bytes();
    let bytes = diagnostic.len();
    let ptr = diagnostic.as_ptr();
    let only_error = render_git_output(Vec::new(), diagnostic);
    println!(
        "stderr-only output buffer reused: {}",
        std::ptr::eq(only_error.as_ptr(), ptr)
    );
    assert_eq!(only_error.len(), bytes);
    assert!(only_error.starts_with("подробности ⚙"));

    let raw = vec![b'x'; 88_000];
    let warning = b"warning: ordinary line ending";
    let mixed = render_git_output(raw, warning.to_vec());
    assert_eq!(mixed.len(), 88_000 + 1 + warning.len());
    assert!(mixed.ends_with("\nwarning: ordinary line ending"));
    println!("mixed output capacity: {}", mixed.capacity());
    assert!(std::ptr::eq(only_error.as_ptr(), ptr));
    assert_eq!(mixed.capacity(), mixed.len());
}

#[test]
fn stop_after_git_exit_discards_captured_status_without_leaving_stale_output() {
    if !git_available() {
        return;
    }
    use std::cell::Cell;
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    std::fs::write(dir.path().join("visible.txt"), "ordinary notes").unwrap();
    let finished = || {
        let mut child = Command::new("git")
            .args(["status", "--short"])
            .current_dir(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        child
    };
    let polls = Cell::new(0);
    let stopped = wait_with_timeout(finished(), Duration::ZERO, 1024, || {
        polls.set(polls.get() + 1);
        Ok(true)
    });
    println!(
        "post-exit stop polls: {}; stale result was returned: {}",
        polls.get(),
        stopped.is_ok()
    );
    let error = stopped
        .err()
        .expect("a stopped caller must not receive the stale status");
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "git command canceled");
    assert_eq!(polls.get(), 1);

    let (output, timed_out) =
        wait_with_timeout(finished(), Duration::ZERO, 1024, || Ok(false)).unwrap();
    assert!(!timed_out);
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout.bytes)
            .unwrap()
            .contains("?? visible.txt")
    );
}
