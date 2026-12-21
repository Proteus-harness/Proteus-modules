//! Local summary retry and context-window recovery at the compactor boundary.

use std::collections::HashSet;

use proteus_codex_retry::{retry_delay, wait_for_retry};
use proteus_contracts::{
    model_standard::{CanonicalMessage, CanonicalModelRequest, ContentPart, ModelFailureKind},
    process_module::{HookModuleHost, ProcessModuleError},
};

use crate::{host_call::ensure_not_cancelled, summary::try_model_summary};

pub(crate) fn complete_summary_with_recovery(
    template: Option<&CanonicalModelRequest>,
    max_retries: u64,
    mut history: Vec<CanonicalMessage>,
    host: &mut dyn HookModuleHost,
) -> Result<String, ProcessModuleError> {
    let mut retries = 0;
    loop {
        match try_model_summary(template, &mut history, host) {
            Ok(summary) => return Ok(summary),
            Err(error) => match error.model_failure.as_ref().map(|failure| failure.kind) {
                Some(ModelFailureKind::Interrupted | ModelFailureKind::SessionBudgetExceeded) => {
                    return Err(error);
                }
                Some(ModelFailureKind::ContextWindowExceeded) => {
                    if history.is_empty() {
                        return Err(error);
                    }
                    remove_first_message_and_counterpart(&mut history);
                    retries = 0;
                }
                // Pinned local compaction retries all remaining failures with
                // its own backoff; provider advice belongs to ordinary sampling.
                Some(
                    ModelFailureKind::Other
                    | ModelFailureKind::StreamDisconnected
                    | ModelFailureKind::Retryable { .. },
                )
                | None
                    if retries < max_retries =>
                {
                    retries += 1;
                    wait_for_retry(retry_delay(retries), || ensure_not_cancelled(host))?;
                }
                Some(ModelFailureKind::Other) | Some(_) | None => return Err(error),
            },
        }
    }
}

/// Equivalent to Codex `ContextManager::remove_first_item` for the canonical
/// message form: dropping a call also drops its result, and vice versa. A
/// canonical message can group a batch, so counterparts are removed at part
/// granularity to keep unrelated calls in the same assistant item intact.
fn remove_first_message_and_counterpart(history: &mut Vec<CanonicalMessage>) {
    let removed = history.remove(0);
    let mut first_id = removed.tool_call_id.as_deref();
    let mut additional_ids = None;
    removed.parts.for_each_binding(|_, call, result| {
        let Some(id) = call.or(result) else { return };
        match first_id {
            None => first_id = Some(id),
            Some(first) if first != id => {
                additional_ids.get_or_insert_with(HashSet::new).insert(id);
            }
            Some(_) => {}
        }
    });
    let Some(first_id) = first_id else {
        return;
    };
    let is_counterpart =
        |id: &str| id == first_id || additional_ids.as_ref().is_some_and(|ids| ids.contains(id));
    history.retain_mut(|message| {
        if message.parts.is_empty() || message.tool_call_id.as_deref().is_some_and(&is_counterpart)
        {
            return false;
        }

        // Inspect bindings without detaching immutable pages or loading cold
        // bodies. Only a mixed row with actual counterparts needs new parts.
        let mut contains_counterpart = false;
        message.parts.for_each_binding(|_, call, result| {
            contains_counterpart |= call.or(result).is_some_and(&is_counterpart);
        });
        if !contains_counterpart {
            return true;
        }
        let retained: Vec<_> = message.parts.with_parts(|parts| {
            parts
                .iter()
                .filter(|part| !part_call_id(part).is_some_and(&is_counterpart))
                .cloned()
                .collect()
        });
        if retained.is_empty() {
            return false;
        }
        message.parts = retained.into();
        true
    });
}

fn part_call_id(part: &proteus_contracts::model_standard::CanonicalPart) -> Option<&str> {
    match &part.payload {
        ContentPart::ToolCall { call } => Some(call.id.as_str()),
        ContentPart::ToolResult { result } => Some(result.call_id.as_str()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        domain::{ToolCall, ToolResult},
        model_standard::MessageRole,
    };
    use serde_json::json;

    #[test]
    fn summary_overflow_reuses_untouched_shared_pages_and_prunes_only_counterparts() {
        let call = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("old", "read_file", json!({"path":"old.txt"})),
            }],
        );
        let result = |id: &str, text: String| ContentPart::ToolResult {
            result: ToolResult::ok(id.to_owned(), text),
        };
        let mixed = CanonicalMessage::new(
            MessageRole::Tool,
            vec![
                result("old", "Old saved result.".repeat(2_000)),
                result("sibling", "Keep this result from the same batch.".into()),
            ],
        )
        .with_metadata(json!({"batch":true}));
        let untouched = CanonicalMessage::new(
            MessageRole::Tool,
            vec![result(
                "other",
                "Keep this separate saved result.".repeat(2_000),
            )],
        );
        let user = CanonicalMessage::text(MessageRole::User, "Continue the review.");
        let empty = CanonicalMessage::new(MessageRole::System, Vec::new());
        let mut history = vec![call, mixed.clone(), untouched.clone(), user.clone(), empty];
        remove_first_message_and_counterpart(&mut history);

        assert_eq!(history.len(), 3, "keep the existing empty-row rule");
        assert_eq!(history[0].id, mixed.id);
        assert_eq!(history[0].metadata, mixed.metadata);
        assert_eq!(history[0].parts.as_slice(), &mixed.parts[1..]);
        assert_eq!(mixed.parts.len(), 2, "source page remains intact");
        assert_eq!(history[1], untouched);
        assert_eq!(history[2], user);
        assert!(
            std::ptr::eq(history[1].parts.as_slice(), untouched.parts.as_slice()),
            "an unrelated tool-result page must remain shared",
        );
        assert!(
            std::ptr::eq(history[2].parts.as_slice(), user.parts.as_slice()),
            "an unrelated text page must remain shared",
        );
    }
}
