use super::*;
use crate::tests::FakeHost;

fn turn() -> TurnScaffold {
    let current = CanonicalMessage::text(MessageRole::User, "current request");
    TurnScaffold {
        model_delta: ModelDelta::default(),
        checkpoint_tail: Vec::new(),
        instructions: Vec::new(),
        current_user_message_id: current.id,
        current_user_position: Some(1),
        persistent_messages: vec![
            CanonicalMessage::text(MessageRole::Assistant, "old answer"),
            current,
        ],
        current_turn_messages_start: 2,
        context_chunks: 0,
        context_token_estimate: None,
        continuation_estimate: None,
        compactions: vec![HistoryCompactionReport::unchanged(2, Some("fits".into()))],
        history_replacement_len: None,
        pending_preparation: None,
        result_bindings: Default::default(),
    }
}

#[test]
fn ordinary_checkpoint_lends_only_messages_after_current_user() {
    let mut turn = turn();
    assert!(turn.history_update().unwrap().is_none());
    turn.persistent_messages.extend([
        CanonicalMessage::text(MessageRole::Assistant, "first\nответ 🦀"),
        CanonicalMessage::text(MessageRole::Assistant, "final"),
    ]);
    let history = turn.history_update().unwrap().unwrap();
    assert!(history.history_replacement.is_none());
    assert_eq!(history.new_messages, turn.persistent_messages[2..]);
    assert_eq!(history.compactions, turn.compactions);
    // The source history remains available for the next checkpoint.
    assert_eq!(turn.history_update().unwrap().unwrap(), history);
}

#[test]
fn replacement_checkpoint_preserves_both_sides_and_validates_bounds() {
    let mut turn = turn();
    turn.persistent_messages
        .push(CanonicalMessage::text(MessageRole::Assistant, "final"));
    for boundary in 0..=turn.persistent_messages.len() {
        turn.history_replacement_len = Some(boundary);
        let history = turn.history_update().unwrap().unwrap();
        let (prefix, suffix) = turn.persistent_messages.split_at(boundary);
        assert_eq!(history.history_replacement.as_deref(), Some(prefix));
        assert_eq!(history.new_messages, suffix);
        assert_eq!(history.compactions, turn.compactions);
    }
    turn.history_replacement_len = Some(turn.persistent_messages.len() + 1);
    assert_eq!(
        turn.history_update().unwrap_err().message,
        "workflow history replacement boundary is beyond persistent history"
    );
    turn.history_replacement_len = None;
    turn.persistent_messages.remove(1);
    assert_eq!(
        turn.history_update().unwrap_err().message,
        "workflow persistent history dropped the current user message"
    );
}

#[test]
fn terminal_projection_matches_borrowed_history_including_empty_replacement() {
    for boundary in [None, Some(0), Some(2), Some(3)] {
        let mut turn = turn();
        turn.persistent_messages
            .push(CanonicalMessage::text(MessageRole::Assistant, "result"));
        turn.history_replacement_len = boundary;
        let expected = turn.history_update().unwrap().unwrap();
        let result = turn
            .finish(&mut FakeHost::default(), "done".into(), Value::Null)
            .unwrap();
        assert_eq!(result.new_messages, expected.new_messages);
        assert_eq!(result.history_replacement, expected.history_replacement);
        assert_eq!(result.compactions, expected.compactions);
    }
}

#[test]
fn terminal_projection_keeps_original_history_if_validation_fails() {
    let mut turn = turn();
    let original = turn.persistent_messages.clone();
    let reports = turn.compactions.clone();
    for boundary in [Some(original.len() + 1), None] {
        turn.history_replacement_len = boundary;
        turn.current_user_message_id = proteus_contracts::domain::new_message_id();
        let expected = turn.history_update().unwrap_err().message;
        let error = turn
            .finish(&mut FakeHost::default(), "done".into(), Value::Null)
            .unwrap_err();
        assert_eq!(error.message, expected);
        assert_eq!(turn.persistent_messages, original);
        assert_eq!(turn.compactions, reports);
    }
}

#[test]
fn failure_during_preparation_includes_only_the_accepted_reports() {
    let mut turn = turn();
    turn.persistent_messages
        .push(CanonicalMessage::text(MessageRole::Assistant, "accepted"));
    let accepted = turn.history_update().unwrap().unwrap();
    turn.stage_preparation(None).unwrap();
    let mut pending = HistoryCompactionReport::unchanged(3, Some("pending".into()));
    pending.changed = true;
    pending.summary = Some("not accepted".into());
    turn.compactions.push(pending);
    let failure = turn.failure(ProcessModuleError::new("cancelled before checkpoint"));
    assert_eq!(failure.history, Some(accepted));
}

#[test]
fn repeated_append_checkpoints_do_not_rescan_the_opening_history() {
    use crate::history::ANCHOR_SEARCHED_ROWS;
    let initial = turn();
    let mut input = crate::tests::workflow_input("current request");
    input.history =
        std::iter::repeat_with(|| CanonicalMessage::text(MessageRole::Assistant, "old"))
            .take(12_000)
            .chain(initial.persistent_messages)
            .collect();
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin_persistent(&mut host, &mut input).unwrap();
    ANCHOR_SEARCHED_ROWS.with(|rows| rows.set(0));
    for _ in 0..32 {
        turn.append_shared_messages([CanonicalMessage::text(MessageRole::Assistant, "result")]);
        turn.checkpoint(&host, &[]).unwrap();
    }
    let output = turn.finish(&mut host, "done".into(), Value::Null).unwrap();
    assert_eq!(output.new_messages.len(), 32);
    ANCHOR_SEARCHED_ROWS.with(|rows| assert_eq!(rows.get(), 0));
}
