use super::*;

#[test]
fn single_loop_calls_host_and_returns_new_messages() {
    let input = workflow_input("hello");
    let run_input = input.clone();
    let mut host = FakeHost::default();

    let run_output = CodingSingleLoopWorkflow::default()
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let output: WorkflowModuleOutput = run_output;

    assert_eq!(output.output.text, "done");
    assert_eq!(
        output.output.metadata["workflow"]["module_id"],
        SINGLE_LOOP_MODULE_ID
    );
    assert_eq!(output.new_messages.len(), 1);

    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tools.len(), 0);
    // Потолок окна из runtime должен оказаться в лимитах запроса —
    // иначе снимок TokenUsageUpdated уедет без max_input_tokens.
    assert_eq!(requests[0].limits.max_input_tokens, Some(16_000));
    assert_eq!(requests[0].messages[0].name.as_deref(), Some("context"));
    assert_eq!(requests[0].messages[1].role, MessageRole::User);

    let events = host.events.lock().expect("events");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::TaskReceived { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::ContextBuilt { chunks: 1, .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TokenUsageUpdated {
            usage
        } if usage.categories.iter().any(|category| category.name == "context")
    )));
    // Снимок несёт потолок окна — это знаменатель для бублика контекста в web UI.
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TokenUsageUpdated { usage } if usage.max_input_tokens == Some(16_000)
    )));
    // No-op compactor output does not declare an autocompact trigger, so
    // the UI must not show a fake threshold marker.
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TokenUsageUpdated { usage } if usage.compaction_trigger_tokens.is_none()
    )));
    assert!(matches!(
        events.last(),
        Some(Event::TurnFinished { output: emitted }) if emitted == &output.output
    ));
}

#[test]
fn single_loop_adds_dynamic_meta_tools_when_tool_selection_hides_candidates() {
    let input = workflow_input("inspect history");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let git_log = test_tool("git_log", "Show commit history", ToolSafety::ReadOnly);
    let mut host =
        FakeHost::default().with_tools(vec![read_file.clone(), git_log], vec![read_file]);

    let run_output = CodingSingleLoopWorkflow::default()
        .run(run_input, &mut host)
        .expect("workflow succeeds");
    let _output: WorkflowModuleOutput = run_output;

    let requests = host.requests.lock().expect("requests");
    let tool_names = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        tool_names,
        vec![
            "read_file",
            dynamic_tools::TOOL_SEARCH,
            dynamic_tools::TOOL_DESCRIBE,
            dynamic_tools::TOOL_CALL,
        ]
    );
    assert!(
        requests[0]
            .instructions
            .iter()
            .any(|instruction| instruction.text.contains("full tool catalog"))
    );
}

#[test]
fn single_loop_errors_when_model_calls_unrequested_tool() {
    let input = workflow_input("change code");
    let run_input = input.clone();
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let apply_patch = test_tool("apply_patch", "Apply patch", ToolSafety::WritesFiles);
    let call = ToolCall::new(
        new_call_id(),
        "apply_patch",
        json!({ "patch": "*** Begin Patch\n*** End Patch" }),
    );
    let mut host = FakeHost::with_responses(vec![tool_call_response(call)])
        .with_tools(vec![read_file.clone(), apply_patch], vec![read_file]);

    let error = CodingSingleLoopWorkflow::default()
        .run(run_input, &mut host)
        .expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("single_loop model requested tool 'apply_patch' that was not present")
    );
    assert_no_executed_calls(&host);
}

#[test]
fn single_loop_final_errors_when_model_calls_tool() {
    let input = workflow_input("change code");
    let read_file = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let call = ToolCall::new(new_call_id(), "read_file", json!({ "path": "src/lib.rs" }));
    let mut host = FakeHost::with_responses(vec![tool_call_response(call)])
        .with_tools(vec![read_file.clone()], vec![read_file]);

    let error = run_single_loop(input, &mut host, 0).expect_err("workflow must fail");

    assert!(
        error
            .message
            .as_str()
            .contains("single_loop_final model requested tool 'read_file' that was not present")
    );
    assert_no_executed_calls(&host);
}

#[test]
fn stop_during_nonstreaming_sample_discards_late_reply_before_checkpoint() {
    use std::sync::{Arc, atomic::AtomicBool};

    let stop = Arc::new(AtomicBool::new(false));
    let stop_from_model = Arc::clone(&stop);
    let mut host = FakeHost {
        cancelled: Some(stop),
        observe_rows: Some(Box::new(move |phase, _| {
            if phase == "model" {
                stop_from_model.store(true, Ordering::SeqCst);
            }
        })),
        ..FakeHost::default()
    };

    let failure = CodingSingleLoopWorkflow::default()
        .run(
            workflow_input("stop while provider is completing"),
            &mut host,
        )
        .expect_err("a late answer cannot finish a stopped turn");
    assert_eq!(failure.message.as_str(), "turn canceled by client");
    assert_eq!(host.requests.lock().unwrap().len(), 1);
    let events = host.events.lock().unwrap();
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::ModelResponseReceived { .. } | Event::TurnFinished { .. }
    )));
    let checkpoints = host.checkpoints.lock().unwrap();
    assert!(
        checkpoints.iter().all(|checkpoint| checkpoint
            .history
            .new_messages
            .iter()
            .all(|message| message.role != MessageRole::Assistant)),
        "the late assistant reply must not be written to history"
    );
}
