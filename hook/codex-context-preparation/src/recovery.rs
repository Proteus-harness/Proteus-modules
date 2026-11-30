//! Local summary retry and context-window recovery at the compactor boundary.
use crate::{
    host_call::{retry_delay, wait_for_retry},
    summary::try_model_summary,
};
use proteus_contracts::{
    contracts::ContextPreparationInput,
    model_standard::{CanonicalMessage, ContentPart, ModelFailureKind},
    process_module::{HookModuleHost, ProcessModuleError},
};
use std::collections::HashSet;

pub(crate) fn complete_summary_with_recovery(
    input: &ContextPreparationInput,
    config: &crate::config::CompactorConfig,
    mut history: Vec<CanonicalMessage>,
    host: &mut dyn HookModuleHost,
) -> Result<String, ProcessModuleError> {
    let max_retries = config.stream_max_retries;
    let mut retries = 0;
    loop {
        match try_model_summary(input, &history, host) {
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
                    wait_for_retry(host, retry_delay(retries))?;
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
    let mut call_ids = removed
        .tool_call_id
        .as_deref()
        .into_iter()
        .chain(removed.parts.iter().filter_map(part_call_id));
    let Some(first_id) = call_ids.next() else {
        return;
    };
    let mut additional_ids = None;
    for id in call_ids.filter(|id| *id != first_id) {
        additional_ids.get_or_insert_with(HashSet::new).insert(id);
    }
    let is_counterpart =
        |id: &str| id == first_id || additional_ids.as_ref().is_some_and(|ids| ids.contains(id));
    history.retain_mut(|message| {
        if message.tool_call_id.as_deref().is_some_and(&is_counterpart) {
            return false;
        }
        message
            .parts
            .retain(|part| !part_call_id(part).is_some_and(&is_counterpart));
        !message.parts.is_empty()
    });
}

fn part_call_id(part: &proteus_contracts::model_standard::CanonicalPart) -> Option<&str> {
    match &part.payload {
        ContentPart::ToolCall { call } => Some(call.id.as_str()),
        ContentPart::ToolResult { result } => Some(result.call_id.as_str()),
        _ => None,
    }
}
