use std::collections::HashSet;

use proteus_contracts::{
    domain::{MessageId, ToolResult},
    model_standard::{CanonicalMessage, ContentPart, MessageRole, PartScope},
};

pub(crate) fn tool_result_message(result: ToolResult) -> CanonicalMessage {
    let call_id = result.call_id.clone();
    CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }])
        .with_tool_call_id(call_id)
}

/// Pinned Codex context_manager/normalize.rs: missing call outputs become
/// prompt-only "aborted" outputs. This does not assert whether an effect ran.
/// The journal and durable history retain the original unresolved call.
pub(crate) fn missing_tool_outputs(
    messages: &[CanonicalMessage],
) -> Vec<(usize, CanonicalMessage)> {
    // Opaque Assistant/Tool prefix rows have no parts. Never infer calls or
    // missing outputs from their role, IDs, or digest. A projected tool may
    // still carry the ID of an explicitly visible call.
    let parts = messages
        .iter()
        .enumerate()
        .flat_map(|(index, message)| message.parts.iter().map(move |part| (index, part)));
    let results = parts.clone().filter_map(|(_, part)| match &part.payload {
        ContentPart::ToolResult { result } => Some(&result.call_id),
        _ => None,
    });
    let mut calls = parts.filter_map(|(index, part)| match &part.payload {
        ContentPart::ToolCall { call } => Some((index, &call.id)),
        _ => None,
    });
    // One forward-only result cursor proves that the usual ordered calls are
    // already closed without indexing the entire history. Non-tool parts do
    // not affect this comparison. Stop at the first mismatch.
    let mut cursor = results.clone();
    let Some(first) = calls.find(|(_, id)| cursor.next() != Some(*id)) else {
        return Vec::new();
    };

    // Keep references out of the ordered fast path: projected pairs have
    // neither visible part and must not force a full result index.
    let mut results = results.chain(messages.iter().filter_map(|row| {
        row.tool_call_id
            .as_ref()
            .filter(|_| row.role == MessageRole::Tool && is_history_ref(row))
    }));

    let aborted = |id: &str| {
        let mut output = tool_result_message(ToolResult::error(id.to_owned(), "aborted"));
        output.parts[0].scope = PartScope::Request;
        output
    };
    // A single unproven call needs one membership check, not an index
    // of the whole chat. An earlier result can still close a reused ID.
    let Some(second) = calls.next() else {
        let (index, id) = first;
        if !results.any(|result| result == id) {
            return vec![(index + 1, aborted(id))];
        }
        return Vec::new();
    };

    let completed: HashSet<_> = results.collect();
    let mut inserts = Vec::new();
    for (index, id) in [first, second].into_iter().chain(calls) {
        if !completed.contains(id) {
            inserts.push((index + 1, aborted(id)));
        }
    }
    inserts
}

pub(crate) fn is_history_ref(message: &CanonicalMessage) -> bool {
    message.parts.is_empty()
        && matches!(message.role, MessageRole::Assistant | MessageRole::Tool)
        && message
            .metadata
            .get(proteus_contracts::contracts::HISTORY_REF_KEY)
            .is_some()
}

#[cfg(test)]
pub(crate) fn normalize_missing_tool_outputs(messages: &mut Vec<CanonicalMessage>) {
    for (index, row) in missing_tool_outputs(messages).into_iter().rev() {
        messages.insert(index, row);
    }
}

pub(crate) fn current_user_index(
    messages: &[CanonicalMessage],
    current_user_message_id: MessageId,
) -> Option<usize> {
    messages
        .iter()
        .position(|message| message.id == current_user_message_id)
}

/// Only a nonempty message made entirely of request parts is transient.
/// Workflow phase labels never decide whether a message is durable.
pub(crate) fn is_request_only(message: &CanonicalMessage) -> bool {
    !message.parts.is_empty()
        && message
            .parts
            .iter()
            .all(|part| part.scope == PartScope::Request)
}
