//! Move owned storage payloads into the SDK's existing Value wire shape.
use anyhow::{Context, Result, ensure};
use proteus_module_sdk::contracts::{
    contracts::SessionStorageResponse,
    domain::{ToolContent, ToolResult},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart},
    storage::journal::{JournalEntry, JournalRecord, ModelResponseOutcome},
};
use serde_json::Value;
use std::mem;

// Move settings objects and tight strings. Preserve Serde's rebuild for
// lists: even a full array can hold a large producer allocation in the queue.
pub(super) fn writer_into_value(response: SessionStorageResponse) -> Result<Value> {
    fn reusable(value: &Value) -> bool {
        match value {
            Value::Array(_) => false,
            Value::Object(fields) => fields.values().all(reusable),
            Value::String(text) => text.len() == text.capacity(),
            _ => true,
        }
    }
    if let SessionStorageResponse::Metadata {
        document: Some(document),
    } = &response
        && !reusable(&document.value)
    {
        return Ok(serde_json::to_value(response)?);
    }
    into_value(response)
}

pub(super) fn into_value(mut response: SessionStorageResponse) -> Result<Value> {
    let (messages, path, missing): (_, &[&str], _) = match &mut response {
        SessionStorageResponse::Sessions { sessions } => {
            // Release each descriptor's paths, opaque key and preview as its
            // wire value takes their place. Keep the DTO envelope and row order.
            let summaries = mem::take(sessions);
            let mut result = serde_json::to_value(response)?;
            let rows = result
                .get_mut("sessions")
                .and_then(Value::as_array_mut)
                .context("serialized storage reply omitted its sessions array")?;
            rows.reserve_exact(summaries.len());
            for summary in summaries {
                rows.push(serde_json::to_value(summary)?);
            }
            return Ok(result);
        }
        SessionStorageResponse::Metadata {
            document: Some(document),
        } => {
            // The service has already hydrated and validated this Value.
            // Serialize the small envelope, not a second copy of the tree.
            let payload = mem::take(&mut document.value);
            let mut result = serde_json::to_value(response)?;
            let slot = result
                .get_mut("document")
                .and_then(|value| value.get_mut("value"))
                .context("serialized cache document omitted its value slot")?;
            ensure!(slot.is_null(), "serialized cache value slot changed");
            *slot = payload;
            return Ok(result);
        }
        SessionStorageResponse::Resumed { state } => (
            mem::take(&mut state.conversation.messages),
            &["state", "conversation", "messages"],
            "serialized storage resume state omitted its messages array",
        ),
        SessionStorageResponse::CommittedTurn { state } => (
            mem::take(&mut state.messages),
            &["state", "messages"],
            "serialized committed turn omitted its messages array",
        ),
        SessionStorageResponse::Conversation { conversation } => (
            mem::take(&mut conversation.messages),
            &["conversation", "messages"],
            "serialized storage conversation omitted its messages array",
        ),
        SessionStorageResponse::DisplaySnapshot {
            projection: Some(projection),
        } => (
            mem::take(&mut projection.state.conversation.messages),
            &["projection", "state", "conversation", "messages"],
            "serialized display snapshot omitted its messages array",
        ),
        // A commit and its later reconciliation carry the same canonical ACK.
        SessionStorageResponse::Committed { ack }
        | SessionStorageResponse::CommitStatus { ack: Some(ack) } => {
            let JournalEntry::HistoryMutated(history) = &mut ack.record.entry else {
                return Ok(serde_json::to_value(response)?);
            };
            (
                mem::take(&mut history.messages),
                &["ack", "record", "entry", "payload", "messages"],
                "serialized storage acknowledgement omitted its messages array",
            )
        }
        SessionStorageResponse::Records { page } => {
            let records = mem::take(&mut page.records);
            return records_into_value(response, records, &["page", "records"]);
        }
        SessionStorageResponse::DisplayTail { records, .. } => {
            let records = mem::take(records);
            return records_into_value(response, records, &["records"]);
        }
        _ => return Ok(serde_json::to_value(response)?),
    };
    restore_messages(serde_json::to_value(response)?, messages, path, missing)
}

fn records_into_value(
    response: SessionStorageResponse,
    records: Vec<JournalRecord>,
    path: &[&str],
) -> Result<Value> {
    let mut result = serde_json::to_value(response)?;
    let output = path
        .iter()
        .try_fold(&mut result, |node, field| node.get_mut(*field))
        .and_then(Value::as_array_mut)
        .context("serialized storage reply omitted its records array")?;
    output.reserve_exact(records.len());
    for mut record in records {
        let owned_messages: Option<(_, &[&str], _)> = match &mut record.entry {
            JournalEntry::HistoryMutated(mutation) => Some((
                mem::take(&mut mutation.messages),
                &["entry", "payload", "messages"],
                "serialized display history mutation omitted its messages array",
            )),
            JournalEntry::ModelRequestRecorded(recorded) => Some((
                mem::take(&mut recorded.request.messages),
                &["entry", "payload", "request", "messages"],
                "serialized recorded model request omitted its messages array",
            )),
            JournalEntry::ModelResponseRecorded(recorded) => match &mut recorded.outcome {
                ModelResponseOutcome::Response { response } => Some((
                    mem::take(&mut response.messages),
                    &["entry", "payload", "outcome", "response", "messages"],
                    "serialized recorded model response omitted its messages array",
                )),
                ModelResponseOutcome::Error { .. } => None,
            },
            _ => None,
        };
        if let Some((messages, path, missing)) = owned_messages {
            output.push(restore_messages(
                serde_json::to_value(record)?,
                messages,
                path,
                missing,
            )?);
        } else if let JournalEntry::ModelMessageRecorded(recorded) = &mut record.entry {
            let parts = mem::take(&mut recorded.message.parts);
            let mut value = serde_json::to_value(record)?;
            let message = value
                .get_mut("entry")
                .and_then(|entry| entry.get_mut("payload"))
                .and_then(|payload| payload.get_mut("message"))
                .context("serialized recorded model message is missing")?;
            restore_parts(message, parts)?;
            output.push(value);
        } else if let JournalEntry::ToolResultRecorded(recorded)
        | JournalEntry::ToolEffectRecorded(recorded) = &mut record.entry
        {
            let strings = ToolResultPayload::take(&mut recorded.result);
            let mut value = serde_json::to_value(record)?;
            strings.restore(&mut value, &["entry", "payload", "result"])?;
            output.push(value);
        } else {
            output.push(serde_json::to_value(record)?);
        }
    }
    Ok(result)
}

const MIN_COMPACT_LEAF_BYTES: usize = 4 * 1024;

fn take_compact_string(text: &mut String) -> Option<String> {
    (text.len() >= MIN_COMPACT_LEAF_BYTES && text.capacity() == text.len()).then(|| mem::take(text))
}

fn take_reasoning_strings(
    payload: &mut ContentPart,
) -> Option<(&'static str, [Option<String>; 2])> {
    let (variant, strings) = match payload {
        ContentPart::ReasoningSummary { text } => {
            ("ReasoningSummary", [take_compact_string(text), None])
        }
        ContentPart::Reasoning { text, signature } => (
            "Reasoning",
            // Keep the Option discriminant, including Some(empty).
            [
                take_compact_string(text),
                signature.as_mut().and_then(take_compact_string),
            ],
        ),
        _ => return None,
    };
    strings
        .iter()
        .any(Option::is_some)
        .then_some((variant, strings))
}

// Opaque data can retain spare capacity after decode. Only lift a known,
// large string that is already as compact as the serializer's copy. Keep
// rebuilding all surrounding objects and arrays in their original order.
fn take_compact_opaque_leaf(format: &str, data: &mut Value) -> Option<(&'static str, String)> {
    let item_type = data.get("type").and_then(Value::as_str);
    let field = match (format, item_type) {
        ("openai.responses.compaction.v1", Some("compaction")) => "encrypted_content",
        ("anthropic.messages.redacted_thinking", Some("redacted_thinking")) => "data",
        _ => return None,
    };
    let Value::String(text) = data.get_mut(field)? else {
        return None;
    };
    take_compact_string(text).map(|text| (field, text))
}

// Fill only an existing empty slot emitted by the DTO serializer. Never
// insert a key (which could change wire order) or overwrite another value.
fn restore_string(
    slot: Option<&mut Value>,
    text: String,
    missing: &'static str,
    changed: &'static str,
) -> Result<()> {
    let slot = slot.context(missing)?;
    ensure!(slot.as_str() == Some(""), "{changed}");
    *slot = Value::String(text);
    Ok(())
}

struct ToolResultPayload([Option<String>; 2], Vec<ToolContent>);

impl ToolResultPayload {
    fn take(result: &mut ToolResult) -> Self {
        Self(
            [
                take_compact_string(&mut result.output),
                result.error.as_mut().and_then(take_compact_string),
            ],
            mem::take(&mut result.content),
        )
    }

    fn restore(self, envelope: &mut Value, path: &[&str]) -> Result<()> {
        if self.0.iter().all(Option::is_none) && self.1.is_empty() {
            return Ok(());
        }
        let mut result = envelope;
        for segment in path {
            result = result
                .get_mut(*segment)
                .context("serialized display tool result omitted its payload")?;
        }
        for (field, text) in ["output", "error"].into_iter().zip(self.0) {
            if let Some(text) = text {
                restore_string(
                    result.get_mut(field),
                    text,
                    "serialized display tool result omitted its string slot",
                    "serialized display tool result string slot changed",
                )?;
            }
        }
        if !self.1.is_empty() {
            let content = result
                .get_mut("content")
                .and_then(Value::as_array_mut)
                .context("serialized display tool result omitted its content array")?;
            content.reserve_exact(self.1.len());
            for mut item in self.1 {
                // Lift only already-compact strings, using the same field
                // ordering emitted by the canonical DTO for each content item.
                let moved = match &mut item {
                    ToolContent::Text { text } => {
                        take_compact_string(text).map(|text| ("text", text))
                    }
                    ToolContent::Image { data, .. } | ToolContent::Binary { data, .. } => {
                        take_compact_string(data).map(|data| ("data", data))
                    }
                    _ => None,
                };
                let mut value = serde_json::to_value(item)?;
                if let Some((field, text)) = moved {
                    restore_string(
                        value.get_mut(field),
                        text,
                        "serialized display tool content omitted its payload slot",
                        "serialized display tool content payload slot changed",
                    )?;
                }
                content.push(value);
            }
        }
        Ok(())
    }
}

// The caller selects the DTO slot; lookup, order and owned-leaf restoration
// are shared by ordinary conversation, display snapshot and journal replies.
fn restore_messages(
    mut envelope: Value,
    messages: Vec<CanonicalMessage>,
    path: &[&str],
    missing: &'static str,
) -> Result<Value> {
    let serialized_messages = path
        .iter()
        .try_fold(&mut envelope, |node, field| node.get_mut(*field))
        .and_then(Value::as_array_mut)
        .context(missing)?;
    serialized_messages.reserve_exact(messages.len());

    // Use the pinned DTO serializer to emit every key and its position. Only
    // replace existing content slots; insertion could change preserve_order.
    for mut message in messages {
        let parts = mem::take(&mut message.parts);
        let mut value = serde_json::to_value(message)?;
        restore_parts(&mut value, parts)?;
        serialized_messages.push(value);
    }
    Ok(envelope)
}

fn restore_parts(value: &mut Value, parts: Vec<CanonicalPart>) -> Result<()> {
    if let Some(serialized_parts) = value.get_mut("parts").and_then(Value::as_array_mut) {
        serialized_parts.reserve_exact(parts.len());
        for mut part in parts {
            let tool_result = match &mut part.payload {
                ContentPart::ToolResult { result } => Some(ToolResultPayload::take(result)),
                _ => None,
            };
            let owned_text: Option<(_, &[&str])> = match &mut part.payload {
                ContentPart::ToolCall { call } => call
                    .raw_arguments
                    .as_mut()
                    .and_then(take_compact_string)
                    .map(|raw| (raw, &["payload", "ToolCall", "call", "raw_arguments"][..])),
                // A pending wire reply must not retain spare capacity from a producer.
                ContentPart::Text { text } if text.len() == text.capacity() => {
                    Some((mem::take(text), &["payload", "Text", "text"]))
                }
                ContentPart::Context { chunk } => take_compact_string(&mut chunk.content)
                    .map(|text| (text, &["payload", "Context", "chunk", "content"][..])),
                ContentPart::FileRef {
                    content: Some(text),
                    ..
                } => take_compact_string(text)
                    .map(|text| (text, &["payload", "FileRef", "content"][..])),
                _ => None,
            };
            let opaque_leaf = match &mut part.payload {
                ContentPart::Opaque { format, data } => take_compact_opaque_leaf(format, data),
                _ => None,
            };
            let reasoning = take_reasoning_strings(&mut part.payload);
            let mut value = serde_json::to_value(part)?;
            if let Some((variant, strings)) = reasoning {
                let payload = value
                    .get_mut("payload")
                    .and_then(|value| value.get_mut(variant))
                    .context("serialized display reasoning omitted its payload")?;
                for (field, text) in ["text", "signature"].into_iter().zip(strings) {
                    if let Some(text) = text {
                        restore_string(
                            payload.get_mut(field),
                            text,
                            "serialized display reasoning omitted its string slot",
                            "serialized display reasoning string slot changed",
                        )?;
                    }
                }
            }
            if let Some((text, path)) = owned_text {
                restore_string(
                    path.iter()
                        .try_fold(&mut value, |node, field| node.get_mut(*field)),
                    text,
                    "serialized display text omitted its string slot",
                    "serialized display text slot changed",
                )?;
            }
            if let Some((field, text)) = opaque_leaf {
                restore_string(
                    value
                        .get_mut("payload")
                        .and_then(|value| value.get_mut("Opaque"))
                        .and_then(|value| value.get_mut("data"))
                        .and_then(|value| value.get_mut(field)),
                    text,
                    "serialized opaque display part omitted its string slot",
                    "serialized opaque display string slot changed",
                )?;
            }
            if let Some(strings) = tool_result {
                strings.restore(&mut value, &["payload", "ToolResult", "result"])?;
            }
            serialized_parts.push(value);
        }
        Ok(())
    } else {
        anyhow::bail!("serialized display message omitted its parts array")
    }
}
