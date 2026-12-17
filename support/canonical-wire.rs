//! Owned canonical-message publication for native module replies.
//! The DTO's Serializer still owns shape and key order. Restore payloads
//! only into its existing slots, moving compact leaves that need no trim.
use anyhow::{Context, Result, ensure};
use proteus_contracts::{
    domain::{ToolCall, ToolContent, ToolResult},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart},
};
use serde_json::Value;
use std::mem;

pub(super) type MessageSlot = (Vec<CanonicalMessage>, &'static [&'static str], &'static str);

const MIN_COMPACT_LEAF_BYTES: usize = 4 * 1024;

pub(super) fn take_compact_string(text: &mut String) -> Option<String> {
    (text.len() >= MIN_COMPACT_LEAF_BYTES && text.capacity() == text.len()).then(|| mem::take(text))
}

// Follow only keys that the DTO emitted. No JSON pointer parsing, insertion or reordering.
pub(super) fn slot_at<'a>(value: &'a mut Value, path: &[&str]) -> Option<&'a mut Value> {
    path.iter().try_fold(value, |node, key| node.get_mut(*key))
}

// Fill only an existing empty slot emitted by the DTO serializer. Never
// insert a key (which could change wire order) or overwrite another value.
pub(super) fn restore_string(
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

pub(super) struct ToolCallPayload {
    raw: Option<String>,
    argument: Option<String>,
}

impl ToolCallPayload {
    pub(super) fn take(call: &mut ToolCall) -> Option<Self> {
        let raw = call.raw_arguments.as_mut().and_then(take_compact_string);
        let argument = match single_argument(&mut call.args) {
            Some(Value::String(text)) => take_compact_string(text),
            _ => None,
        };
        (raw.is_some() || argument.is_some()).then_some(Self { raw, argument })
    }

    pub(super) fn restore(self, call: Option<&mut Value>) -> Result<()> {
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

pub(super) struct ToolResultPayload([Option<String>; 2], Vec<ToolContent>);

impl ToolResultPayload {
    pub(super) fn take(result: &mut ToolResult) -> Self {
        Self(
            [
                take_compact_string(&mut result.output),
                result.error.as_mut().and_then(take_compact_string),
            ],
            mem::take(&mut result.content),
        )
    }

    pub(super) fn restore(self, envelope: &mut Value, path: &[&str]) -> Result<()> {
        if self.0.iter().all(Option::is_none) && self.1.is_empty() {
            return Ok(());
        }
        let result = slot_at(envelope, path)
            .context("serialized display tool result omitted its payload")?;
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
pub(super) fn restore_messages(
    envelope: &mut Value,
    (messages, path, missing): MessageSlot,
) -> Result<()> {
    let serialized_messages = slot_at(envelope, path)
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

// A part can have only one payload. Lift its compact leaves once, without
// carrying independent optional slots for every other kind through serialization.
enum PartPayload {
    Text(String, &'static [&'static str]),
    Opaque(&'static str, String),
    Reasoning(&'static str, [Option<String>; 2]),
    Call(ToolCallPayload),
    Result(ToolResultPayload),
}

impl PartPayload {
    fn take(payload: &mut ContentPart) -> Option<Self> {
        Some(match payload {
            ContentPart::ToolResult { result } => Self::Result(ToolResultPayload::take(result)),
            ContentPart::ToolCall { call } => Self::Call(ToolCallPayload::take(call)?),
            ContentPart::Text { text } if text.len() == text.capacity() => {
                Self::Text(mem::take(text), &["payload", "Text", "text"])
            }
            ContentPart::Context { chunk } => Self::Text(
                take_compact_string(&mut chunk.content)?,
                &["payload", "Context", "chunk", "content"],
            ),
            ContentPart::FileRef {
                content: Some(text),
                ..
            } => Self::Text(
                take_compact_string(text)?,
                &["payload", "FileRef", "content"],
            ),
            ContentPart::Opaque { format, data } => {
                // Rebuild the enclosing object; lift only a known compact leaf.
                let field = match (format.as_str(), data.get("type").and_then(Value::as_str)) {
                    ("openai.responses.compaction.v1", Some("compaction")) => "encrypted_content",
                    ("anthropic.messages.redacted_thinking", Some("redacted_thinking")) => "data",
                    _ => return None,
                };
                let Value::String(text) = data.get_mut(field)? else {
                    return None;
                };
                Self::Opaque(field, take_compact_string(text)?)
            }
            ContentPart::ReasoningSummary { text } => {
                Self::Reasoning("ReasoningSummary", [Some(take_compact_string(text)?), None])
            }
            ContentPart::Reasoning { text, signature } => {
                // Keep the Option discriminant, including Some(empty).
                let strings = [
                    take_compact_string(text),
                    signature.as_mut().and_then(take_compact_string),
                ];
                if strings.iter().all(Option::is_none) {
                    return None;
                }
                Self::Reasoning("Reasoning", strings)
            }
            _ => return None,
        })
    }
    fn restore(self, value: &mut Value) -> Result<()> {
        match self {
            Self::Text(text, path) => restore_string(
                slot_at(value, path),
                text,
                "serialized display text omitted its string slot",
                "serialized display text slot changed",
            ),
            Self::Opaque(field, text) => restore_string(
                slot_at(value, &["payload", "Opaque", "data", field]),
                text,
                "serialized opaque display part omitted its string slot",
                "serialized opaque display string slot changed",
            ),
            Self::Call(call) => call.restore(slot_at(value, &["payload", "ToolCall", "call"])),
            Self::Result(result) => result.restore(value, &["payload", "ToolResult", "result"]),
            Self::Reasoning(variant, strings) => {
                let payload = slot_at(value, &["payload", variant])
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
                Ok(())
            }
        }
    }
}

pub(super) fn restore_parts(value: &mut Value, parts: Vec<CanonicalPart>) -> Result<()> {
    let serialized_parts = value
        .get_mut("parts")
        .and_then(Value::as_array_mut)
        .context("serialized display message omitted its parts array")?;
    serialized_parts.reserve_exact(parts.len());
    for mut part in parts {
        let moved = PartPayload::take(&mut part.payload);
        let mut value = serde_json::to_value(part)?;
        if let Some(payload) = moved {
            payload.restore(&mut value)?;
        }
        serialized_parts.push(value);
    }
    Ok(())
}
