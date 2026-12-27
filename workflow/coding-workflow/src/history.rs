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
    // The common history prefix has each call followed by its result.
    // Prove those pairs in one walk, only cutting at complete row boundaries.
    let prefix = closed_tool_prefix(messages);
    if prefix == messages.len() {
        return Vec::new();
    }
    let parts = messages[prefix..]
        .iter()
        .enumerate()
        .flat_map(|(index, message)| message.parts.iter().map(move |part| (prefix + index, part)));
    let suffix_results = parts.clone().filter_map(|(_, part)| match &part.payload {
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
    let mut cursor = suffix_results.clone();
    let Some(first) = calls.find(|(_, id)| cursor.next() != Some(*id)) else {
        return Vec::new();
    };

    // Keep references out of the ordered fast path: projected pairs have
    // neither visible part and must not force a full result index.
    // A reused ID in the unresolved suffix can be closed by a result
    // anywhere in the original chat, including the already proven prefix.

    let aborted = |id: &str| {
        let mut output = tool_result_message(ToolResult::error(id.to_owned(), "aborted"));
        output.parts[0].scope = PartScope::Request;
        output
    };
    // A single unproven call needs one membership check, not an index
    // of the whole chat. An earlier result can still close a reused ID.
    let Some(second) = calls.next() else {
        let (index, id) = first;
        if !has_completion(messages, id) {
            return vec![(index + 1, aborted(id))];
        }
        return Vec::new();
    };

    let results = messages
        .iter()
        .flat_map(|row| &row.parts)
        .filter_map(|part| match &part.payload {
            ContentPart::ToolResult { result } => Some(&result.call_id),
            _ => None,
        })
        .chain(messages.iter().filter_map(|row| {
            row.tool_call_id
                .as_ref()
                .filter(|_| row.role == MessageRole::Tool && is_history_ref(row))
        }));

    let pending = [first, second].into_iter().chain(calls);
    let completed = completion_evidence(
        pending.clone().map(|(_, id)| id.as_str()),
        results.map(String::as_str),
    );
    let mut inserts = Vec::new();
    for (index, id) in pending {
        if !completed.is_complete(id) {
            inserts.push((index + 1, aborted(id)));
        }
    }
    inserts
}

// For one pending call, test that ID before looking up an opaque row's
// marker, and consult both kinds of evidence in a single history walk.
fn has_completion(messages: &[CanonicalMessage], id: &str) -> bool {
    messages.iter().any(|row| {
        if row.parts.is_empty() {
            row.role == MessageRole::Tool
                && row.tool_call_id.as_deref() == Some(id)
                && is_history_ref(row)
        } else {
            row.parts.iter().any(|part| {
                matches!(&part.payload, ContentPart::ToolResult { result } if result.call_id == id)
            })
        }
    })
}

fn closed_tool_prefix(messages: &[CanonicalMessage]) -> usize {
    // Parallel, reversed, or unusually far apart pairs use the general
    // two-cursor matcher. Bound duplicate work on a pending call whose result
    // is far away, without imposing any limit on actual history or recovery.
    const LOOKAHEAD_ROWS: usize = 64;
    let mut closed = 0;
    let mut pending: Option<&str> = None;
    for (index, message) in messages.iter().enumerate() {
        if index - closed >= LOOKAHEAD_ROWS {
            break;
        }
        for part in &message.parts {
            match &part.payload {
                ContentPart::ToolCall { call } => {
                    if pending.replace(call.id.as_str()).is_some() {
                        return closed;
                    }
                }
                ContentPart::ToolResult { result } => {
                    if pending.take() != Some(result.call_id.as_str()) {
                        return closed;
                    }
                }
                _ => {}
            }
        }
        if pending.is_none() {
            closed = index + 1;
        }
    }
    closed
}

enum CompletionEvidence<'a> {
    Completed(HashSet<&'a str>),
    Missing(HashSet<&'a str>),
}

impl CompletionEvidence<'_> {
    fn is_complete(&self, id: &str) -> bool {
        match self {
            Self::Completed(ids) => ids.contains(id),
            Self::Missing(ids) => !ids.contains(id),
        }
    }
}

fn completion_evidence<'a>(
    pending: impl Iterator<Item = &'a str>,
    completed: impl Iterator<Item = &'a str>,
) -> CompletionEvidence<'a> {
    // Sparse recovery usually means only the last few candidates are unproven.
    // Index those IDs, not every completed call in the restored chat. If the
    // unproven suffix is large, keep the existing completed-index strategy.
    const SPARSE_LIMIT: usize = 8;
    let mut pending = pending.fuse();
    let short: [Option<&str>; SPARSE_LIMIT] = std::array::from_fn(|_| pending.next());
    if pending.next().is_some() {
        return CompletionEvidence::Completed(completed.collect());
    }
    let mut missing: HashSet<_> = short.into_iter().flatten().collect();
    for result in completed {
        missing.remove(result);
        if missing.is_empty() {
            break;
        }
    }
    CompletionEvidence::Missing(missing)
}

#[test]
fn short_unproven_tail_does_not_index_the_completed_history() {
    use proteus_contracts::domain::ToolCall;
    use serde_json::json;

    let ids: Vec<_> = (0..12_000)
        .map(|i| format!("already-finished-{i}"))
        .collect();
    let pending = ["one-open", "reused", "two-open", "one-open"];
    let completed = ids.iter().map(String::as_str).chain(["reused"]);
    let evidence = completion_evidence(pending.into_iter(), completed);
    assert!(matches!(&evidence, CompletionEvidence::Missing(open) if open.len() == 2));
    assert!(evidence.is_complete("reused"));

    let mut history: Vec<_> = ids
        .iter()
        .map(|id| tool_result_message(ToolResult::ok(id.clone(), "prior output")))
        .collect();
    history.push(tool_result_message(ToolResult::ok(
        "reused".into(),
        "prior output",
    )));
    history.push(CanonicalMessage::new(
        MessageRole::Assistant,
        pending
            .into_iter()
            .map(|id| ContentPart::ToolCall {
                call: ToolCall::new(id, "fixture_read", json!({})),
            })
            .collect(),
    ));
    let recovered = missing_tool_outputs(&history);
    assert_eq!(recovered.len(), 3);
    let expected = ["one-open", "two-open", "one-open"];
    for ((position, row), id) in recovered.iter().zip(expected) {
        assert_eq!(*position, history.len());
        assert_eq!(row.tool_call_id.as_deref(), Some(id));
        assert_eq!(row.parts[0].scope, PartScope::Request);
    }
}

#[test]
fn paired_history_skips_only_whole_closed_rows_and_preserves_prior_results() {
    use proteus_contracts::domain::ToolCall;

    let call = |id| ContentPart::ToolCall {
        call: ToolCall::new(id, "fixture_read", serde_json::json!({})),
    };
    let declaration = |id| CanonicalMessage::new(MessageRole::Assistant, vec![call(id)]);
    let reply = |id: &str| tool_result_message(ToolResult::ok(id.into(), "saved text"));
    let mut chat = vec![
        CanonicalMessage::text(MessageRole::User, "first"),
        declaration("reused"),
        reply("reused"),
        CanonicalMessage::text(MessageRole::Assistant, "worked"),
    ];
    assert_eq!(closed_tool_prefix(&chat), chat.len());
    assert!(missing_tool_outputs(&chat).is_empty());

    // An outstanding call in a row that names multiple calls means the
    // cut must remain before that entire row.
    chat.extend([
        CanonicalMessage::new(MessageRole::Assistant, vec![call("reused"), call("open")]),
        reply("reused"),
    ]);
    assert_eq!(closed_tool_prefix(&chat), 4);
    let recovered = missing_tool_outputs(&chat);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].0, 5);
    assert_eq!(recovered[0].1.tool_call_id.as_deref(), Some("open"));

    // No local result closes this repeated declaration. The fallback must
    // still consult the earlier result in the prefix.
    chat.truncate(4);
    let same_row = |last| {
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                call("same-row-complete"),
                ContentPart::ToolResult {
                    result: ToolResult::ok("same-row-complete".into(), "done"),
                },
                call(last),
            ],
        )
    };
    chat.push(same_row("open"));
    assert_eq!(closed_tool_prefix(&chat), 4);
    let recovered = missing_tool_outputs(&chat);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].0, 5);
    assert_eq!(recovered[0].1.tool_call_id.as_deref(), Some("open"));

    chat.truncate(4);
    chat.push(declaration("reused"));
    assert_eq!(closed_tool_prefix(&chat), 4);
    assert!(missing_tool_outputs(&chat).is_empty());

    chat.insert(0, reply("open"));
    assert_eq!(closed_tool_prefix(&chat), 0);
    assert!(missing_tool_outputs(&chat).is_empty());
}

#[test]
fn single_pending_call_preserves_visible_and_projected_completion_evidence() {
    use proteus_contracts::{contracts::HISTORY_REF_KEY, domain::ToolCall};
    use serde_json::json;

    let marker = || json!({ (HISTORY_REF_KEY): "ab".repeat(32) });
    let prefix = [
        CanonicalMessage::new(MessageRole::Tool, vec![])
            .with_tool_call_id("opaque".into())
            .with_metadata(marker()),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("visible".into(), "kept"),
            }],
        ),
        CanonicalMessage::new(MessageRole::Assistant, vec![])
            .with_tool_call_id("assistant".into())
            .with_metadata(marker()),
        CanonicalMessage::text(MessageRole::Tool, "not an opaque result")
            .with_tool_call_id("nonempty".into())
            .with_metadata(marker()),
        CanonicalMessage::new(MessageRole::Tool, vec![]).with_tool_call_id("bare".into()),
    ];
    for (id, present) in [
        ("opaque", true),
        ("visible", true),
        ("assistant", false),
        ("nonempty", false),
        ("bare", false),
        ("absent", false),
    ] {
        let mut messages = prefix.to_vec();
        messages.push(CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new(id, "read_file", json!({})),
            }],
        ));
        let actual = missing_tool_outputs(&messages);
        if present {
            assert!(actual.is_empty(), "{id}");
        } else {
            assert_eq!(actual.len(), 1, "{id}");
            assert_eq!(actual[0].0, messages.len());
            assert_eq!(actual[0].1.tool_call_id.as_deref(), Some(id));
            assert_eq!(actual[0].1.parts[0].scope, PartScope::Request);
        }
    }
}

#[test]
fn ordered_history_with_a_late_reply_uses_the_general_matcher() {
    use proteus_contracts::domain::ToolCall;

    let mut rows = vec![CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ToolCall {
            call: ToolCall::new("read", "fixture_read", serde_json::json!({})),
        }],
    )];
    rows.extend((0..2048).map(|_| CanonicalMessage::text(MessageRole::User, "continued")));
    rows.push(tool_result_message(ToolResult::ok("read".into(), "done")));
    assert_eq!(closed_tool_prefix(&rows), 0);
    assert!(missing_tool_outputs(&rows).is_empty());
}

pub(crate) fn is_history_ref(message: &CanonicalMessage) -> bool {
    message.parts.is_empty()
        && matches!(message.role, MessageRole::Assistant | MessageRole::Tool)
        && message.metadata.is_history_ref()
}

#[cfg(test)]
pub(crate) fn normalize_missing_tool_outputs(messages: &mut Vec<CanonicalMessage>) {
    for (index, row) in missing_tool_outputs(messages).into_iter().rev() {
        messages.insert(index, row);
    }
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static ANCHOR_SEARCHED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn current_user_index(
    messages: &[CanonicalMessage],
    current_user_message_id: MessageId,
) -> Option<usize> {
    let position = messages
        .iter()
        .position(|message| message.id == current_user_message_id);
    #[cfg(test)]
    ANCHOR_SEARCHED_ROWS.with(|rows| {
        rows.set(rows.get() + position.map_or(messages.len(), |index| index + 1));
    });
    position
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
