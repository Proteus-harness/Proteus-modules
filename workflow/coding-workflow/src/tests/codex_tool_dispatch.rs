use super::*;

#[test]
fn validated_batch_skips_streamed_calls_and_keeps_remaining_arguments_in_order() {
    let calls = ["first", "second", "third", "fourth"]
        .map(|id| ToolCall::new(id, "read_file", json!({"path": id})));
    let messages: Vec<_> = calls
        .iter()
        .map(|call| tool_call_response(call.clone()).messages.remove(0))
        .collect();
    let streamed = messages[0].clone();
    let response =
        CanonicalModelResponse::from_messages(messages, calls.to_vec(), FinishReason::ToolCalls);
    let read = test_tool("read_file", "read", ToolSafety::ReadOnly);
    let mut host =
        FakeHost::with_responses(vec![response]).with_tools(vec![read.clone()], vec![read]);
    host.stream_items.lock().unwrap().push_back(
        proteus_contracts::contracts::WorkflowModelStreamItem::MessageCompleted {
            message: streamed,
        },
    );
    let output = CodingCodexLoopWorkflow
        .run(workflow_input("read"), &mut host)
        .unwrap();
    assert_eq!(host.executed_calls.lock().unwrap().as_slice(), calls);
    assert_eq!(output.new_messages.len(), 9);
    for (row, call) in output.new_messages[4..8].iter().zip(&calls) {
        assert_eq!(row.tool_call_id.as_ref(), Some(&call.id));
    }
}

fn shell_call() -> ToolCall {
    ToolCall::new(
        "patch-call",
        "shell",
        json!({"command": "apply_patch <<'PATCH'\n*** Begin Patch\n*** Add File: proof\n+ok\n*** End Patch\nPATCH"}),
    )
}

fn host_for(call: ToolCall, selected: Vec<ToolSpec>) -> FakeHost {
    FakeHost::with_responses(vec![tool_call_response(call)]).with_tools(
        vec![
            test_tool("shell", "Shell", ToolSafety::RunsCommands),
            test_tool("apply_patch", "Patch", ToolSafety::WritesFiles),
        ],
        selected,
    )
}

#[test]
fn codex_keeps_model_call_and_declares_the_adapted_execution_once() {
    let call = shell_call();
    // The target is not model-visible, but the host must still decide its
    // policy/safety outcome; only the ORIGINAL call requires model visibility.
    let mut host = host_for(
        call.clone(),
        vec![test_tool("shell", "Shell", ToolSafety::RunsCommands)],
    );
    CodingCodexLoopWorkflow
        .run(workflow_input("patch"), &mut host)
        .unwrap();
    let executed = host.executed_calls.lock().unwrap();
    assert_eq!(executed.len(), 1);
    assert_eq!(executed[0].name, "apply_patch");
    assert_eq!(
        executed[0].args,
        json!({"patch": "*** Begin Patch\n*** Add File: proof\n+ok\n*** End Patch"})
    );
    assert_eq!(executed[0].id, call.id);
    let checkpoints = host.checkpoints.lock().unwrap();
    assert_eq!(checkpoints[0].tool_results[0].execution_call, executed[0]);
    let requests = host.requests.lock().unwrap();
    let original = requests[1]
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .find_map(|p| match &p.payload {
            ContentPart::ToolCall { call } => Some(call),
            _ => None,
        })
        .unwrap();
    assert_eq!(original, &call);
}

#[test]
fn hidden_shell_is_not_adapted_into_a_visible_patch_tool() {
    let call = shell_call();
    let mut host = host_for(
        call,
        vec![test_tool("apply_patch", "Patch", ToolSafety::WritesFiles)],
    );
    CodingCodexLoopWorkflow
        .run(workflow_input("patch"), &mut host)
        .unwrap();
    assert!(host.executed_calls.lock().unwrap().is_empty());
    assert!(host.checkpoints.lock().unwrap()[0].tool_results.is_empty());
    assert!(host.requests.lock().unwrap()[1].messages.iter().flat_map(|m| &m.parts).any(|p| {
        matches!(&p.payload, ContentPart::ToolResult { result } if result.error.as_deref() == Some("unsupported call: shell"))
    }));
}

#[test]
fn ordinary_workflow_does_not_apply_codex_command_adaptation() {
    let call = shell_call();
    let mut host = host_for(
        call.clone(),
        vec![
            test_tool("shell", "Shell", ToolSafety::RunsCommands),
            test_tool("apply_patch", "Patch", ToolSafety::WritesFiles),
        ],
    );
    CodingSingleLoopWorkflow::default()
        .run(workflow_input("patch"), &mut host)
        .unwrap();
    assert_eq!(*host.executed_calls.lock().unwrap(), vec![call]);
}

#[test]
fn invalid_raw_shell_arguments_are_not_repaired_by_patch_adaptation() {
    let call = shell_call().with_raw_arguments("{ invalid");
    let mut host = host_for(
        call.clone(),
        vec![test_tool("shell", "Shell", ToolSafety::RunsCommands)],
    );
    CodingCodexLoopWorkflow
        .run(workflow_input("patch"), &mut host)
        .unwrap();
    assert_eq!(*host.executed_calls.lock().unwrap(), vec![call]);
}

#[test]
fn codex_batch_preserves_rejections_between_checkpointed_calls() {
    let visible = test_tool("fixture_read", "Read-only fixture", ToolSafety::ReadOnly)
        .with_parallel_tool_calls(true);
    let calls: Vec<_> = [
        ("rejected-first", "unlisted"),
        ("accepted-a", "fixture_read"),
        ("rejected-middle-a", "unlisted"),
        ("rejected-middle-b", "unlisted"),
        ("accepted-b", "fixture_read"),
        ("rejected-last", "unlisted"),
    ]
    .into_iter()
    .map(|(id, name)| ToolCall::new(id, name, json!({"path":"fixture.txt"})))
    .collect();
    let reply = CanonicalModelResponse::new(
        CanonicalMessage::new(
            MessageRole::Assistant,
            calls
                .iter()
                .cloned()
                .map(|call| ContentPart::ToolCall { call })
                .collect(),
        ),
        calls.clone(),
        FinishReason::ToolCalls,
    );
    let mut host =
        FakeHost::with_responses(vec![reply]).with_tools(vec![visible.clone()], vec![visible]);
    let output = CodingCodexLoopWorkflow
        .run(workflow_input("record inert fixture"), &mut host)
        .unwrap();
    let checkpoints = host.checkpoints.lock().unwrap();
    let bound = checkpoints[0]
        .tool_results
        .iter()
        .map(|b| &b.execution_call)
        .collect::<Vec<_>>();
    assert_eq!(bound, [&calls[1], &calls[4]]);
    assert_eq!(
        *host.executed_calls.lock().unwrap(),
        [calls[1].clone(), calls[4].clone()]
    );
    let results: Vec<_> = output
        .new_messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match &p.payload {
            ContentPart::ToolResult { result } => Some((result.call_id.as_str(), result.ok)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        calls
            .iter()
            .map(|c| (c.id.as_str(), c.name == "fixture_read"))
            .collect::<Vec<_>>()
    );
}
