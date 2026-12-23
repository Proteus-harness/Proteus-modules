use super::*;
use std::sync::atomic::AtomicUsize;

fn session() -> ExecSession {
    let context = invocation_context(std::path::Path::new("/"));
    ExecSession::new(
        Box::new(pipe_exec::CountedControl(Default::default())),
        false,
        None,
        ExecSessionOwner::from_context(&context, "/"),
    )
}

// Exercise the real decision and collection boundaries without sleeping for
// every deadline in a long sequence of silent polls.
fn poll(session: &ExecSession, args: Value) -> Value {
    let mut output = lock(&session.output);
    let ms = resolve_write_wait(Some(&args), "").yield_time_ms(output.poll_state);
    let collected = output.collect(ms);
    serde_json::from_str(&render_result(
        "poll",
        42,
        collected,
        Duration::ZERO,
        1024,
        json!({}),
    ))
    .unwrap()
}

#[test]
fn quiet_poll_defaults_are_generation_local_and_reset_on_activity() {
    let first = session();
    let second = session();
    for expected in [5000, 15000, 30000, 30000] {
        let result = poll(&first, json!({}));
        assert_eq!(result["metadata"]["yield_time_ms"], expected);
        assert!(!result["output"].as_str().unwrap().contains("write_stdin"));
    }
    assert_eq!(poll(&second, json!({}))["metadata"]["yield_time_ms"], 5000);

    first.push_output(b"progress");
    let result = poll(&first, json!({}));
    assert_eq!(result["metadata"]["yield_time_ms"], 5000);
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .ends_with("Output:\nprogress")
    );
    assert_eq!(poll(&first, json!({}))["metadata"]["yield_time_ms"], 5000);
    assert_eq!(poll(&first, json!({}))["metadata"]["yield_time_ms"], 15000);

    first.note_input(); // Input may produce no echo.
    let result = poll(&first, json!({}));
    assert_eq!(result["metadata"]["yield_time_ms"], 5000);
    assert!(!result["output"].as_str().unwrap().contains("write_stdin"));
    assert_eq!(poll(&first, json!({}))["metadata"]["yield_time_ms"], 5000);
}

#[test]
fn repeated_short_polls_hint_only_in_the_live_header() {
    let session = session();
    let short = || json!({"yield_time_ms": 1000});
    let first = poll(&session, short());
    assert!(!first["output"].as_str().unwrap().contains("write_stdin"));
    for requested in [1500, 1000] {
        let result = poll(&session, json!({"yield_time_ms": requested}));
        let metadata = &result["metadata"];
        assert_eq!(result["ok"], true);
        assert_eq!(metadata["yield_time_ms"], 5000);
        assert_eq!(metadata["session_id"], 42);
        assert_eq!(metadata["exited"], false);
        assert_eq!(metadata["exit_code"], Value::Null);
        assert_eq!(metadata["output_bytes"], 0);
        let text = result["output"].as_str().unwrap();
        let (header, bytes) = text.split_once("\nOutput:\n").unwrap();
        assert_eq!(
            header.lines().nth(1),
            Some("Process running with session ID 42")
        );
        assert!(header.contains("write_stdin") && header.contains("15000–30000"));
        assert!(bytes.is_empty());
    }
    let long = poll(&session, json!({"yield_time_ms": 15000}));
    assert!(!long["output"].as_str().unwrap().contains("write_stdin"));
    // Even bytes held for the next UTF-8 scalar count as activity.
    session.push_output(&[0xc3]);
    let partial = poll(&session, short());
    assert_eq!(partial["metadata"]["output_bytes"], 0);
    assert!(!partial["output"].as_str().unwrap().contains("write_stdin"));
    session.push_output(&[0xa9]);
    let ready = poll(&session, short());
    assert!(ready["output"].as_str().unwrap().ends_with("Output:\né"));
    assert!(!ready["output"].as_str().unwrap().contains("write_stdin"));
    poll(&session, short());
    session.mark_exited(Some(7));
    let terminal = poll(&session, short());
    assert_eq!(terminal["metadata"]["exit_code"], 7);
    assert_eq!(terminal["metadata"]["session_id"], Value::Null);
    assert!(!terminal["output"].as_str().unwrap().contains("write_stdin"));
    assert_eq!(lock(&session.output).poll_state, PollState::Fresh);
}

#[test]
fn reader_eof_flushing_held_bytes_breaks_a_quiet_streak_before_exit() {
    let session = session();
    let short = || json!({"yield_time_ms": 1000});
    session.push_output(&[0xc3]);
    poll(&session, short());
    poll(&session, short());
    session.mark_reader_ended(reader::ReaderEnd::Eof);
    session.mark_reader_ended(reader::ReaderEnd::Eof);
    let result = poll(&session, short());
    assert_eq!(result["metadata"]["exited"], false);
    assert_eq!(result["metadata"]["output_bytes"], 1);
    assert!(!result["output"].as_str().unwrap().contains("write_stdin"));
    assert_eq!(poll(&session, json!({}))["metadata"]["yield_time_ms"], 5000);
}

#[test]
fn silent_exec_seeds_default_poll_and_cancellation_does_not_advance_it() {
    struct CancelDuringWait(AtomicUsize);
    impl ToolModuleHost for CancelDuringWait {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            // Entry, interaction lock, initial check, then one wait slice.
            Ok(self.0.fetch_add(1, AtomicOrdering::SeqCst) >= 3)
        }
    }
    let root = tempfile::tempdir().unwrap();
    let context = invocation_context(root.path());
    let first = exec_command_with_context(
        &context,
        json!({
            "cmd": "while [ ! -e finish ]; do sleep 0.01; done; exit 7", "yield_time_ms": 250
        }),
    );
    let id = first["metadata"]["session_id"].as_i64().unwrap();
    let call = json!({"id":"poll", "name":"write_stdin", "args":{"session_id":id}});
    let started = Instant::now();
    let cancelled = write_stdin_impl(
        &call.to_string(),
        &serde_json::to_string(&context).unwrap(),
        None,
        &mut CancelDuringWait(AtomicUsize::new(0)),
    );
    let elapsed = started.elapsed();
    std::fs::write(root.path().join("finish"), "").unwrap();
    let last = write_stdin(&context, json!({"session_id": id, "chars": ""}));
    assert!(cancelled.unwrap_err().to_string().contains("canceled"));
    assert!(elapsed < Duration::from_secs(2));
    assert_eq!(last["metadata"]["yield_time_ms"], 15000);
    assert_eq!(
        last["metadata"]["exec_generation"],
        first["metadata"]["exec_generation"]
    );
    assert_eq!(last["metadata"]["exit_code"], 7);
    assert!(!lock(sessions()).contains_key(&id));
}
