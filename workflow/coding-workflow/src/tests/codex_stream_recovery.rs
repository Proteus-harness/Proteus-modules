use super::*;
use proteus_contracts::model_standard::{ModelFailure, ModelFailureKind};

#[test]
fn codex_stream_retry_budget_is_per_sampling_request_and_preserves_progress() {
    for kind in [
        ModelFailureKind::StreamDisconnected,
        ModelFailureKind::Retryable {
            retry_delay_ms: None,
        },
        ModelFailureKind::Retryable {
            retry_delay_ms: Some(0),
        },
    ] {
        let mut input = workflow_input("read and explain");
        input.config = json!({"stream_max_retries": 1});
        let call = ToolCall::new(new_call_id(), "read_file", json!({"path": "src/lib.rs"}));
        let read = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
        let first = CanonicalMessage::text(MessageRole::Assistant, "first progress")
            .with_phase(MessagePhase::Commentary);
        let second = CanonicalMessage::text(MessageRole::Assistant, "second progress")
            .with_phase(MessagePhase::Commentary);
        let mut host = FakeHost::with_responses(vec![tool_call_response(call.clone())])
            .with_tools(vec![read.clone()], vec![read]);
        *host.model_failures.lock().unwrap() = VecDeque::from([
            (1, sample_failure(kind, first.clone())),
            (3, sample_failure(kind, second.clone())),
        ]);

        let output: WorkflowModuleOutput = CodingCodexLoopWorkflow
            .run(input.clone(), &mut host)
            .expect("each successful sampling request resets the stream budget");
        let requests = host.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for (pair, progress) in requests.chunks_exact(2).zip([&first, &second]) {
            let mut expected = pair[0].clone();
            expected.messages.push(progress.clone());
            assert_eq!(pair[1], expected);
        }
        assert_eq!(host.executed_calls.lock().unwrap().as_slice(), &[call]);
        assert_eq!(
            host.compactions.lock().unwrap().len(),
            2,
            "no extra compaction phase on reconnect"
        );
        for progress in [&first, &second] {
            assert_eq!(
                output
                    .new_messages
                    .iter()
                    .filter(|m| *m == progress)
                    .count(),
                1
            );
            assert_eq!(
                requests[3]
                    .messages
                    .iter()
                    .filter(|m| *m == progress)
                    .count(),
                1
            );
            assert!(
                host.checkpoints
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|checkpoint| checkpoint.history.new_messages.contains(progress))
            );
        }
    }
}

#[test]
fn codex_stream_completed_items_do_not_reset_the_retry_budget() {
    let mut input = workflow_input("explain");
    input.config = json!({"stream_max_retries": 1});
    let first = CanonicalMessage::text(MessageRole::Assistant, "first");
    let second = CanonicalMessage::text(MessageRole::Assistant, "second");
    let terminal = sample_failure(
        ModelFailureKind::Retryable {
            retry_delay_ms: Some(0),
        },
        second.clone(),
    );
    let mut host = FakeHost::default();
    *host.model_failures.lock().unwrap() =
        VecDeque::from([(1, disconnected(first.clone())), (2, terminal.clone())]);
    let failure = CodingCodexLoopWorkflow
        .run(input.clone(), &mut host)
        .expect_err("completed messages must not grant another retry");
    assert_eq!(host.requests.lock().unwrap().len(), 2);
    assert_eq!(failure.model_failure, terminal.model_failure);
    assert_eq!(failure.history.unwrap().new_messages, vec![first, second]);
}

#[test]
fn codex_stream_retry_requires_the_typed_cause_and_can_be_disabled() {
    for (kind, retries) in [
        (ModelFailureKind::StreamDisconnected, 0),
        (
            ModelFailureKind::Retryable {
                retry_delay_ms: Some(0),
            },
            0,
        ),
        (ModelFailureKind::Other, 5),
        (ModelFailureKind::Interrupted, 5),
        (ModelFailureKind::SessionBudgetExceeded, 5),
        (ModelFailureKind::ContextWindowExceeded, 5),
    ] {
        let mut input = workflow_input("explain");
        input.config = json!({"stream_max_retries": retries});
        let expected = ModelFailure::new(kind, "sse transport error: same text");
        let mut host = FakeHost::default()
            .with_model_failure(1, ProcessModuleError::from_model_failure(expected.clone()));
        let failure = CodingCodexLoopWorkflow
            .run(input.clone(), &mut host)
            .expect_err("no retry");
        assert_eq!(host.requests.lock().unwrap().len(), 1);
        assert_eq!(failure.model_failure, Some(expected));
    }
}

fn disconnected(message: CanonicalMessage) -> ProcessModuleError {
    sample_failure(ModelFailureKind::StreamDisconnected, message)
}

fn sample_failure(kind: ModelFailureKind, message: CanonicalMessage) -> ProcessModuleError {
    ProcessModuleError::from_model_failure(
        ModelFailure::new(kind, "sample failed").with_completed_messages(vec![message]),
    )
}

#[test]
fn completed_tools_are_drained_before_terminal_model_failure() {
    for kind in [
        ModelFailureKind::StreamDisconnected,
        ModelFailureKind::Retryable {
            retry_delay_ms: None,
        },
        ModelFailureKind::Other,
    ] {
        let mut input = workflow_input("read then handle failure");
        input.config = json!({"stream_max_retries": 0});
        let call = ToolCall::new("completed_call", "read_file", json!({"path": "src/lib.rs"}));
        let message = tool_call_response(call.clone()).messages.remove(0);
        let read = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
        let expected = ModelFailure::new(kind, "terminal sample error")
            .with_completed_messages(vec![message.clone()]);
        let mut host = FakeHost::default()
            .with_tools(vec![read.clone()], vec![read])
            .with_model_failure(1, ProcessModuleError::from_model_failure(expected.clone()));
        let failure = CodingCodexLoopWorkflow
            .run(input.clone(), &mut host)
            .unwrap_err();
        assert_eq!(failure.model_failure, Some(expected));
        assert_eq!(
            host.executed_calls.lock().unwrap().as_slice(),
            &[call.clone()]
        );
        let history = failure.history.unwrap().new_messages;
        assert_eq!(history[0], message);
        assert!(
            matches!(&history[1].parts[0].payload, ContentPart::ToolResult { result } if result.call_id == call.id)
        );
        assert_eq!(
            host.checkpoints.lock().unwrap()[0].tool_results[0].execution_call,
            call
        );
        assert_eq!(host.requests.lock().unwrap().len(), 1);
    }
}

#[test]
fn reconnect_before_cursor_restores_initial_and_follow_up_history() {
    let mut input = workflow_input("read once");
    input.config = json!({"stream_max_retries": 1});
    let call = ToolCall::new(new_call_id(), "read_file", json!({"path": "src/lib.rs"}));
    let read = test_tool("read_file", "Read file", ToolSafety::ReadOnly);
    let mut host = FakeHost::with_responses(vec![tool_call_response(call.clone())])
        .with_tools(vec![read.clone()], vec![read]);
    host.fail_before_cursor = true;
    let error = ProcessModuleError::from_model_failure(ModelFailure::new(
        ModelFailureKind::Retryable {
            retry_delay_ms: Some(0),
        },
        "stream unavailable",
    ));
    *host.model_failures.lock().unwrap() = VecDeque::from([(1, error.clone()), (3, error)]);
    let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[2], requests[3]);
    assert_eq!(host.executed_calls.lock().unwrap().as_slice(), &[call]);
    let results = |rows: &[CanonicalMessage]| {
        rows.iter()
            .flat_map(|m| &m.parts)
            .filter(|part| matches!(&part.payload, ContentPart::ToolResult { .. }))
            .count()
    };
    assert_eq!(results(&requests[3].messages), 1);
    assert_eq!(results(&output.new_messages), 1);
}

#[test]
fn stop_during_terminal_stream_wait_keeps_accepted_progress_without_late_answer() {
    use proteus_contracts::contracts::WorkflowModelStreamItem;
    use std::sync::{Arc, atomic::AtomicBool};
    let input = workflow_input("explain");
    let progress = CanonicalMessage::text(MessageRole::Assistant, "accepted progress")
        .with_phase(MessagePhase::Commentary);
    let terminal = CanonicalMessage::text(MessageRole::Assistant, "late terminal answer");
    let mut host = FakeHost {
        cancelled: Some(Arc::new(AtomicBool::new(false))),
        cancel_on_stream_terminal: true,
        ..FakeHost::default()
    };
    host.responses
        .get_mut()
        .unwrap()
        .push_back(CanonicalModelResponse::new(
            terminal,
            Vec::new(),
            FinishReason::Stop,
        ));
    host.stream_items
        .get_mut()
        .unwrap()
        .push_back(WorkflowModelStreamItem::MessageCompleted {
            message: progress.clone(),
        });

    let failure = CodingCodexLoopWorkflow.run(input, &mut host).unwrap_err();
    assert_eq!(failure.message, "turn canceled by client");
    assert_eq!(
        failure.history.unwrap().new_messages,
        vec![progress.clone()]
    );
    assert_eq!(host.requests.lock().unwrap().len(), 1);
    let checkpoints = host.checkpoints.lock().unwrap();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].history.new_messages, vec![progress]);
    assert!(host.checkpoints_at_finish.lock().unwrap().is_empty());
}

#[test]
fn rejected_stream_starts_do_not_recount_model_request_history() {
    use crate::token_accounting::REQUEST_ESTIMATES;
    let mut input = workflow_input("explain the build");
    input.config = json!({"stream_max_retries": 2});
    let user = input.history.pop().unwrap();
    input.history = (0..5_000)
        .map(|_| CanonicalMessage::text(MessageRole::Assistant, "earlier project detail"))
        .chain([user])
        .collect();
    let mut host = FakeHost {
        fail_before_cursor: true,
        ..FakeHost::default()
    };
    let failure = || {
        ProcessModuleError::from_model_failure(ModelFailure::new(
            ModelFailureKind::Retryable {
                retry_delay_ms: Some(0),
            },
            "stream not admitted",
        ))
    };
    *host.model_failures.lock().unwrap() = VecDeque::from([(1, failure()), (2, failure())]);
    REQUEST_ESTIMATES.with(|count| count.set(0));
    let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
    assert_eq!(output.output.text, "done");
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0], requests[2]);
    assert_eq!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::TokenUsageUpdated { .. }))
            .count(),
        1
    );
    REQUEST_ESTIMATES.with(|count| assert_eq!(count.get(), 1));
}
