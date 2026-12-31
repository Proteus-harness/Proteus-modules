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
    let mut call = ToolCallDto {
        id: "zero-bytes".into(),
        name: "git_diff".into(),
        args: json!({"max_bytes":0}),
    };
    assert!(
        invoke_impl(&mut call, dir.path(), GitCommand::Diff, || Ok(false))
            .unwrap_err()
            .contains("greater than zero")
    );
}

#[test]
fn git_tool_drops_decoded_args_before_final_spawn_poll() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet"]);
    for stop_at in [1, 2] {
        let checks = std::cell::Cell::new(0);
        let mut call = ToolCallDto {
            id: "owned-args".into(),
            name: "git_diff".into(),
            args: json!({"context_lines": 0, "ignored": "x".repeat(96 * 1024)}),
        };
        let error = invoke_impl(&mut call, dir.path(), GitCommand::Diff, || {
            checks.set(checks.get() + 1);
            Ok(checks.get() == stop_at)
        })
        .unwrap_err();
        assert_eq!(checks.get(), stop_at);
        assert_eq!(error, "git command canceled");
        assert_eq!(call.id, "owned-args");
        assert_eq!(call.name, "git_diff");
        assert_eq!(call.args.is_null(), stop_at == 2);
    }
}

#[test]
fn pipe_capture_allocates_at_most_the_limit_but_counts_all_bytes() {
    let input: Vec<_> = (0..400_000).map(|i| (i % 251) as u8).collect();
    struct Fragmented<'a> {
        bytes: &'a [u8],
        first: bool,
    }
    impl Read for Fragmented<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let requested = if std::mem::take(&mut self.first) {
                4_097
            } else {
                buffer.len()
            };
            let size = requested.min(buffer.len());
            self.bytes.read(&mut buffer[..size])
        }
    }
    for limit in [MAX_MAX_BYTES, DEFAULT_MAX_BYTES, 9_990, 30, 7, 1, 0] {
        for len in [0, 5, limit, limit.saturating_add(1), input.len()] {
            let mut reader = Fragmented {
                bytes: &input[..len],
                first: true,
            };
            let captured = read_limited(&mut reader, limit).unwrap();
            assert_eq!(captured.original_len, len);
            assert_eq!(captured.truncated, len > limit);
            assert_eq!(captured.bytes, input[..limit.min(len)]);
            assert!(
                captured.bytes.capacity() <= limit,
                "limit={limit} len={len} capacity={}",
                captured.bytes.capacity()
            );
            assert!(reader.bytes.is_empty());
        }
    }
}

#[test]
fn large_git_diff_preserves_lossy_prefix_and_full_byte_count() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init"]);
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "before\n").unwrap();
    git(dir.path(), &["add", "sample.txt"]);
    std::fs::write(&file, "строка\t🙂\n".repeat(20_000)).unwrap();
    let raw = Command::new("git")
        .current_dir(dir.path())
        .args(["diff", "--no-ext-diff", "--no-textconv", "--", "sample.txt"])
        .output()
        .unwrap();
    assert!(raw.status.success() && raw.stderr.is_empty() && raw.stdout.len() > MAX_MAX_BYTES);
    let text = std::str::from_utf8(&raw.stdout).unwrap();
    let split = (MAX_MAX_BYTES - 32..MAX_MAX_BYTES)
        .find(|&offset| !text.is_char_boundary(offset))
        .unwrap();
    for (requested, limit) in [
        (DEFAULT_MAX_BYTES, DEFAULT_MAX_BYTES),
        (split, split),
        (MAX_MAX_BYTES + 8192, MAX_MAX_BYTES),
    ] {
        let result = invoke(
            "git_diff",
            dir.path(),
            json!({ "path": "sample.txt", "max_bytes": requested }),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["metadata"]["max_bytes"], limit);
        assert_eq!(result["metadata"]["stdout_bytes"], raw.stdout.len());
        assert_eq!(result["metadata"]["stdout_truncated"], true);
        assert_eq!(result["metadata"]["stderr_truncated"], false);
        assert!(
            result["output"].as_str().unwrap() == String::from_utf8_lossy(&raw.stdout[..limit])
        );
    }
}

#[test]
fn captured_git_output_keeps_lossy_decoding_and_channel_separator() {
    for (stdout, stderr, expected) in [
        (&b""[..], &b""[..], ""),
        (&b"out\n"[..], &b"err\n"[..], "out\n\nerr\n"),
        (&b""[..], &b"err\xff\n"[..], "err�\n"),
        (&b"out\xf0\x9f"[..], &b""[..], "out�"),
        (&b"out\xff"[..], &b"err\xff"[..], "out�\nerr�"),
        (&b"out\xf0\x9f"[..], &b"\x92\xa9err"[..], "out�\n��err"),
    ] {
        if stdout.is_empty() || stderr.is_empty() {
            assert_eq!(
                render_single_git_output(stdout.to_vec(), stderr.to_vec()),
                expected
            );
        } else {
            let wire = encode_split_git_result(
                "id",
                "git_diff",
                true,
                stdout.to_vec(),
                stderr.to_vec(),
                None,
                json!({}),
            );
            let reply: Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(reply["output"], expected);
        }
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
fn git_render_moves_stderr_only_output_and_sizes_split_reply_once() {
    let diagnostic = "подробности ⚙\n".repeat(8_000).into_bytes();
    let bytes = diagnostic.len();
    let ptr = diagnostic.as_ptr();
    let only_error = render_single_git_output(Vec::new(), diagnostic);
    println!(
        "stderr-only output buffer reused: {}",
        std::ptr::eq(only_error.as_ptr(), ptr)
    );
    assert_eq!(only_error.len(), bytes);
    assert!(only_error.starts_with("подробности ⚙"));

    let raw = vec![b'x'; 88_000];
    let warning = b"warning: ordinary line ending";
    let mixed = encode_split_git_result(
        "id",
        "git_diff",
        true,
        raw,
        warning.to_vec(),
        None,
        json!({}),
    );
    let reply: Value = serde_json::from_str(&mixed).unwrap();
    let text = reply["output"].as_str().unwrap();
    assert_eq!(text.len(), 88_000 + 1 + warning.len());
    assert!(text.ends_with("\nwarning: ordinary line ending"));
    println!("split reply capacity: {}", mixed.capacity());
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

#[test]
fn large_incomplete_utf8_suffix_reuses_owned_capture_and_keeps_lossy_results() {
    let prefix = "абвг🧩 ".repeat(9_000).into_bytes();
    for unit in ["я", "€", "🙂"] {
        for len in 1..unit.len() {
            let mut bytes = Vec::with_capacity(prefix.len() + 3);
            bytes.extend_from_slice(&prefix);
            bytes.extend_from_slice(&unit.as_bytes()[..len]);
            let expected = String::from_utf8_lossy(&bytes).into_owned();
            let allocation = bytes.as_ptr();
            let result = owned_lossy_output(bytes);
            assert_eq!(result, expected);
            // There is no shrink for an exact fit, so the three-byte
            // unfinished scalar also proves the output retains its owner.
            if len == 3 {
                assert_eq!(result.as_ptr(), allocation);
            }
            assert_eq!(result.capacity(), result.len());
        }
    }
    let mut padded = Vec::with_capacity(prefix.len() * 2);
    padded.extend_from_slice(&prefix);
    padded.extend_from_slice(&"🫐".as_bytes()[..3]);
    let expected = String::from_utf8_lossy(&padded).into_owned();
    let result = owned_lossy_output(padded);
    assert_eq!(result, expected);
    assert_eq!(result.capacity(), result.len());
    for malformed in [
        &b"\xf0\xe2\x82"[..],
        &b"\xff\xf0\x9f"[..],
        &b"\x80\x80\xc3"[..],
        &b"\x80\x80\xc0"[..],
        &b"\xed\xa0\x80"[..],
        &b"\xf0\x9f\x92"[..],
        &b"\x80z\xf0"[..],
    ] {
        let mut bytes = prefix.clone();
        bytes.extend_from_slice(malformed);
        let reference = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(owned_lossy_output(bytes), reference);
    }
}

#[test]
fn git_diff_at_a_multibyte_byte_cut_preserves_text_and_truncation_metadata() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    let name = "artifact.txt";
    std::fs::write(dir.path().join(name), "baseline\n").unwrap();
    git(dir.path(), &["add", name]);
    std::fs::write(dir.path().join(name), "ёж и 🧩\n".repeat(8000)).unwrap();
    let whole = Command::new("git")
        .current_dir(dir.path())
        .args(["diff", "--no-ext-diff", "--no-textconv", "--", name])
        .output()
        .unwrap();
    assert!(whole.status.success() && whole.stderr.is_empty());
    let text = std::str::from_utf8(&whole.stdout).unwrap();
    let cut = (64 * 1024..64 * 1024 + 4)
        .find(|&index| !text.is_char_boundary(index))
        .unwrap();
    let expected = String::from_utf8_lossy(&whole.stdout[..cut]);
    let result = invoke("git_diff", dir.path(), json!({"path":name,"max_bytes":cut}));
    assert_eq!(result["ok"], true);
    assert_eq!(result["output"].as_str().unwrap(), expected);
    assert_eq!(result["metadata"]["stdout_bytes"], whole.stdout.len());
    assert_eq!(result["metadata"]["stdout_truncated"], true);
    assert_eq!(result["metadata"]["max_bytes"], cut);
}

#[test]
#[cfg(unix)]
fn large_git_reply_keeps_the_exact_compact_tool_result() {
    use std::os::unix::process::ExitStatusExt;

    let ascii = "+line with \"quote\" and one \\ slash\t\n".repeat(1300);
    let controls: String = (0..32).map(char::from).cycle().take(34_001).collect();
    let mixed = format!("{ascii}привет🦀\n");
    for (text, stderr, timed_out) in [
        ("x".repeat(48 * 1024 - 1), "", false),
        ("x".repeat(48 * 1024), "", false),
        ("x\n".repeat(24 * 1024), "", false),
        ("x\n".repeat(48 * 1024), "", false),
        ("x".repeat(96 * 1024 + 1), "", false),
        (ascii, "some diagnostic\n", true),
        (controls, "", false),
        (mixed, "текст\n", false),
    ] {
        let stdout_bytes = text.len();
        let stderr_bytes = stderr.len();
        let output = GitOutput {
            status: ExitStatus::from_raw(0),
            stdout: BoundedBuffer {
                bytes: text.as_bytes().to_vec(),
                original_len: stdout_bytes,
                truncated: false,
            },
            stderr: BoundedBuffer {
                bytes: stderr.as_bytes().to_vec(),
                original_len: stderr_bytes,
                truncated: false,
            },
        };
        let call = ToolCallDto {
            id: "quote-\"-я".into(),
            name: "git_diff".into(),
            args: Value::Null,
        };
        let wire = finish_git_result(&call, GitCommand::Diff, output, timed_out, MAX_MAX_BYTES);
        let expected_output = if stderr.is_empty() {
            text
        } else {
            format!("{text}\n{stderr}")
        };
        let expected = tool_result(
            &call.id,
            &call.name,
            !timed_out,
            expected_output,
            timed_out.then(|| format!("git command timed out after {TIMEOUT_MS}ms")),
            json!({
                "status": 0,
                "stdout_bytes": stdout_bytes,
                "stderr_bytes": stderr_bytes,
                "stdout_truncated": false,
                "stderr_truncated": false,
                "timed_out": timed_out,
                "timeout_ms": TIMEOUT_MS,
                "max_bytes": MAX_MAX_BYTES,
            }),
        )
        .to_string();
        assert_eq!(wire, expected);
    }
}

#[cfg(unix)]
#[test]
fn split_git_wire_keeps_independent_lossy_cut_boundaries_and_lengths() {
    use std::os::unix::process::ExitStatusExt;

    let call = ToolCallDto {
        id: "id".into(),
        name: "git_diff".into(),
        args: Value::Null,
    };
    let wire = finish_git_result(
        &call,
        GitCommand::Diff,
        GitOutput {
            status: ExitStatus::from_raw(7 << 8),
            stdout: BoundedBuffer {
                bytes: b"out\xf0\x9f".to_vec(),
                original_len: 100,
                truncated: true,
            },
            stderr: BoundedBuffer {
                bytes: b"\x92\xa9err".to_vec(),
                original_len: 200,
                truncated: true,
            },
        },
        false,
        5,
    );
    let expected = tool_result(
        &call.id,
        &call.name,
        false,
        "out�\n��err".into(),
        Some("git exited with code 7".into()),
        json!({
            "status": 7,
            "stdout_bytes": 100,
            "stderr_bytes": 200,
            "stdout_truncated": true,
            "stderr_truncated": true,
            "timed_out": false,
            "timeout_ms": TIMEOUT_MS,
            "max_bytes": 5,
        }),
    )
    .to_string();
    assert_eq!(wire, expected);
    assert_eq!(wire.capacity(), wire.len());
}
