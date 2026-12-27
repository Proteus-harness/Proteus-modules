use super::*;
use crate::scaffold::{PersistentRepair, TurnScaffold};
use proteus_contracts::contracts::{
    ContextPreparationTarget, WorkflowCheckpointAck, WorkflowContinuation, WorkflowHistoryUpdate,
};

#[test]
fn host_borrows_one_base_across_context_sampling_results_and_retries() {
    use proteus_contracts::model_standard::{ModelFailure, ModelFailureKind};
    for streaming in [true, false] {
        let mut input = workflow_input("continue");
        input.history.reserve_exact(12);
        let old = CanonicalMessage::text(MessageRole::Assistant, "accepted")
            .with_metadata(json!({"payload": "x".repeat(128 * 1024)}));
        let metadata = old.metadata["payload"].as_str().unwrap().as_ptr() as usize;
        input.history.insert(0, old);
        let base = input.history.as_ptr() as usize;
        let read = test_tool("read", "read", ToolSafety::ReadOnly);
        let call = ToolCall::new("read-1", "read", json!({}));
        let tool = ToolResult::ok(call.id.clone(), "result".repeat(32 * 1024));
        let payload = tool.output.as_ptr() as usize;
        let mut host = FakeHost::with_responses(vec![tool_call_response(call)])
            .with_tools(vec![read.clone()], vec![read])
            .with_tool_results(vec![tool]);
        host.observe_rows = Some(Box::new(move |stage, rows| {
            if stage == "checkpoint" {
                assert!(rows.iter().all(|row| row.role != MessageRole::User));
            } else {
                assert_eq!(rows.as_ptr() as usize, base, "{stage}");
                let old = rows
                    .iter()
                    .find(|row| row.metadata.get("payload").is_some())
                    .unwrap();
                assert_eq!(
                    old.metadata["payload"].as_str().unwrap().as_ptr() as usize,
                    metadata
                );
            }
            for part in rows.iter().flat_map(|row| &row.parts) {
                if let ContentPart::ToolResult { result } = &part.payload {
                    assert_eq!(result.output.as_ptr() as usize, payload, "{stage}");
                }
            }
        }));
        let output = if streaming {
            input.config = json!({"stream_max_retries": 1});
            host = host.with_model_failure(
                2,
                ProcessModuleError::from_model_failure(ModelFailure::new(
                    ModelFailureKind::Retryable {
                        retry_delay_ms: Some(0),
                    },
                    "retry",
                )),
            );
            CodingCodexLoopWorkflow.run(input, &mut host).unwrap()
        } else {
            CodingSingleLoopWorkflow::default()
                .run(input, &mut host)
                .unwrap()
        };
        assert_eq!(
            host.requests.lock().unwrap().len(),
            if streaming { 3 } else { 2 }
        );
        assert_eq!(output.new_messages.len(), 3);
        let ContentPart::ToolResult { result } = &output.new_messages[1].parts[0].payload else {
            panic!("tool result")
        };
        assert_eq!(result.output.as_ptr() as usize, payload);
    }
}

#[test]
fn changed_candidate_is_split_in_place_and_rejection_restores_the_original_delta() {
    let mut input = workflow_input("continue");
    let (mut messages, report) = candidate(&input);
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin(&mut host, &mut input).unwrap();
    let accepted = turn.model_snapshot();
    messages.insert(1, accepted[0].clone());
    let replacement = messages.as_ptr() as usize;
    host.observe_rows = Some(Box::new(move |stage, rows| {
        if stage == "replacement" {
            assert_eq!(rows.as_ptr() as usize, replacement);
            assert_eq!(rows.len(), 2);
        }
    }));
    turn.apply_compaction_report(
        Some(report),
        None,
        &mut messages,
        PersistentRepair::ReplaceAfter,
    )
    .unwrap();
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        messages: Vec::new(),
        revision: Some(3),
        history: WorkflowHistoryUpdate::new(Vec::new()),
    });
    assert!(turn.checkpoint(&host, &[]).is_err());
    assert_eq!(turn.model_snapshot(), accepted);
    assert_eq!(turn.persistent_messages, accepted[1..]);
    assert!(
        turn.failure(ProcessModuleError::new("cancelled"))
            .history
            .is_none()
    );
}

fn candidate(
    input: &WorkflowModuleInput,
) -> (
    Vec<CanonicalMessage>,
    proteus_contracts::domain::HistoryCompactionReport,
) {
    let messages = vec![
        CanonicalMessage::text(MessageRole::User, "summary"),
        input.history.last().unwrap().clone(),
    ];
    let material = ContextPreparationInput::new(input.history.clone(), None);
    let output = proteus_contracts::contracts::ContextPreparationOutput::changed(
        messages.clone(),
        Some("summary".to_owned()),
    );
    (
        messages,
        proteus_contracts::domain::HistoryCompactionReport::from_context_preparation_output(
            &material, &output,
        ),
    )
}

#[test]
fn rejected_preparation_never_escapes_through_failure_or_terminal_output() {
    for pending in [true, false] {
        for repair in [PersistentRepair::Rebuild, PersistentRepair::ReplaceAfter] {
            assert_rejected_preparation_restores_history(repair, pending);
        }
    }
}

fn assert_rejected_preparation_restores_history(repair: PersistentRepair, pending: bool) {
    let mut input = workflow_input("continue");
    let (mut messages, report) = candidate(&input);
    let mut host = FakeHost {
        checkpoint_failure: Some(ProcessModuleError::new("stale revision")),
        ..FakeHost::default()
    };
    let mut turn = TurnScaffold::begin_without_context(&mut host, &mut input).unwrap();
    let accepted_progress =
        CanonicalMessage::text(MessageRole::Assistant, "prior progress ".repeat(16 * 1024));
    turn.persistent_messages.push(accepted_progress.clone());
    let model_rows = turn.with_model(|rows| rows.as_ptr());
    let persistent_rows = turn.persistent_messages.as_ptr();
    let target = ContextPreparationTarget {
        execution_id: input.runtime.execution_id,
        revision: 1,
    };
    turn.apply_compaction_report(Some(report), Some(target.clone()), &mut messages, repair)
        .unwrap();
    assert!(turn.finish(&mut host, "done".into(), json!({})).is_err());
    if pending {
        let pending_failure = turn.failure(ProcessModuleError::new("cancelled before checkpoint"));
        let history = pending_failure.history.unwrap();
        assert_eq!(history.new_messages, vec![accepted_progress]);
        assert!(history.history_replacement.is_none());
        return;
    }
    assert!(turn.checkpoint(&host, &[]).is_err());
    assert_eq!(turn.with_model(|rows| rows.as_ptr()), model_rows);
    assert_eq!(turn.persistent_messages.as_ptr(), persistent_rows);
    let failure = turn.failure(ProcessModuleError::new("failed"));
    let history = failure.history.unwrap();
    assert_eq!(history.new_messages, vec![accepted_progress]);
    assert!(history.history_replacement.is_none());
    assert!(!history.compactions.iter().any(|report| report.changed));
    // Only the rejected candidate carried the attempted summary.
    assert_eq!(
        host.checkpoints.lock().unwrap()[0].history.compactions[0]
            .summary
            .as_deref(),
        Some("summary")
    );
    assert_eq!(
        host.checkpoints.lock().unwrap()[0].preparation_target,
        Some(target)
    );
}

#[test]
fn root_acknowledgement_adopts_host_history_and_retains_request_context() {
    let mut input = workflow_input("continue");
    let current_user = input.history[0].clone();
    let (mut messages, report) = candidate(&input);
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin(&mut host, &mut input).unwrap();
    let context = turn.with_model(|rows| rows[0].clone());
    messages.insert(1, context.clone());
    let target = ContextPreparationTarget {
        execution_id: input.runtime.execution_id,
        revision: 3,
    };
    let steering = CanonicalMessage::text(MessageRole::User, "newly delivered steering");
    let accepted = vec![messages[0].clone(), current_user, steering.clone()];
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        history: WorkflowHistoryUpdate::new(vec![steering])
            .with_history_replacement(accepted[..2].to_vec())
            .with_compactions(vec![report.clone()]),
        messages: accepted.clone(),
        revision: Some(4),
    });
    let expected_model = vec![
        messages[0].clone(),
        context,
        messages[2].clone(),
        accepted[2].clone(),
    ];
    turn.apply_compaction_report(
        Some(report.clone()),
        Some(target),
        &mut messages,
        PersistentRepair::Rebuild,
    )
    .unwrap();
    turn.checkpoint(&host, &[]).unwrap();
    assert_eq!(turn.persistent_messages, accepted);
    assert_eq!(turn.model_snapshot(), expected_model);
    let progress = turn.history_update().unwrap().unwrap();
    assert_eq!(
        progress.history_replacement.as_deref(),
        Some(&accepted[..2])
    );
    assert_eq!(progress.new_messages, accepted[2..]);
    assert_eq!(progress.compactions, [report]);
    // A tool can settle while a streaming checkpoint is acknowledged. The
    // accepted result must retire its reserved binding before the later join.
    let call = ToolCall::new("ack-race", "read", json!({}));
    let assistant = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ToolCall { call: call.clone() }],
    );
    turn.persistent_messages.push(assistant);
    turn.checkpoint(&host, std::slice::from_ref(&call)).unwrap();
    let binding = host
        .checkpoints
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .tool_results[0]
        .clone();
    let result =
        ToolResult::ok(call.id.clone(), "accepted result").with_metadata(json!({"duration_ms":42}));
    let canonical_result = binding.message(result.clone());
    let mut ack_messages = turn.persistent_messages.clone();
    ack_messages.push(canonical_result.clone());
    let mut progress = turn.history_update().unwrap().unwrap();
    progress.new_messages.push(canonical_result);
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        history: progress,
        messages: ack_messages.clone(),
        revision: Some(6),
    });
    turn.checkpoint(&host, &[]).unwrap();
    let mut joined = result.clone();
    joined.metadata["duration_ms"] = json!(0);
    turn.append_tool_result(joined).unwrap();
    assert_eq!(
        turn.persistent_messages, ack_messages,
        "joined result keeps the acknowledged reserved identity"
    );
    let mut wrong = result;
    wrong.output = "different outcome".into();
    assert!(turn.append_tool_result(wrong).is_err());
    turn.checkpoint(&host, &[]).unwrap();
    assert!(
        host.checkpoints
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .tool_results
            .is_empty(),
        "completed ACK binding cannot be declared again"
    );
    turn.finish(&mut host, "done".into(), json!({})).unwrap();
    assert_eq!(turn.model_len(), 0);
}

#[test]
fn continuation_adopts_candidate_and_keeps_boundary_after_releasing_duplicate_payloads() {
    for boundary in [None, Some(0), Some(1), Some(3)] {
        let mut input = workflow_input("continue");
        let current_user_message_id = input.history[0].id;
        let progress = CanonicalMessage::text(MessageRole::Assistant, "accepted progress");
        input.history.push(progress.clone());
        let original = input.history.clone();
        let (_, report) = candidate(&input);
        let mut history = WorkflowHistoryUpdate::new(vec![progress.clone()])
            .with_compactions(vec![report.clone()]);
        history.history_replacement =
            boundary.map(|len| original.iter().cycle().take(len).cloned().collect());
        input.runtime.continuation = Some(WorkflowContinuation {
            attempt: 1,
            reason: "continue candidate".into(),
            current_user_message_id,
            history,
        });
        let mut host = FakeHost::default();
        let mut turn = TurnScaffold::begin_without_context(&mut host, &mut input).unwrap();
        let continuation = input.runtime.continuation.as_ref().unwrap();
        assert_eq!(
            continuation.current_user_message_id,
            current_user_message_id
        );
        assert_eq!(continuation.attempt, 1);
        assert_eq!(continuation.reason, "continue candidate");
        assert_eq!(continuation.history.new_messages.capacity(), 0);
        assert!(continuation.history.history_replacement.is_none());
        assert_eq!(continuation.history.compactions.capacity(), 0);
        assert_eq!(turn.persistent_messages, original);
        assert_eq!(turn.model_snapshot(), original);

        let actual = turn.history_update();
        match boundary {
            None => assert_eq!(
                actual.unwrap().unwrap(),
                WorkflowHistoryUpdate::new(vec![progress]).with_compactions(vec![report])
            ),
            Some(len) if len <= original.len() => assert_eq!(
                actual.unwrap().unwrap(),
                WorkflowHistoryUpdate::new(original[len..].to_vec())
                    .with_history_replacement(original[..len].to_vec())
                    .with_compactions(vec![report])
            ),
            Some(_) => assert_eq!(
                actual.unwrap_err().message,
                "workflow history replacement boundary is beyond persistent history"
            ),
        }
    }
}

#[test]
fn detached_acknowledgement_does_not_replace_full_initial_history_with_partial_projection() {
    let mut input = workflow_input("continue");
    let older = CanonicalMessage::text(MessageRole::User, "older input");
    input.history.insert(0, older);
    let original = input.history.clone();
    let original_storage = input.history.as_ptr();
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin_without_context(&mut host, &mut input).unwrap();
    assert!(input.history.is_empty());
    assert_eq!(turn.persistent_messages.as_ptr(), original_storage);
    assert_eq!(turn.with_model(|rows| rows.as_ptr()), original_storage);
    assert_eq!(turn.persistent_messages, original);
    assert_eq!(turn.model_snapshot(), original);

    // A prompt-only change cannot leak into the persistent projection.
    let prompt_only = CanonicalMessage::text(MessageRole::User, "request-only fixture");
    turn.append_private([prompt_only.clone()]);
    assert_eq!(turn.model_snapshot().last(), Some(&prompt_only));
    assert_eq!(turn.persistent_messages, original);

    turn.checkpoint(&host, &[]).unwrap();
    assert!(host.checkpoints.lock().unwrap().is_empty());
    let progress = CanonicalMessage::text(MessageRole::Assistant, "progress");
    turn.persistent_messages.push(progress.clone());
    let before = turn.persistent_messages.clone();
    turn.checkpoint(&host, &[]).unwrap();
    assert_eq!(turn.persistent_messages, before);
    assert_eq!(
        turn.model_snapshot(),
        [original, vec![prompt_only, progress.clone()]].concat()
    );
    let checkpoints = host.checkpoints.lock().unwrap();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(
        checkpoints[0].history,
        WorkflowHistoryUpdate::new(vec![progress])
    );
    assert!(checkpoints[0].tool_results.is_empty());
    assert!(checkpoints[0].preparation_target.is_none());
}

#[test]
fn rejected_checkpoint_keeps_reports_for_retry_and_detached_ack() {
    let mut input = workflow_input("continue");
    let (_, report) = candidate(&input);
    let progress = CanonicalMessage::text(MessageRole::Assistant, "progress");
    let history = WorkflowHistoryUpdate::new(vec![progress.clone()]).with_compactions(vec![report]);
    input.runtime.continuation = Some(WorkflowContinuation {
        attempt: 2,
        reason: "resume".into(),
        current_user_message_id: input.history[0].id,
        history: history.clone(),
    });
    input.history.push(progress);
    let mut host = FakeHost {
        checkpoint_failure: Some(ProcessModuleError::new("cancelled")),
        ..FakeHost::default()
    };
    let mut turn = TurnScaffold::begin_without_context(&mut host, &mut input).unwrap();
    assert!(turn.checkpoint(&host, &[]).is_err());
    assert_eq!(turn.history_update().unwrap().as_ref(), Some(&history));
    host.checkpoint_failure = None;
    turn.checkpoint(&host, &[]).unwrap();
    assert_eq!(turn.history_update().unwrap().as_ref(), Some(&history));
    let checkpoints = host.checkpoints.lock().unwrap();
    assert_eq!(checkpoints.len(), 2);
    assert!(checkpoints.iter().all(|sent| sent.history == history));
}

#[test]
fn checkpoint_restores_a_full_replacement_before_retry_and_append() {
    let mut input = workflow_input("continue");
    let history =
        WorkflowHistoryUpdate::new(Vec::new()).with_history_replacement(input.history.clone());
    input.runtime.continuation = Some(WorkflowContinuation {
        attempt: 2,
        reason: "resume".into(),
        current_user_message_id: input.history[0].id,
        history: history.clone(),
    });
    let mut host = FakeHost {
        checkpoint_failure: Some(ProcessModuleError::new("cancelled")),
        ..FakeHost::default()
    };
    let mut turn = TurnScaffold::begin_without_context(&mut host, &mut input).unwrap();
    let original = turn.persistent_messages.as_ptr();
    assert!(turn.checkpoint(&host, &[]).is_err());
    assert_eq!(turn.history_update().unwrap().as_ref(), Some(&history));
    assert_eq!(turn.persistent_messages.as_ptr(), original);
    host.checkpoint_failure = None;
    turn.checkpoint(&host, &[]).unwrap();
    assert_eq!(turn.persistent_messages.as_ptr(), original);
    let next = CanonicalMessage::text(MessageRole::Assistant, "progress");
    turn.persistent_messages.push(next.clone());
    turn.checkpoint(&host, &[]).unwrap();
    let checkpoints = host.checkpoints.lock().unwrap();
    assert_eq!(checkpoints[0].history, history);
    assert_eq!(checkpoints[1].history, history);
    assert_eq!(
        checkpoints[2].history.history_replacement,
        history.history_replacement
    );
    assert_eq!(checkpoints[2].history.new_messages, [next]);
}

#[test]
fn task_receipt_borrows_the_original_prompt_and_restores_it_on_every_exit() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    for exit in 0..3 {
        let mut input = workflow_input(&"Проверь этот текст\n".repeat(8_000));
        let original = input.task.clone();
        let prompt = input.task.text.as_ptr() as usize;
        let history = input.history.as_ptr();
        let mut host = FakeHost {
            observe_event: Some(Box::new(move |event| {
                let Event::TaskReceived { task } = event else {
                    panic!("unexpected event at the opening boundary");
                };
                assert_eq!(task.text.as_ptr() as usize, prompt, "must not copy prompt");
                assert_eq!(task, &original);
                match exit {
                    0 => Ok(()),
                    1 => Err(ProcessModuleError::new("fixture emit failed")),
                    _ => panic!("fixture host panicked"),
                }
            })),
            ..Default::default()
        };
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            TurnScaffold::begin_persistent(&mut host, &mut input)
        }));
        assert_eq!(input.task.text.as_ptr() as usize, prompt);
        match exit {
            0 => {
                assert!(outcome.unwrap().is_ok());
                assert!(matches!(
                    host.events.lock().unwrap().as_slice(),
                    [Event::TaskReceived { task }] if task == &input.task
                ));
            }
            1 => {
                let error = outcome.unwrap().err().expect("callback failure preserved");
                assert_eq!(error.message, "fixture emit failed");
                assert_eq!(input.history.as_ptr(), history);
            }
            _ => {
                let payload = outcome.err().expect("fixture host unwind");
                assert_eq!(
                    payload.downcast_ref::<&str>(),
                    Some(&"fixture host panicked")
                );
                assert_eq!(input.history.as_ptr(), history);
            }
        }
    }
}

#[test]
fn rejected_user_anchor_leaves_owned_input_history_untouched() {
    let role = CanonicalMessage::text(MessageRole::Assistant, "continue");
    let text = CanonicalMessage::text(MessageRole::User, "different text");
    for history in [vec![], vec![role], vec![text]] {
        let mut input = workflow_input("continue");
        input.history = history;
        let original = input.history.clone();
        let storage = input.history.as_ptr();
        let mut host = FakeHost::default();
        let error = TurnScaffold::begin_without_context(&mut host, &mut input)
            .err()
            .expect("invalid user anchor");
        assert_eq!(
            error.message,
            if original.is_empty() {
                "workflow input has no current user anchor"
            } else {
                "workflow input has no current task user message"
            }
        );
        assert_eq!(input.history, original);
        assert_eq!(input.history.as_ptr(), storage);
        assert!(matches!(
            host.events.lock().unwrap().as_slice(),
            [Event::TaskReceived { task }] if task == &input.task
        ));
        assert!(host.checkpoints.lock().unwrap().is_empty());
    }
}

#[test]
fn root_acknowledgement_moves_context_from_removed_anchor_without_rewriting_its_payload() {
    let mut input = workflow_input("continue");
    let removed = CanonicalMessage::text(MessageRole::User, "removed history");
    input.history.insert(0, removed.clone());
    let current = input.history.last().unwrap().clone();
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin_without_context(&mut host, &mut input).unwrap();
    let make_context = |text| {
        CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Context {
                chunk: proteus_contracts::domain::ContextChunk::new("fixture", text),
            }],
        )
    };
    let before_removed = make_context("before removed");
    let before_current = make_context("before current");
    let trailing = make_context("trailing");
    let progress = CanonicalMessage::text(MessageRole::Assistant, "accepted progress");
    turn.insert_model_rows(0, [before_removed.clone()]);
    turn.insert_model_rows(2, [before_current.clone()]);
    turn.persistent_messages.push(progress.clone());
    turn.append_private([trailing.clone()]);
    let steering = CanonicalMessage::text(MessageRole::User, "new steering");
    let accepted = vec![current.clone(), progress.clone(), steering.clone()];
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        history: WorkflowHistoryUpdate::new(vec![progress.clone(), steering.clone()])
            .with_history_replacement(vec![current.clone()]),
        messages: accepted.clone(),
        revision: Some(2),
    });
    turn.checkpoint(&host, &[]).unwrap();
    assert_eq!(turn.persistent_messages, accepted);
    assert_eq!(
        turn.model_snapshot(),
        vec![
            before_removed,
            before_current,
            current,
            progress,
            steering,
            trailing,
        ]
    );
}

#[test]
fn append_checkpoint_uses_the_first_anchor_in_rebased_acknowledgement() {
    let mut input = workflow_input("continue");
    let current = input.history[0].clone();
    let spacer = CanonicalMessage::text(MessageRole::Assistant, "between");
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin_persistent(&mut host, &mut input).unwrap();
    let final_message = CanonicalMessage::text(MessageRole::Assistant, "finished");
    turn.append_shared_messages([final_message.clone()]);
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        messages: vec![
            CanonicalMessage::text(MessageRole::Assistant, "inserted"),
            current.clone(),
            spacer.clone(),
            current.clone(),
            final_message.clone(),
        ],
        revision: Some(4),
        history: WorkflowHistoryUpdate::new(Vec::new()),
    });
    turn.checkpoint(&host, &[]).unwrap();
    let result = turn.finish(&mut host, "done".into(), json!({})).unwrap();
    assert_eq!(result.new_messages, [spacer, current, final_message]);
}
