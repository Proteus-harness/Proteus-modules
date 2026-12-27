//! Acknowledged results retain their host-reserved canonical identities.
use super::*;
use std::collections::HashMap;

const INDEXED_BATCH: usize = 4;
// For a short history the join's extra batch lookup costs more than scans.
const INDEXED_JOIN_MIN_MESSAGES: usize = 2_048;

impl TurnScaffold {
    pub(super) fn retire_acknowledged_results(
        &mut self,
        messages: &[CanonicalMessage],
    ) -> Result<(), ProcessModuleError> {
        // A small batch is cheaper to check directly than to index.
        let index = (self.result_bindings.len() >= INDEXED_BATCH)
            .then(|| index_accepted_results(messages, |id| self.result_bindings.contains_key(id)));
        let mut completed = Vec::new();
        for (call_id, binding) in &self.result_bindings {
            // Keep error precedence and all-or-nothing retirement by checking
            // in binding order, not by the order of accepted history.
            let accepted = match &index {
                Some(index) => indexed_result(messages, index.get(call_id.as_str()).copied())?,
                None => accepted_result(messages, call_id)?,
            };
            if let Some((message, result)) = accepted {
                if !binding.matches_message(message, result) {
                    return Err(ProcessModuleError::new(
                        "checkpoint acknowledgement changed a reserved tool result identity",
                    ));
                }
                completed.push(result.call_id.as_str());
            }
        }
        for call_id in completed {
            self.result_bindings.remove(call_id);
        }
        Ok(())
    }

    pub(crate) fn append_tool_results(
        &mut self,
        results: Vec<ToolResult>,
    ) -> Result<(), ProcessModuleError> {
        if let Some(mut positions) = joined_positions(&self.persistent_messages, &results) {
            let mut next = 0;
            self.append_results(results, move |messages, call_id| {
                let position = next;
                next += 1;
                match positions[position] {
                    JoinPosition::First(existing) => {
                        if existing.is_none() {
                            // The absent branch of append_results appends one row.
                            positions[position] = JoinPosition::Appended(messages.len());
                        }
                        indexed_result(messages, existing)
                    }
                    JoinPosition::Repeat(first) => match positions[first] {
                        JoinPosition::First(existing) => indexed_result(messages, existing),
                        JoinPosition::Appended(row) => {
                            accepted_result(&messages[row..=row], call_id)
                        }
                        JoinPosition::Repeat(_) => unreachable!("repeat points to first result"),
                    },
                    JoinPosition::Appended(_) => unreachable!("first result was already joined"),
                }
            })
        } else {
            self.append_results(results, accepted_result)
        }
    }

    pub(crate) fn append_tool_result(
        &mut self,
        result: ToolResult,
    ) -> Result<(), ProcessModuleError> {
        self.append_results(std::iter::once(result), accepted_result)
    }

    fn append_results(
        &mut self,
        results: impl IntoIterator<Item = ToolResult>,
        mut lookup: impl for<'a> FnMut(
            &'a [CanonicalMessage],
            &str,
        )
            -> Result<Option<AcceptedResult<'a>>, ProcessModuleError>,
    ) -> Result<(), ProcessModuleError> {
        for result in results {
            let call_id = &result.call_id;
            if let Some((message, accepted)) = lookup(&self.persistent_messages, call_id)? {
                if !accepted.same_outcome_ignoring_duration(&result) {
                    return Err(ProcessModuleError::new(
                        "joined tool result differs from its accepted checkpoint outcome",
                    ));
                }
                if let Some(binding) = self.result_bindings.get(call_id) {
                    if !binding.matches_message(message, accepted) {
                        return Err(ProcessModuleError::new(
                            "accepted tool result changed its reserved identity",
                        ));
                    }
                }
                self.result_bindings.remove(call_id);
                continue;
            }
            let message = match self.result_bindings.remove(call_id) {
                Some(binding) => binding.message(result),
                None => crate::history::tool_result_message(result),
            };
            self.append_shared_messages([message]);
        }
        Ok(())
    }
}

type AcceptedResult<'a> = (&'a CanonicalMessage, &'a ToolResult);
type Location = (usize, usize);
// Outer None is absent, inner None is a duplicate.
type IndexedLocation = Option<Option<Location>>;

#[derive(Clone, Copy)]
enum JoinPosition {
    First(IndexedLocation),
    Repeat(usize),
    Appended(usize),
}

fn joined_positions(
    messages: &[CanonicalMessage],
    results: &[ToolResult],
) -> Option<Vec<JoinPosition>> {
    if results.len() < 2 || messages.len() < INDEXED_JOIN_MIN_MESSAGES {
        return None;
    }
    let mut positions = Vec::with_capacity(results.len());
    if results.len() < INDEXED_BATCH {
        // Two or three IDs need no hash table, but each would otherwise
        // traverse the same large history on its own.
        let first = |id: &str| results.iter().position(|result| result.call_id == id);
        positions.extend(results.iter().enumerate().map(|(index, result)| {
            let first = first(&result.call_id).expect("batch contains this result");
            if first == index {
                JoinPosition::First(None)
            } else {
                JoinPosition::Repeat(first)
            }
        }));
        index_join_positions(messages, &mut positions, first, true);
        return Some(positions);
    }

    let mut ids = HashMap::with_capacity(results.len());
    for (index, result) in results.iter().enumerate() {
        use std::collections::hash_map::Entry;
        positions.push(match ids.entry(result.call_id.as_str()) {
            Entry::Vacant(entry) => {
                entry.insert(index);
                JoinPosition::First(None)
            }
            Entry::Occupied(entry) => JoinPosition::Repeat(*entry.get()),
        });
    }
    index_join_positions(messages, &mut positions, |id| ids.get(id).copied(), false);
    Some(positions)
}

fn index_join_positions(
    messages: &[CanonicalMessage],
    positions: &mut [JoinPosition],
    first: impl Fn(&str) -> Option<usize>,
    stop_on_first_duplicate: bool,
) {
    // Each repeated delivery consults the first occurrence in join order,
    // even if it was only appended during this call.
    for (location, (_, result)) in tool_result_parts(messages) {
        if let Some(index) = first(&result.call_id) {
            let JoinPosition::First(slot) = &mut positions[index] else {
                unreachable!("ID index always points to first result");
            };
            let duplicate = slot.is_some();
            *slot = Some((!duplicate).then_some(location));
            if stop_on_first_duplicate && index == 0 && duplicate {
                // The small-batch direct path would already have returned.
                // Do not touch later rows, which may contain cold pages.
                break;
            }
        }
    }
}

fn tool_result_parts(
    messages: &[CanonicalMessage],
) -> impl Iterator<Item = (Location, AcceptedResult<'_>)> {
    messages.iter().enumerate().flat_map(|(row, message)| {
        message
            .parts
            .iter()
            .enumerate()
            .filter_map(move |(column, part)| match &part.payload {
                ContentPart::ToolResult { result } => Some(((row, column), (message, result))),
                _ => None,
            })
    })
}

fn index_accepted_results<'a>(
    messages: &'a [CanonicalMessage],
    includes: impl Fn(&str) -> bool,
) -> HashMap<&'a str, Option<Location>> {
    let mut index = HashMap::new();
    for (location, (_, result)) in tool_result_parts(messages) {
        let id = result.call_id.as_str();
        if includes(id) {
            // Present with no pair means duplicate, not absent.
            index
                .entry(id)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(location));
        }
    }
    index
}

fn indexed_result(
    messages: &[CanonicalMessage],
    position: IndexedLocation,
) -> Result<Option<AcceptedResult<'_>>, ProcessModuleError> {
    match position {
        None => Ok(None),
        Some(None) => Err(duplicate_accepted_result()),
        Some(Some((row, part))) => {
            let message = &messages[row];
            let ContentPart::ToolResult { result } = &message.parts[part].payload else {
                unreachable!("indexed part is a tool result");
            };
            Ok(Some((message, result)))
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static DIRECT_JOIN_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn accepted_result<'a>(
    messages: &'a [CanonicalMessage],
    call_id: &str,
) -> Result<Option<AcceptedResult<'a>>, ProcessModuleError> {
    #[cfg(test)]
    DIRECT_JOIN_ROWS.with(|count| count.set(count.get() + messages.len()));
    let mut matches = tool_result_parts(messages)
        .map(|(_, accepted)| accepted)
        .filter(|(_, result)| result.call_id == call_id);
    let result = matches.next();
    if matches.next().is_some() {
        return Err(duplicate_accepted_result());
    }
    Ok(result)
}

fn duplicate_accepted_result() -> ProcessModuleError {
    ProcessModuleError::new("accepted history has duplicate tool result calls")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::{ToolCall, new_message_id};
    use proteus_contracts::model_standard::MessageRole;
    use serde_json::json;

    fn make_turn(result_bindings: HashMap<String, WorkflowToolResultBinding>) -> TurnScaffold {
        TurnScaffold {
            model_delta: ModelDelta::default(),
            checkpoint_tail: Vec::new(),
            instructions: Vec::new(),
            persistent_messages: vec![],
            current_user_message_id: new_message_id(),
            current_user_position: None,
            current_turn_messages_start: 0,
            context_chunks: 0,
            context_token_estimate: None,
            continuation_estimate: None,
            compactions: vec![],
            history_replacement_len: None,
            pending_preparation: None,
            result_bindings,
        }
    }

    #[test]
    fn indexed_ack_requires_all_identities_to_match_before_retiring_any_binding() {
        let binding = |id| WorkflowToolResultBinding::new(ToolCall::new(id, "fixture", json!({})));
        let a = binding("a");
        let b = binding("b");
        let mut turn = make_turn(HashMap::from([
            ("a".into(), a.clone()),
            ("b".into(), b.clone()),
            ("c".into(), binding("c")),
            ("d".into(), binding("d")),
        ]));
        let matched = a.message(ToolResult::ok("a".into(), "accepted"));
        let mismatched =
            crate::history::tool_result_message(ToolResult::ok("b".into(), "wrong identity"));
        assert_eq!(
            turn.retire_acknowledged_results(&[matched.clone(), mismatched])
                .unwrap_err()
                .message,
            "checkpoint acknowledgement changed a reserved tool result identity",
        );
        assert_eq!(turn.result_bindings.len(), 4);

        assert_eq!(
            turn.retire_acknowledged_results(&[matched.clone(), matched.clone()])
                .unwrap_err()
                .message,
            "accepted history has duplicate tool result calls",
        );
        assert_eq!(turn.result_bindings.len(), 4);

        let mismatched =
            crate::history::tool_result_message(ToolResult::ok("b".into(), "wrong identity"));
        let first = turn
            .result_bindings
            .keys()
            .find(|id| matches!(id.as_str(), "a" | "b"))
            .unwrap();
        let expected = if first == "a" {
            "accepted history has duplicate tool result calls"
        } else {
            "checkpoint acknowledgement changed a reserved tool result identity"
        };
        assert_eq!(
            turn.retire_acknowledged_results(&[matched.clone(), mismatched, matched.clone()])
                .unwrap_err()
                .message,
            expected,
        );
        assert_eq!(turn.result_bindings.len(), 4);

        let unrelated = crate::history::tool_result_message(ToolResult::ok("unrelated".into(), ""));
        turn.retire_acknowledged_results(&[unrelated.clone(), matched, unrelated])
            .unwrap();
        assert_eq!(turn.result_bindings.len(), 3);
        assert!(!turn.result_bindings.contains_key("a"));
        assert_eq!(turn.result_bindings.get("b"), Some(&b));
    }

    #[test]
    fn indexed_join_keeps_earlier_append_and_stops_at_the_first_bad_result() {
        let ids = ["appended", "accepted", "duplicate", "after-error"];
        let mut turn = make_turn(
            ids.into_iter()
                .map(|id| {
                    (
                        id.to_owned(),
                        WorkflowToolResultBinding::new(ToolCall::new(id, "fixture", json!({}))),
                    )
                })
                .collect(),
        );
        turn.persistent_messages = (0..INDEXED_JOIN_MIN_MESSAGES)
            .map(|_| CanonicalMessage::text(MessageRole::User, "fixture"))
            .collect();
        let result = |id: &str| ToolResult::ok(id.to_owned(), "fixture data");
        let accepted = turn.result_bindings["accepted"].message(result("accepted"));
        let duplicate = turn.result_bindings["duplicate"].message(result("duplicate"));
        turn.persistent_messages
            .extend([accepted, duplicate.clone(), duplicate]);
        let appended_id = turn.result_bindings["appended"].message_id;
        assert_eq!(
            turn.append_tool_results(ids.into_iter().map(result).collect())
                .unwrap_err()
                .message,
            "accepted history has duplicate tool result calls"
        );
        assert_eq!(
            turn.persistent_messages.len(),
            INDEXED_JOIN_MIN_MESSAGES + 4
        );
        turn.with_model(|rows| assert_eq!(rows.last().unwrap().id, appended_id));
        assert_eq!(turn.persistent_messages.last().unwrap().id, appended_id);
        assert_eq!(turn.result_bindings.len(), 2);
        assert!(turn.result_bindings.contains_key("duplicate"));
        assert!(turn.result_bindings.contains_key("after-error"));
    }

    #[test]
    fn small_batch_joins_reserved_and_repeated_results_in_order() {
        let binding = |id| WorkflowToolResultBinding::new(ToolCall::new(id, "fixture", json!({})));
        let appended = binding("append");
        let accepted = binding("accept");
        let append_id = appended.message_id;
        let result = |id: &str| ToolResult::ok(id.to_owned(), "committed");
        let mut turn = make_turn(HashMap::from([
            ("append".into(), appended),
            ("accept".into(), accepted.clone()),
        ]));
        turn.persistent_messages = (0..INDEXED_JOIN_MIN_MESSAGES)
            .map(|_| CanonicalMessage::text(MessageRole::User, "history"))
            .collect();
        turn.persistent_messages
            .push(accepted.message(result("accept")));

        DIRECT_JOIN_ROWS.with(|rows| rows.set(0));
        turn.append_tool_results(vec![result("append"), result("append"), result("accept")])
            .unwrap();
        DIRECT_JOIN_ROWS.with(|rows| assert_eq!(rows.get(), 1));
        assert_eq!(
            turn.persistent_messages.len(),
            INDEXED_JOIN_MIN_MESSAGES + 2
        );
        assert_eq!(turn.persistent_messages.last().unwrap().id, append_id);
        assert!(turn.result_bindings.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn small_batch_first_duplicate_does_not_visit_a_later_cold_page() {
        use proteus_contracts::model_standard::HistoryPages;

        let mut turn = make_turn(HashMap::new());
        let row = || crate::history::tool_result_message(ToolResult::ok("repeat".into(), "result"));
        turn.persistent_messages = vec![row(), row()];
        turn.persistent_messages.extend(
            (0..INDEXED_JOIN_MIN_MESSAGES)
                .map(|_| CanonicalMessage::text(MessageRole::User, "history")),
        );
        turn.persistent_messages.push(CanonicalMessage::text(
            MessageRole::User,
            "cold".repeat(1024 * 1024),
        ));
        let pages = HistoryPages::default();
        pages
            .evict(std::slice::from_mut(
                turn.persistent_messages.last_mut().unwrap(),
            ))
            .unwrap();
        assert!(turn.persistent_messages.last().unwrap().parts.is_cold());
        let before = turn.persistent_messages.len();
        let error = turn
            .append_tool_results(vec![
                ToolResult::ok("repeat".into(), "result"),
                ToolResult::ok("later".into(), "other"),
            ])
            .unwrap_err();
        assert_eq!(
            error.message,
            "accepted history has duplicate tool result calls"
        );
        assert_eq!(turn.persistent_messages.len(), before);
        assert!(turn.persistent_messages.last().unwrap().parts.is_cold());
    }

    #[test]
    fn repeated_batch_receipts_reuse_the_appended_row_without_scanning_history() {
        let reserved =
            WorkflowToolResultBinding::new(ToolCall::new("repeat", "fixture", json!({})));
        let reserved_id = reserved.message_id;
        let mut turn = make_turn(HashMap::from([("repeat".to_owned(), reserved)]));
        turn.persistent_messages = (0..12_000)
            .map(|_| CanonicalMessage::text(MessageRole::User, "history"))
            .collect();
        let batch = (0..64)
            .map(|_| ToolResult::ok("repeat".to_owned(), "same committed output"))
            .collect();
        DIRECT_JOIN_ROWS.with(|count| count.set(0));
        turn.append_tool_results(batch).unwrap();
        assert_eq!(turn.persistent_messages.len(), 12_001);
        assert_eq!(turn.persistent_messages[12_000].id, reserved_id);
        assert!(turn.result_bindings.is_empty());
        DIRECT_JOIN_ROWS.with(|count| assert_eq!(count.get(), 63));
    }

    #[test]
    fn repeated_batch_receipts_still_reject_changed_outcomes_in_order() {
        let mut turn = make_turn(HashMap::new());
        turn.persistent_messages = (0..INDEXED_JOIN_MIN_MESSAGES)
            .map(|_| CanonicalMessage::text(MessageRole::User, "history"))
            .collect();
        let expected = ToolResult::ok("repeat".to_owned(), "committed");
        let batch = vec![
            expected.clone(),
            ToolResult::ok("independent".to_owned(), "other"),
            ToolResult::ok("repeat".to_owned(), "different"),
            ToolResult::ok("not-reached".to_owned(), "late"),
        ];
        assert_eq!(
            turn.append_tool_results(batch).unwrap_err().message,
            "joined tool result differs from its accepted checkpoint outcome"
        );
        assert_eq!(
            turn.persistent_messages.len(),
            INDEXED_JOIN_MIN_MESSAGES + 2
        );
        assert_eq!(
            accepted_result(&turn.persistent_messages, "repeat")
                .unwrap()
                .unwrap()
                .1,
            &expected
        );
        assert!(
            accepted_result(&turn.persistent_messages, "not-reached")
                .unwrap()
                .is_none()
        );
    }
}
