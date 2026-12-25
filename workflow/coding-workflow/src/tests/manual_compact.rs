use super::*;
use proteus_contracts::{
    contracts::{
        ContextPreparationOutput, ContextPreparationTarget, WorkflowContinuation,
        WorkflowHistoryUpdate,
    },
    domain::ImageRef,
    model_standard::{CanonicalPart, PartProvenance, PartScope},
};

fn enabled(text: &str) -> WorkflowModuleInput {
    let mut input = workflow_input(text);
    input.config = json!({"manual_compact": true});
    input
}

fn summary() -> CanonicalMessage {
    CanonicalMessage::from_parts(
        MessageRole::Assistant,
        vec![CanonicalPart::new(
            PartProvenance::Compactor,
            PartScope::Conversation,
            ContentPart::Opaque {
                format: "fixture.compaction".into(),
                data: json!({"checkpoint":"private"}),
            },
        )],
    )
}

#[test]
fn manual_preparation_commits_even_a_short_history_before_a_local_receipt() {
    let mut input = enabled("/compact");
    let command = input.history[0].clone();
    let prior = CanonicalMessage::text(MessageRole::Assistant, "brief");
    input.history.insert(0, prior.clone());
    let target = ContextPreparationTarget {
        execution_id: input.runtime.execution_id,
        revision: 19,
    };
    let summary = summary();
    let mut prepared = ContextPreparationOutput::changed(vec![summary.clone()], None);
    prepared.trigger_tokens = Some(14_400);
    let mut host = FakeHost {
        preparation_target: Some(target.clone()),
        checkpoint_prefix: Some(input.history.clone()),
        ..Default::default()
    }
    .with_compaction_outputs(vec![prepared]);
    let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();

    let requests = host.compactions.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].reason.as_deref(), Some("manual"));
    assert_eq!(requests[0].messages, [prior]);
    assert!(requests[0].token_estimate.unwrap() < 100);
    assert_eq!(requests[0].window_tokens, Some(16_000));
    assert!(requests[0].request.as_ref().unwrap().messages.is_empty());
    assert!(host.requests.lock().unwrap().is_empty());
    assert!(host.executed_calls.lock().unwrap().is_empty());
    assert!(host.context_builds.lock().unwrap().is_empty());
    assert_eq!(*host.checkpoints_at_finish.lock().unwrap(), [1]);
    let events = host.events.lock().unwrap();
    let snapshots = events
        .iter()
        .filter_map(|event| match event {
            Event::TokenUsageUpdated { usage } => Some(usage),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(snapshots.len(), 1);
    let usage = snapshots[0];
    assert_eq!(usage.phase.as_deref(), Some("manual_compact"));
    assert_eq!(usage.actual, None);
    assert_eq!(usage.source, TokenUsageSource::Estimated);
    assert_eq!(usage.max_input_tokens, Some(16_000));
    assert_eq!(usage.compaction_trigger_tokens, Some(14_400));
    assert!(
        usage
            .categories
            .iter()
            .any(|c| c.name == "context" && c.tokens > 0)
    );
    assert_eq!(
        usage.estimated_input_tokens,
        usage.categories.iter().map(|c| c.tokens).sum::<u32>()
    );
    assert!(matches!(events.last(), Some(Event::TurnFinished { .. })));
    let checkpoints = host.checkpoints.lock().unwrap();
    let saved = &checkpoints[0];
    assert_eq!(saved.preparation_target, Some(target));
    assert_eq!(
        saved.history.history_replacement,
        Some(vec![summary, command])
    );
    assert!(saved.history.new_messages.is_empty());
    assert_eq!(
        output.history_replacement,
        saved.history.history_replacement
    );
    assert_eq!(output.compactions, saved.history.compactions);
    assert_eq!(output.compactions[0].reason.as_deref(), Some("manual"));
    assert!(output.compactions[0].changed);
    assert_eq!(output.output.metadata["compacted"], true);
    assert_eq!(output.new_messages.len(), 1);
    let receipt = &output.new_messages[0];
    assert_eq!(receipt.role, MessageRole::Assistant);
    assert_eq!(receipt.parts[0].provenance, PartProvenance::Runtime);
    assert_eq!(receipt.display_text(), output.output.text);
    assert!(!output.output.text.contains("private"));
}

#[test]
fn empty_or_unchanged_manual_preparation_does_not_claim_a_replacement() {
    for empty in [true, false] {
        let mut input = enabled("/compact");
        if !empty {
            input
                .history
                .insert(0, CanonicalMessage::text(MessageRole::User, "previous"));
        }
        let mut host = FakeHost::default();
        let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
        assert!(host.requests.lock().unwrap().is_empty());
        assert!(host.checkpoints.lock().unwrap().is_empty());
        assert_eq!(output.compactions.len(), 1);
        assert_eq!(output.compactions[0].reason.as_deref(), Some("manual"));
        assert!(!output.compactions[0].changed);
        assert!(output.history_replacement.is_none());
        assert_eq!(output.new_messages.len(), 1);
        assert!(
            !host
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, Event::TokenUsageUpdated { .. }))
        );
        assert_eq!(output.output.metadata["compacted"], false);
        assert_eq!(
            output.output.text,
            if empty {
                "Пока нечего сжимать."
            } else {
                "Контекст остался без изменений."
            }
        );
    }
}

#[test]
fn a_rejected_manual_checkpoint_never_reports_success_or_samples() {
    let mut input = enabled("/compact");
    input
        .history
        .insert(0, CanonicalMessage::text(MessageRole::Assistant, "earlier"));
    let mut host = FakeHost {
        checkpoint_failure: Some(ProcessModuleError::new("stale revision")),
        ..Default::default()
    }
    .with_compaction_outputs(vec![ContextPreparationOutput::changed(
        vec![summary()],
        None,
    )]);
    let failure = CodingCodexLoopWorkflow.run(input, &mut host).unwrap_err();
    assert!(failure.message.contains("stale revision"));
    assert!(failure.history.is_none());
    assert!(
        !host
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::TokenUsageUpdated { .. }))
    );
    assert_eq!(host.checkpoints.lock().unwrap().len(), 1);
    assert!(host.checkpoints_at_finish.lock().unwrap().is_empty());
    assert!(host.requests.lock().unwrap().is_empty());
}

#[test]
fn only_an_exact_opted_in_standalone_user_command_is_intercepted() {
    let mut disabled = workflow_input("/compact");
    disabled.config = json!({"manual_compact":false});
    let mut planning = enabled("/compact");
    planning.runtime.intent = Some("planning.execute".into());
    let mut attached = enabled("/compact");
    attached.history[0].parts.push(CanonicalPart::new(
        PartProvenance::User,
        PartScope::Conversation,
        ContentPart::Image {
            image: ImageRef {
                id: "image".into(),
                name: "sample.png".into(),
                mime_type: "image/png".into(),
                path: "sample.png".into(),
            },
        },
    ));
    let mut request_only = enabled("/compact");
    request_only.history[0].parts[0].scope = PartScope::Request;
    for input in [
        workflow_input("/compact"),
        disabled,
        planning,
        attached,
        request_only,
        enabled(" /compact"),
        enabled("/compact "),
        enabled("/compact now"),
        enabled("/compact\n"),
        enabled("/Compact"),
        enabled("explain /compact"),
    ] {
        let mut host = FakeHost::default();
        let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
        assert_eq!(host.requests.lock().unwrap().len(), 1);
        assert_eq!(
            output.compactions[0].reason.as_deref(),
            Some("codex_pre_turn")
        );
        assert_eq!(output.output.text, "done");
    }
}

#[test]
fn resuming_a_command_skips_pre_turn_and_keeps_the_normal_follow_up() {
    let mut input = enabled("/compact");
    let prior = CanonicalMessage::text(MessageRole::Assistant, "prior receipt");
    input.runtime.continuation = Some(WorkflowContinuation {
        attempt: 1,
        reason: "review".into(),
        current_user_message_id: input.history[0].id,
        history: WorkflowHistoryUpdate::new(vec![prior.clone()]),
    });
    input.history.push(prior);
    let response = |text: &str| {
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, text),
            vec![],
            FinishReason::Stop,
        )
    };
    let mut host = FakeHost::with_responses(vec![
        response("continuing").with_end_turn(false),
        response("finished"),
    ]);
    let output = CodingCodexLoopWorkflow.run(input, &mut host).unwrap();
    assert_eq!(host.requests.lock().unwrap().len(), 2);
    assert_eq!(host.compactions.lock().unwrap().len(), 1);
    assert_eq!(output.compactions[0].reason.as_deref(), Some("codex_loop"));
    assert_eq!(output.output.text, "finished");
}

#[test]
fn stop_while_preparing_never_publishes_the_returned_compaction() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    for valid in [true, false] {
        let mut input = enabled("/compact");
        input.history.insert(
            0,
            CanonicalMessage::text(MessageRole::Assistant, "accepted history"),
        );
        let target = ContextPreparationTarget {
            execution_id: input.runtime.execution_id,
            revision: 19,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut host = FakeHost {
            preparation_target: Some(target),
            checkpoint_prefix: Some(input.history.clone()),
            cancelled: Some(Arc::clone(&cancel)),
            observe_rows: Some(Box::new(move |stage, _| {
                if stage == "prepare" {
                    cancel.store(true, Ordering::SeqCst);
                }
            })),
            ..Default::default()
        }
        .with_compaction_outputs(vec![ContextPreparationOutput::changed(
            if valid { vec![summary()] } else { Vec::new() },
            Some("not admitted".into()),
        )]);
        let failure = CodingCodexLoopWorkflow.run(input, &mut host).unwrap_err();
        assert_eq!(failure.message, "turn canceled by client");
        assert!(failure.history.is_none());
        assert_eq!(host.compactions.lock().unwrap().len(), 1);
        assert!(host.checkpoints.lock().unwrap().is_empty());
        assert!(host.checkpoints_at_finish.lock().unwrap().is_empty());
        assert!(host.requests.lock().unwrap().is_empty());
    }
}
