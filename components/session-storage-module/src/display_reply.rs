//! Move owned storage payloads into the SDK's existing Value wire shape.
use anyhow::{Context, Result, ensure};
use proteus_module_sdk::contracts::{
    contracts::SessionStorageResponse,
    model_standard::{CanonicalMessage, CanonicalPart},
    storage::journal::{JournalEntry, JournalRecord, ModelResponseOutcome},
};
use serde_json::Value;
use std::mem;

use proteus_canonical_wire::{
    MessageSlot, ToolCallPayload, ToolResultPayload, restore_messages, restore_parts,
    restore_string, slot_at, take_compact_string,
};

#[derive(Clone, Copy)]
pub(super) enum Route {
    Writer,
    Cancellable,
}

// Move settings objects and tight strings. Preserve Serde's rebuild for
// lists: even a full array can hold a large producer allocation in the queue.
fn reusable_writer_value(value: &Value) -> bool {
    match value {
        Value::Array(_) => false,
        Value::Object(fields) => fields.values().all(reusable_writer_value),
        Value::String(text) => text.len() == text.capacity(),
        _ => true,
    }
}

/// The storage lock has been released; only this invocation pins the read
/// while constructing the ordinary Value consumed by the transport.
pub(super) fn writer_history_into_value(
    response: SessionStorageResponse,
    history: &[CanonicalMessage],
) -> Result<Value> {
    let path: &[&str] = match &response {
        SessionStorageResponse::Resumed { .. } => &["state", "conversation", "messages"],
        SessionStorageResponse::CommittedTurn { .. } => &["state", "messages"],
        SessionStorageResponse::Conversation { .. } => &["conversation", "messages"],
        _ => anyhow::bail!("not a writer history response"),
    };
    let mut wire = serde_json::to_value(response)?;
    let slot = slot_at(&mut wire, path)
        .and_then(Value::as_array_mut)
        .context("serialized writer history omitted its messages array")?;
    ensure!(slot.is_empty(), "serialized writer history slot changed");
    *slot = history
        .iter()
        .map(serde_json::to_value)
        .collect::<serde_json::Result<Vec<_>>>()?;
    Ok(wire)
}

pub(super) fn into_value(mut response: SessionStorageResponse, route: Route) -> Result<Value> {
    let slot: MessageSlot = match &mut response {
        SessionStorageResponse::Sessions { sessions } => {
            let rows = mem::take(sessions);
            return rows_into_value(response, rows, &["sessions"], |row| {
                Ok(serde_json::to_value(row)?)
            });
        }
        SessionStorageResponse::Candidates { sessions } => {
            // Release spare key capacity before reserving the reply array.
            for row in sessions.iter_mut() {
                row.session.key.shrink_to_fit();
            }
            let rows = mem::take(sessions);
            return rows_into_value(response, rows, &["sessions"], |mut row| {
                let key = mem::take(&mut row.session.key);
                let mut value = serde_json::to_value(row)?;
                restore_string(
                    slot_at(&mut value, &["session", "key"]),
                    key,
                    "serialized candidate omitted its locator key",
                    "serialized candidate key changed",
                )?;
                Ok(value)
            });
        }
        SessionStorageResponse::BlobData { data_base64, .. } => {
            // The storage service owns this encoded payload. Move a tight
            // large buffer into the reply instead of copying it with Serde.
            let Some(payload) = take_compact_string(data_base64) else {
                return Ok(serde_json::to_value(response)?);
            };
            let mut wire = serde_json::to_value(response)?;
            restore_string(
                slot_at(&mut wire, &["data_base64"]),
                payload,
                "serialized attachment omitted its Base64 data",
                "serialized attachment Base64 slot changed",
            )?;
            return Ok(wire);
        }
        SessionStorageResponse::Metadata {
            document: Some(document),
        } if matches!(route, Route::Cancellable) || reusable_writer_value(&document.value) => {
            // The service has already hydrated and validated this Value.
            // Serialize the small envelope, not a second copy of the tree.
            let payload = mem::take(&mut document.value);
            let mut result = serde_json::to_value(response)?;
            let slot = slot_at(&mut result, &["document", "value"])
                .context("serialized cache document omitted its value slot")?;
            ensure!(slot.is_null(), "serialized cache value slot changed");
            *slot = payload;
            return Ok(result);
        }
        // Legacy owned-reply baseline for the wire parity tests. The live
        // writer routes these two replies through the pinned StorageService path.
        #[cfg(test)]
        SessionStorageResponse::Resumed { state } => (
            mem::take(&mut state.conversation.messages),
            &["state", "conversation", "messages"],
            "serialized storage resume state omitted its messages array",
        ),
        #[cfg(test)]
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
            let payload = RecordPayload::take(&mut ack.record.entry);
            return RecordPayload::encode(response, &["ack", "record"], payload);
        }
        SessionStorageResponse::Records { page } => {
            let records = mem::take(&mut page.records);
            return rows_into_value(response, records, &["page", "records"], record_into_value);
        }
        SessionStorageResponse::DisplayTail { records, .. } => {
            let records = mem::take(records);
            return rows_into_value(response, records, &["records"], record_into_value);
        }
        _ => return Ok(serde_json::to_value(response)?),
    };
    let mut value = serde_json::to_value(response)?;
    restore_messages(&mut value, slot)?;
    Ok(value)
}

// Keep the DTO envelope and row order. Drop paths and previews as each row
// reaches the wire instead of retaining the entire list and a second key array.
fn rows_into_value<T>(
    response: SessionStorageResponse,
    rows: Vec<T>,
    path: &[&str],
    encode: impl Fn(T) -> Result<Value>,
) -> Result<Value> {
    let mut result = serde_json::to_value(response)?;
    let field = path.last().context("missing storage array path")?;
    let output = slot_at(&mut result, path)
        .and_then(Value::as_array_mut)
        .with_context(|| format!("serialized storage reply omitted its {field} array"))?;
    ensure!(output.is_empty(), "serialized candidate count changed");
    output.reserve_exact(rows.len());
    for row in rows {
        output.push(encode(row)?);
    }
    Ok(result)
}

// A journal record has the same shape in a page, a tail and a commit ACK.
// Only the caller needs to know which envelope contains it.
enum RecordPayload {
    Messages(MessageSlot),
    ModelResponse(MessageSlot, ProviderText),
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
            JournalEntry::ModelResponseRecorded(recorded) => match &mut recorded.outcome {
                ModelResponseOutcome::Response { response } => {
                    let slot: MessageSlot = (
                        mem::take(&mut response.messages),
                        &["outcome", "response", "messages"],
                        "serialized recorded model response omitted its messages array",
                    );
                    match ProviderText::take(&mut response.provider_metadata) {
                        Some(text) => Self::ModelResponse(slot, text),
                        None => Self::Messages(slot),
                    }
                }
                ModelResponseOutcome::Error { failure } => {
                    if failure.completed_messages.is_empty() {
                        return None;
                    }
                    Self::Messages((
                        mem::take(&mut failure.completed_messages),
                        &["outcome", "failure", "completed_messages"],
                        "serialized model failure omitted its completed messages array",
                    ))
                }
            },
            JournalEntry::ModelMessageRecorded(recorded) => {
                Self::Parts(mem::take(&mut recorded.message.parts).into())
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

    fn encode(shell: impl serde::Serialize, path: &[&str], moved: Option<Self>) -> Result<Value> {
        let mut value = serde_json::to_value(shell)?;
        let Some(moved) = moved else { return Ok(value) };
        let record =
            slot_at(&mut value, path).context("serialized acknowledgement omitted its record")?;
        let payload = slot_at(record, &["entry", "payload"])
            .context("serialized journal record omitted its payload")?;
        match moved {
            Self::Messages(slot) => restore_messages(payload, slot),
            Self::ModelResponse(slot, text) => {
                text.restore(slot_at(
                    payload,
                    &["outcome", "response", "provider_metadata"],
                ))?;
                restore_messages(payload, slot)
            }
            Self::Parts(parts) => {
                let message = payload
                    .get_mut("message")
                    .context("serialized recorded model message is missing")?;
                restore_parts(message, parts)
            }
            Self::Call(call) => call.restore(payload.get_mut("call")),
            Self::Result(result) => result.restore(payload, &["result"]),
        }?;
        Ok(value)
    }
}

// The journal keeps the canonical message and the original provider metadata.
// Only borrow ownership of compact visible text from its common envelopes;
// Serde still rebuilds both, including every unrecognized or opaque field.
struct ProviderText(Vec<(ProviderTextSlot, String)>);

enum ProviderTextSlot {
    Anthropic(usize),
    Responses(usize, usize),
}

impl ProviderTextSlot {
    fn find(self, metadata: &mut Value) -> Option<&mut Value> {
        let part = match self {
            Self::Anthropic(part) => metadata.get_mut("content")?.get_mut(part)?,
            Self::Responses(row, part) => metadata
                .get_mut("output")?
                .get_mut(row)?
                .get_mut("content")?
                .get_mut(part)?,
        };
        part.get_mut("text")
    }
}

impl ProviderText {
    fn take(metadata: &mut Value) -> Option<Self> {
        let mut moved = Vec::new();
        // Bound extra work on very wide replies, including arrays without text.
        let mut left = 256;
        if let Some(items) = metadata.get_mut("output").and_then(Value::as_array_mut) {
            for (row, item) in items.iter_mut().enumerate() {
                if left == 0 {
                    break;
                }
                left -= 1;
                if item.get("type").and_then(Value::as_str) != Some("message")
                    || item.get("role").and_then(Value::as_str) != Some("assistant")
                {
                    continue;
                }
                if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
                    let n = left.min(parts.len());
                    left -= n;
                    for (part, value) in parts[..n].iter_mut().enumerate() {
                        if let Some(text) = Self::take_part(value, "output_text") {
                            moved.push((ProviderTextSlot::Responses(row, part), text));
                        }
                    }
                }
            }
        }
        if let Some(parts) = metadata.get_mut("content").and_then(Value::as_array_mut) {
            for (part, value) in parts.iter_mut().take(left).enumerate() {
                if let Some(text) = Self::take_part(value, "text") {
                    moved.push((ProviderTextSlot::Anthropic(part), text));
                }
            }
        }
        (!moved.is_empty()).then_some(Self(moved))
    }

    fn take_part(value: &mut Value, kind: &str) -> Option<String> {
        if value.get("type").and_then(Value::as_str) == Some(kind)
            && let Some(Value::String(text)) = value.get_mut("text")
        {
            take_compact_string(text)
        } else {
            None
        }
    }

    fn restore(self, value: Option<&mut Value>) -> Result<()> {
        let metadata = value.context("serialized model response omitted provider metadata")?;
        for (slot, text) in self.0 {
            restore_string(
                slot.find(metadata),
                text,
                "serialized provider metadata omitted its visible text",
                "serialized provider metadata visible text slot changed",
            )?;
        }
        Ok(())
    }
}

fn record_into_value(mut record: JournalRecord) -> Result<Value> {
    let payload = RecordPayload::take(&mut record.entry);
    RecordPayload::encode(record, &[], payload)
}
