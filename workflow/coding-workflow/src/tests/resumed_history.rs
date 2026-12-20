use super::*;
use crate::history::normalize_missing_tool_outputs;
use proteus_contracts::{
    contracts::{WorkflowCheckpointAck, WorkflowHistoryInterruption, WorkflowHistoryUpdate},
    model_standard::PartScope,
};

fn resumed_input(result: Option<ToolResult>) -> WorkflowModuleInput {
    let mut input = workflow_input("continue");
    let current = input.history.pop().unwrap();
    input.history = vec![
        CanonicalMessage::text(MessageRole::User, "previous request"),
        tool_call_response(ToolCall::new(
            "old-call",
            "read_file",
            json!({"path":"old"}),
        ))
        .messages
        .remove(0),
    ];
    if let Some(result) = result {
        input
            .history
            .push(crate::history::tool_result_message(result));
    }
    input.history.push(current);
    input
}

fn results_for<'a>(messages: &'a [CanonicalMessage], id: &str) -> Vec<(&'a ToolResult, PartScope)> {
    messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match &part.payload {
            ContentPart::ToolResult { result } if result.call_id == id => {
                Some((result, part.scope))
            }
            _ => None,
        })
        .collect()
}

fn assert_resumed(workflow: &dyn WorkflowModule, expected_requests: usize) {
    for real_result in [
        None,
        Some(ToolResult::ok("old-call".into(), "known result")),
        Some(ToolResult::error("old-call".into(), "known failure")),
    ] {
        let input = resumed_input(real_result.clone());
        let mut host = FakeHost::default();
        let output: WorkflowModuleOutput = workflow.run(input.clone(), &mut host).unwrap();
        let requests = host.requests.lock().unwrap();
        assert_eq!(requests.len(), expected_requests);
        for request in requests.iter() {
            let results = results_for(&request.messages, "old-call");
            assert_eq!(results.len(), 1, "resumed request must close the old call");
            match &real_result {
                Some(real) => assert_eq!(results[0].0, real),
                None => {
                    assert_eq!(
                        results[0].0,
                        &ToolResult::error("old-call".into(), "aborted")
                    );
                    assert_eq!(results[0].1, PartScope::Request);
                }
            }
        }
        // The recovery must precede context preparation, not only provider encoding.
        for compaction in host.compactions.lock().unwrap().iter() {
            assert_eq!(results_for(&compaction.messages, "old-call").len(), 1);
        }
        assert_no_executed_calls(&host);
        assert!(results_for(&output.new_messages, "old-call").is_empty());
        assert!(output.history_replacement.is_none());
        for checkpoint in host.checkpoints.lock().unwrap().iter() {
            assert!(results_for(&checkpoint.history.new_messages, "old-call").is_empty());
            assert!(checkpoint.history.history_replacement.is_none());
            assert!(checkpoint.tool_results.is_empty());
        }
    }
}

#[test]
fn resumed_single_loop_closes_history_without_recording_a_fake_execution() {
    assert_resumed(&CodingSingleLoopWorkflow::default(), 1);
}

#[test]
fn resumed_plan_execute_review_closes_history_in_all_three_phases() {
    assert_resumed(&CodingPlanExecuteReviewWorkflow, 3);
}

#[test]
fn resumed_codex_loop_keeps_existing_recovery_contract() {
    assert_resumed(&CodingCodexLoopWorkflow, 1);
}

#[test]
fn missing_outputs_preserve_real_results_order_and_are_idempotent() {
    let calls = ["a", "b", "c"].map(|id| ToolCall::new(id, "read_file", json!({"path":id})));
    let mut messages = vec![
        CanonicalMessage::new(
            MessageRole::Assistant,
            calls
                .iter()
                .cloned()
                .map(|call| ContentPart::ToolCall { call })
                .collect(),
        ),
        crate::history::tool_result_message(ToolResult::ok("b".into(), "real")),
        CanonicalMessage::text(MessageRole::User, "continue"),
    ];
    let original = messages.clone();
    normalize_missing_tool_outputs(&mut messages);
    assert_eq!(messages[0], original[0]);
    assert_eq!(messages[3..], original[1..]);
    assert_eq!(results_for(&messages[1..2], "a").len(), 1);
    assert_eq!(results_for(&messages[2..3], "c").len(), 1);
    assert_eq!(
        results_for(&messages, "b")[0].0,
        &ToolResult::ok("b".into(), "real")
    );
    let normalized = messages.clone();
    normalize_missing_tool_outputs(&mut messages);
    assert_eq!(messages, normalized);
}

#[test]
fn normalization_keeps_completed_calls_when_the_result_precedes_the_first_call() {
    let mut messages = vec![
        CanonicalMessage::text(MessageRole::User, "prior chat"),
        crate::history::tool_result_message(ToolResult::ok("already_done".into(), "real")),
        CanonicalMessage::new(
            MessageRole::Assistant,
            ["already_done", "missing"]
                .map(|id| ContentPart::ToolCall {
                    call: ToolCall::new(id, "fixture_tool", json!({})),
                })
                .to_vec(),
        ),
        CanonicalMessage::text(MessageRole::User, "continue"),
    ];
    let original = messages.clone();
    normalize_missing_tool_outputs(&mut messages);
    assert_eq!(messages[..3], original[..3]);
    assert_eq!(messages[4], original[3]);
    assert_eq!(results_for(&messages, "already_done").len(), 1);
    assert_eq!(results_for(&messages[3..4], "missing").len(), 1);
    assert_eq!(messages[3].parts[0].scope, PartScope::Request);
}

#[test]
fn one_unproven_call_still_finds_a_reused_id_in_the_consumed_prefix() {
    let call = || {
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("reused", "fixture_tool", json!({})),
            }],
        )
    };
    let mut messages = vec![
        call(),
        crate::history::tool_result_message(ToolResult::ok("reused".into(), "real")),
        call(),
    ];
    let original = messages.clone();
    normalize_missing_tool_outputs(&mut messages);
    assert_eq!(messages, original);
}

#[test]
fn projected_tool_identity_closes_a_visible_call_without_hiding_other_missing_outputs() {
    let calls = CanonicalMessage::new(
        MessageRole::Assistant,
        ["settled", "open"]
            .into_iter()
            .map(|id| ContentPart::ToolCall {
                call: ToolCall::new(id, "read", json!({})),
            })
            .collect(),
    );
    let projected = CanonicalMessage::new(MessageRole::Tool, Vec::new())
        .with_tool_call_id("settled".into())
        .with_metadata(json!({(proteus_contracts::contracts::HISTORY_REF_KEY): "a".repeat(64)}));
    let mut input = workflow_input("continue");
    input.history.splice(..0, [calls, projected.clone()]);
    let mut host = FakeHost::default();
    CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
    let preparations = host.compactions.lock().unwrap();
    let prefix = &preparations[0].messages;
    assert_eq!(prefix.len(), 3);
    assert_eq!(prefix[2], projected);
    assert!(results_for(prefix, "settled").is_empty());
    assert_eq!(results_for(prefix, "open")[0].1, PartScope::Request);
}

#[test]
fn codex_interruption_marker_follows_the_synthetic_result() {
    let mut input = resumed_input(None);
    let boundary = input.history[1].id;
    let turn_id = new_turn_id();
    input
        .runtime
        .interrupted_turns
        .push(WorkflowHistoryInterruption {
            turn_id,
            after_message_id: boundary,
        });
    let mut host = FakeHost::default();
    CodingCodexLoopWorkflow
        .run(input.clone(), &mut host)
        .unwrap();
    let requests = host.requests.lock().unwrap();
    let messages = &requests[0].messages;
    let call_index = messages
        .iter()
        .position(|message| message.id == boundary)
        .unwrap();
    assert_eq!(
        results_for(&messages[call_index + 1..call_index + 2], "old-call").len(),
        1
    );
    assert_eq!(messages[call_index + 2].id, turn_id);
    assert_eq!(messages[call_index + 2].parts[0].part_id, turn_id);
    assert_eq!(messages[call_index + 2].parts[0].scope, PartScope::Request);
    assert_eq!(messages[call_index + 3], *input.history.last().unwrap());
}

#[test]
fn canonical_ack_retains_request_result_without_persisting_it() {
    let mut input = resumed_input(None);
    let original = input.history.clone();
    let mut host = FakeHost::default();
    let mut turn = crate::scaffold::TurnScaffold::begin(&mut host, &mut input).unwrap();
    assert_eq!(turn.persistent_messages, original);
    assert_eq!(turn.current_turn_messages_start, turn.model_len());
    let mut candidate = turn.model_snapshot();
    assert!(matches!(
        candidate[0].parts[0].payload,
        ContentPart::Context { .. }
    ));
    assert_eq!(candidate[1..3], original[..2]);
    assert_eq!(results_for(&candidate[3..4], "old-call").len(), 1);
    assert_eq!(candidate[4..], original[2..]);
    let material = ContextPreparationInput::new(candidate.clone(), None);
    let compacted = proteus_contracts::contracts::ContextPreparationOutput::changed(
        candidate.clone(),
        Some("retained history".into()),
    );
    let report =
        proteus_contracts::domain::HistoryCompactionReport::from_context_preparation_output(
            &material, &compacted,
        );
    turn.apply_compaction_report(
        Some(report.clone()),
        None,
        &mut candidate,
        crate::scaffold::PersistentRepair::Rebuild,
    )
    .unwrap();
    assert!(results_for(&turn.persistent_messages, "old-call").is_empty());
    *host.checkpoint_ack.lock().unwrap() = Some(WorkflowCheckpointAck {
        history: WorkflowHistoryUpdate::new(vec![])
            .with_history_replacement(original.clone())
            .with_compactions(vec![report]),
        messages: original.clone(),
        revision: Some(1),
    });
    turn.checkpoint(&host, &[]).unwrap();
    assert_eq!(turn.persistent_messages, original);
    assert_eq!(results_for(&turn.model_snapshot(), "old-call").len(), 1);
    let checkpoints = host.checkpoints.lock().unwrap();
    let persisted = checkpoints[0].history.history_replacement.as_ref().unwrap();
    assert!(results_for(persisted, "old-call").is_empty());
}

#[test]
fn batched_recovery_keeps_multiple_outputs_per_row_in_order() {
    let mut messages: Vec<_> = (0..4)
        .map(|index| {
            CanonicalMessage::new(
                MessageRole::Assistant,
                ["a", "b", "c"]
                    .map(|name| ContentPart::ToolCall {
                        call: ToolCall::new(format!("{index}-{name}"), "fixture_tool", json!({})),
                    })
                    .to_vec(),
            )
        })
        .collect();
    messages.push(crate::history::tool_result_message(ToolResult::ok(
        "1-b".into(),
        "real",
    )));
    messages.push(CanonicalMessage::text(MessageRole::User, "tail"));
    let original = messages.clone();
    normalize_missing_tool_outputs(&mut messages);
    let mut rows = messages.iter();
    for (index, call) in original[..4].iter().enumerate() {
        assert_eq!(rows.next(), Some(call));
        for name in ["a", "b", "c"] {
            let id = format!("{index}-{name}");
            if id == "1-b" {
                continue;
            }
            let row = rows.next().unwrap();
            assert_eq!(row.parts[0].scope, PartScope::Request);
            assert_eq!(results_for(std::slice::from_ref(row), &id).len(), 1);
        }
    }
    assert_eq!(rows.as_slice(), &original[4..]);
    let once = messages.clone();
    normalize_missing_tool_outputs(&mut messages);
    assert_eq!(messages, once);
}
