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
pub(crate) fn normalize_missing_tool_outputs(messages: &mut Vec<CanonicalMessage>) {
    let parts = messages
        .iter()
        .enumerate()
        .flat_map(|(index, message)| message.parts.iter().map(move |part| (index, part)));
    let mut results = parts.clone().filter_map(|(_, part)| match &part.payload {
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
        return;
    };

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
            messages.insert(index + 1, aborted(id));
        }
        return;
    };

    let completed: HashSet<_> = results.collect();
    let mut inserts = Vec::new();
    for (index, id) in [first, second].into_iter().chain(calls) {
        if !completed.contains(id) {
            inserts.push((index + 1, aborted(id)));
        }
    }
    insert_ordered(messages, inserts);
}

/// Positions refer to the original history. Preserve arrival order at equal
/// positions without shifting the whole remaining conversation for each edit.
pub(super) fn insert_ordered(
    messages: &mut Vec<CanonicalMessage>,
    inserts: Vec<(usize, CanonicalMessage)>,
) {
    if inserts.is_empty() {
        return;
    }
    let mut start = inserts[0].0;
    messages.reserve_exact(inserts.len());
    if start == messages.len() {
        messages.extend(inserts.into_iter().map(|(_, row)| row));
        return;
    }
    if inserts.len() <= 4 {
        for (index, row) in inserts.into_iter().rev() {
            messages.insert(index, row);
        }
        return;
    }
    let mut tail = messages.split_off(start).into_iter();
    for (index, row) in inserts {
        messages.extend(tail.by_ref().take(index - start));
        messages.push(row);
        start = index;
    }
    messages.extend(tail);
}

pub(crate) fn current_user_index(
    messages: &[CanonicalMessage],
    current_user_message_id: MessageId,
) -> Option<usize> {
    messages
        .iter()
        .position(|message| message.id == current_user_message_id)
}

pub(crate) fn persistent_messages_from_model_messages(
    messages: &[CanonicalMessage],
) -> Vec<CanonicalMessage> {
    messages
        .iter()
        .filter(|message| !is_request_only(message))
        .cloned()
        .collect()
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
