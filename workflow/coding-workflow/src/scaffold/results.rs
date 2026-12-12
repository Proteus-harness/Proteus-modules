//! Acknowledged results retain their host-reserved canonical identities.
use super::*;
use std::collections::HashMap;

impl TurnScaffold {
    pub(super) fn retire_acknowledged_results(
        &mut self,
        messages: &[CanonicalMessage],
    ) -> Result<(), ProcessModuleError> {
        // A small batch is cheaper to check directly than to index.
        let index = (self.result_bindings.len() >= 4)
            .then(|| index_accepted_results(messages, &self.result_bindings));
        let mut completed = Vec::new();
        for (call_id, binding) in &self.result_bindings {
            // Keep error precedence and all-or-nothing retirement by checking
            // in binding order, not by the order of accepted history.
            let accepted = match &index {
                Some(index) => match index.get(call_id.as_str()) {
                    Some(Some(accepted)) => Some(*accepted),
                    Some(None) => return Err(duplicate_accepted_result()),
                    None => None,
                },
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
        results: impl IntoIterator<Item = ToolResult>,
    ) -> Result<(), ProcessModuleError> {
        for result in results {
            let call_id = result.call_id.clone();
            if let Some((message, accepted)) = accepted_result(&self.persistent_messages, &call_id)?
            {
                if !accepted.same_outcome_ignoring_duration(&result) {
                    return Err(ProcessModuleError::new(
                        "joined tool result differs from its accepted checkpoint outcome",
                    ));
                }
                if let Some(binding) = self.result_bindings.get(&call_id) {
                    if !binding.matches_message(message, accepted) {
                        return Err(ProcessModuleError::new(
                            "accepted tool result changed its reserved identity",
                        ));
                    }
                }
                self.result_bindings.remove(&call_id);
                continue;
            }
            let message = match self.result_bindings.remove(&call_id) {
                Some(binding) => binding.message(result),
                None => crate::history::tool_result_message(result),
            };
            self.model_messages.push(message.clone());
            self.persistent_messages.push(message);
        }
        Ok(())
    }
}

type AcceptedResult<'a> = (&'a CanonicalMessage, &'a ToolResult);

fn tool_result_parts(messages: &[CanonicalMessage]) -> impl Iterator<Item = AcceptedResult<'_>> {
    messages.iter().flat_map(|message| {
        message
            .parts
            .iter()
            .filter_map(move |part| match &part.payload {
                ContentPart::ToolResult { result } => Some((message, result)),
                _ => None,
            })
    })
}

fn index_accepted_results<'a>(
    messages: &'a [CanonicalMessage],
    bindings: &HashMap<String, WorkflowToolResultBinding>,
) -> HashMap<&'a str, Option<AcceptedResult<'a>>> {
    let mut index = HashMap::new();
    for (message, result) in tool_result_parts(messages) {
        let id = result.call_id.as_str();
        if bindings.contains_key(id) {
            // Present with no pair means duplicate, not absent.
            index
                .entry(id)
                .and_modify(|slot| *slot = None)
                .or_insert(Some((message, result)));
        }
    }
    index
}

fn accepted_result<'a>(
    messages: &'a [CanonicalMessage],
    call_id: &str,
) -> Result<Option<AcceptedResult<'a>>, ProcessModuleError> {
    let mut matches = tool_result_parts(messages).filter(|(_, result)| result.call_id == call_id);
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
    use serde_json::json;

    #[test]
    fn indexed_ack_requires_all_identities_to_match_before_retiring_any_binding() {
        let binding = |id| WorkflowToolResultBinding::new(ToolCall::new(id, "fixture", json!({})));
        let a = binding("a");
        let b = binding("b");
        let mut turn = TurnScaffold {
            model_messages: vec![],
            persistent_messages: vec![],
            current_user_message_id: new_message_id(),
            current_turn_messages_start: 0,
            context_chunks: 0,
            context_token_estimate: None,
            continuation_estimate: None,
            compactions: vec![],
            history_replacement_len: None,
            pending_preparation: None,
            result_bindings: HashMap::from([
                ("a".into(), a.clone()),
                ("b".into(), b.clone()),
                ("c".into(), binding("c")),
                ("d".into(), binding("d")),
            ]),
        };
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
}
