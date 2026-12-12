//! Move owned storage payloads into the SDK's existing Value wire shape.
use anyhow::{Context, Result, ensure};
use proteus_module_sdk::contracts::{
    contracts::SessionStorageResponse,
    domain::{ToolCall, ToolContent, ToolResult},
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

type MessageSlot = (Vec<CanonicalMessage>, &'static [&'static str], &'static str);

pub(super) fn into_value(mut response: SessionStorageResponse) -> Result<Value> {
    let slot: MessageSlot = match &mut response {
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
        SessionStorageResponse::Candidates { sessions } => {
            // Keep the DTO serializer for every field except opaque JSON
            // locators, which are already owned and may contain two paths.
            let keys: Vec<_> = sessions
                .iter_mut()
                .map(|row| mem::take(&mut row.session.key).into_boxed_str())
                .collect();
            let mut result = serde_json::to_value(response)?;
            let rows = result
                .get_mut("sessions")
                .and_then(Value::as_array_mut)
                .context("serialized storage reply omitted its sessions array")?;
            ensure!(
                rows.len() == keys.len(),
                "serialized candidate count changed"
            );
            for (row, key) in rows.iter_mut().zip(keys) {
                let slot = row
                    .get_mut("session")
                    .and_then(|session| session.get_mut("key"))
                    .context("serialized candidate omitted its locator key")?;
                ensure!(
                    slot.as_str() == Some(""),
                    "serialized candidate key changed"
                );
                *slot = Value::String(key.into_string());
            }
            return Ok(result);
        }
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
            let payload = RecordPayload::take(&mut ack.record.entry);
            let mut value = serde_json::to_value(response)?;
            if let Some(payload) = payload {
                let record = value
                    .get_mut("ack")
                    .and_then(|ack| ack.get_mut("record"))
                    .context("serialized acknowledgement omitted its record")?;
                payload.restore(record)?;
            }
            return Ok(value);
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
    let mut value = serde_json::to_value(response)?;
    restore_messages(&mut value, slot)?;
    Ok(value)
}

// A journal record has the same shape in a page, a tail and a commit ACK.
// Only the caller needs to know which envelope contains it.
enum RecordPayload {
    Messages(MessageSlot),
    Parts(Vec<CanonicalPart>),
    Call(ToolCallPayload),
    Result(ToolResultPayload),
}

impl RecordPayload {
    fn take(entry: &mut JournalEntry) -> Option<Self> {
        Some(match entry {
            JournalEntry::HistoryMutated(mutation) => Self::Messages((
                mem::take(&mut mutation.messages),
                &["messages"],
                "serialized display history mutation omitted its messages array",
            )),
            JournalEntry::ModelRequestRecorded(recorded) => Self::Messages((
                mem::take(&mut recorded.request.messages),
                &["request", "messages"],
                "serialized recorded model request omitted its messages array",
            )),
            JournalEntry::ModelResponseRecorded(recorded) => {
                Self::Messages(match &mut recorded.outcome {
                    ModelResponseOutcome::Response { response } => (
                        mem::take(&mut response.messages),
                        &["outcome", "response", "messages"],
                        "serialized recorded model response omitted its messages array",
                    ),
                    ModelResponseOutcome::Error { failure } => {
                        if failure.completed_messages.is_empty() {
                            return None;
                        }
                        (
                            mem::take(&mut failure.completed_messages),
                            &["outcome", "failure", "completed_messages"],
                            "serialized model failure omitted its completed messages array",
                        )
                    }
                })
            }
            JournalEntry::ModelMessageRecorded(recorded) => {
                Self::Parts(mem::take(&mut recorded.message.parts))
            }
            JournalEntry::ToolCallRecorded(recorded) => {
                Self::Call(ToolCallPayload::take(&mut recorded.call)?)
            }
            JournalEntry::ToolResultRecorded(recorded)
            | JournalEntry::ToolEffectRecorded(recorded) => {
                Self::Result(ToolResultPayload::take(&mut recorded.result))
            }
            _ => return None,
        })
    }

    fn restore(self, record: &mut Value) -> Result<()> {
        let payload = record
            .get_mut("entry")
            .and_then(|entry| entry.get_mut("payload"))
            .context("serialized journal record omitted its payload")?;
        match self {
            Self::Messages(slot) => restore_messages(payload, slot),
            Self::Parts(parts) => {
                let message = payload
                    .get_mut("message")
                    .context("serialized recorded model message is missing")?;
                restore_parts(message, parts)
            }
            Self::Call(call) => call.restore(payload.get_mut("call")),
            Self::Result(result) => result.restore(payload, &["result"]),
        }
    }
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
        let payload = RecordPayload::take(&mut record.entry);
        let mut value = serde_json::to_value(record)?;
        if let Some(payload) = payload {
            payload.restore(&mut value)?;
        }
        output.push(value);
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

// A malformed provider payload can be a bare string, and free-form or
// patch calls often have one string field. Rebuild the object (including
// its key) with Serde; don't carry any spare map capacity into the queue.
fn single_argument(args: &mut Value) -> Option<&mut Value> {
    match args {
        Value::String(_) => Some(args),
        Value::Object(fields) if fields.len() == 1 => fields.values_mut().next(),
        _ => None,
    }
}

struct ToolCallPayload {
    raw: Option<String>,
    argument: Option<String>,
}

impl ToolCallPayload {
    fn take(call: &mut ToolCall) -> Option<Self> {
        let raw = call.raw_arguments.as_mut().and_then(take_compact_string);
        let argument = match single_argument(&mut call.args) {
            Some(Value::String(text)) => take_compact_string(text),
            _ => None,
        };
        (raw.is_some() || argument.is_some()).then_some(Self { raw, argument })
    }

    fn restore(self, call: Option<&mut Value>) -> Result<()> {
        let call = call.context("serialized tool call is missing")?;
        if let Some(raw) = self.raw {
            restore_string(
                call.get_mut("raw_arguments"),
                raw,
                "serialized tool call omitted its original arguments",
                "serialized tool call original arguments changed",
            )?;
        }
        if let Some(text) = self.argument {
            restore_string(
                call.get_mut("args").and_then(single_argument),
                text,
                "serialized tool call omitted its argument",
                "serialized tool call argument changed",
            )?;
        }
        Ok(())
    }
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
fn restore_messages(envelope: &mut Value, (messages, path, missing): MessageSlot) -> Result<()> {
    let serialized_messages = path
        .iter()
        .try_fold(envelope, |node, field| node.get_mut(*field))
        .and_then(Value::as_array_mut)
        .context(missing)?;
    // Map directly from the owned vector so the collector can reuse its
    // allocation. Box the result to discard spare input capacity before enqueueing it.
    *serialized_messages = messages
        .into_iter()
        .map(|mut message| {
            let parts = mem::take(&mut message.parts);
            let mut value = serde_json::to_value(message)?;
            restore_parts(&mut value, parts)?;
            Ok(value)
        })
        .collect::<Result<Box<[_]>>>()?
        .into_vec();
    Ok(())
}

fn restore_parts(value: &mut Value, parts: Vec<CanonicalPart>) -> Result<()> {
    if let Some(serialized_parts) = value.get_mut("parts").and_then(Value::as_array_mut) {
        serialized_parts.reserve_exact(parts.len());
        for mut part in parts {
            let tool_result = match &mut part.payload {
                ContentPart::ToolResult { result } => Some(ToolResultPayload::take(result)),
                _ => None,
            };
            let tool_call = match &mut part.payload {
                ContentPart::ToolCall { call } => ToolCallPayload::take(call),
                _ => None,
            };
            let owned_text: Option<(_, &[&str])> = match &mut part.payload {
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
            if let Some(payload) = tool_call {
                payload.restore(
                    value
                        .get_mut("payload")
                        .and_then(|v| v.get_mut("ToolCall"))
                        .and_then(|v| v.get_mut("call")),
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
