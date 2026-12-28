//! Owned canonical-message publication for native module replies.
//! The DTO's Serializer still owns shape and key order. Restore payloads
//! only into its existing slots, moving compact leaves that need no trim.
use anyhow::{Context, Result, ensure};
use proteus_contracts::{
    domain::{ToolCall, ToolContent, ToolResult},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart, MessageParts},
};
use serde_json::Value;
use std::mem;

pub type MessageSlot = (Vec<CanonicalMessage>, &'static [&'static str], &'static str);

const MIN_COMPACT_LEAF_BYTES: usize = 4 * 1024;
const MAX_TOOL_JSON_NESTING: u8 = 4;
const MAX_TOOL_JSON_WALK: usize = 512;

pub fn take_compact_string(text: &mut String) -> Option<String> {
    (text.len() >= MIN_COMPACT_LEAF_BYTES && text.capacity() == text.len()).then(|| mem::take(text))
}

// Follow only keys that the DTO emitted. No JSON pointer parsing, insertion or reordering.
pub fn slot_at<'a>(value: &'a mut Value, path: &[&str]) -> Option<&'a mut Value> {
    path.iter().try_fold(value, |node, key| node.get_mut(*key))
}

// Fill only an existing empty slot emitted by the DTO serializer. Never
// insert a key (which could change wire order) or overwrite another value.
pub fn restore_string(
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

pub struct ToolCallPayload {
    raw: Option<String>,
    argument: Option<CompactJsonText>,
}

impl ToolCallPayload {
    pub fn take(call: &mut ToolCall) -> Option<Self> {
        let raw = call.raw_arguments.as_mut().and_then(take_compact_string);
        // Keep bare-string arguments and tight leaves from ordinary objects.
        let argument = CompactJsonText::take(&mut call.args);
        (raw.is_some() || argument.is_some()).then_some(Self { raw, argument })
    }

    pub fn restore(self, call: Option<&mut Value>) -> Result<()> {
        let call = call.context("serialized tool call is missing")?;
        if let Some(raw) = self.raw {
            restore_string(
                call.get_mut("raw_arguments"),
                raw,
                "serialized tool call omitted its original arguments",
                "serialized tool call original arguments changed",
            )?;
        }
        if let Some(argument) = self.argument {
            argument.restore(
                call.get_mut("args"),
                "serialized tool call omitted its argument",
                "serialized tool call argument changed",
            )?;
        }
        Ok(())
    }
}

enum CompactJsonText {
    String(String),
    Fields(CompactMetadataStrings),
    Object(Vec<(String, Self)>),
    Array(Vec<(usize, Self)>),
}

impl CompactJsonText {
    fn take(value: &mut Value) -> Option<Self> {
        if let Value::String(text) = value {
            return take_compact_string(text).map(Self::String);
        }
        let fields = CompactMetadataStrings::take(value);
        (!fields.0.is_empty()).then_some(Self::Fields(fields))
    }

    // Structured tool results can contain arrays of large text records.
    // Rebuild the container with Serde but lift compact leaves before it
    // can copy them. Bound the extra walk; direct root strings keep their
    // original eligibility even if a sibling tree uses the walk budget.
    fn take_tool_content(value: &mut Value) -> Option<Self> {
        let mut left = MAX_TOOL_JSON_WALK;
        Self::take_tool_tree(value, 0, &mut left)
    }

    fn take_tool_tree(value: &mut Value, depth: u8, left: &mut usize) -> Option<Self> {
        if depth != 0 {
            *left = left.checked_sub(1)?;
        }
        match value {
            Value::String(text) => take_compact_string(text).map(Self::String),
            Value::Object(fields) if depth < MAX_TOOL_JSON_NESTING => {
                let mut leaves = Vec::new();
                for (key, child) in fields {
                    if depth != 0 && *left == 0 {
                        break;
                    }
                    let moved = if depth == 0 && child.is_string() {
                        Self::take(child)
                    } else {
                        Self::take_tool_tree(child, depth + 1, left)
                    };
                    if let Some(moved) = moved {
                        leaves.push((key.clone(), moved));
                    }
                }
                (!leaves.is_empty()).then_some(Self::Object(leaves))
            }
            Value::Array(items) if depth < MAX_TOOL_JSON_NESTING => {
                let mut leaves = Vec::new();
                for (index, child) in items.iter_mut().enumerate() {
                    if *left == 0 {
                        break;
                    }
                    if let Some(moved) = Self::take_tool_tree(child, depth + 1, left) {
                        leaves.push((index, moved));
                    }
                }
                (!leaves.is_empty()).then_some(Self::Array(leaves))
            }
            _ => None,
        }
    }

    fn restore(
        self,
        value: Option<&mut Value>,
        missing: &'static str,
        changed: &'static str,
    ) -> Result<()> {
        match self {
            Self::String(text) => restore_string(value, text, missing, changed),
            Self::Fields(fields) => fields.restore_fields(value, missing, changed),
            Self::Object(fields) => {
                let object = value.and_then(Value::as_object_mut).context(missing)?;
                for (key, moved) in fields {
                    moved.restore(object.get_mut(&key), missing, changed)?;
                }
                Ok(())
            }
            Self::Array(items) => {
                let array = value.and_then(Value::as_array_mut).context(missing)?;
                for (index, moved) in items {
                    moved.restore(array.get_mut(index), missing, changed)?;
                }
                Ok(())
            }
        }
    }
}

/// Move only already compact, top-level JSON object text. Serde retains
/// authority over the enclosing field, metadata keys and their order.
pub struct CompactMetadataStrings(Vec<(String, String)>);

impl CompactMetadataStrings {
    pub fn take(value: &mut Value) -> Self {
        let mut strings = Vec::new();
        if let Some(metadata) = value.as_object_mut() {
            for (key, value) in metadata {
                if let Value::String(text) = value
                    && let Some(text) = take_compact_string(text)
                {
                    strings.push((key.clone(), text));
                }
            }
        }
        Self(strings)
    }

    pub fn restore(self, value: Option<&mut Value>) -> Result<()> {
        self.restore_fields(
            value,
            "serialized response omitted a metadata string",
            "serialized response metadata string slot changed",
        )
    }

    fn restore_fields(
        self,
        value: Option<&mut Value>,
        missing: &'static str,
        changed: &'static str,
    ) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let value = value.context(missing)?;
        for (key, text) in self.0 {
            restore_string(value.get_mut(&key), text, missing, changed)?;
        }
        Ok(())
    }
}

pub struct ToolResultPayload(
    [Option<String>; 2],
    Vec<ToolContent>,
    CompactMetadataStrings,
);

impl ToolResultPayload {
    pub fn take(result: &mut ToolResult) -> Self {
        Self(
            [
                take_compact_string(&mut result.output),
                result.error.as_mut().and_then(take_compact_string),
            ],
            mem::take(&mut result.content),
            CompactMetadataStrings::take(&mut result.metadata),
        )
    }

    pub fn restore(self, envelope: &mut Value, path: &[&str]) -> Result<()> {
        if self.0.iter().all(Option::is_none) && self.1.is_empty() && self.2.0.is_empty() {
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
        self.2.restore(result.get_mut("metadata"))?;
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
                    ToolContent::Text { text } => take_compact_string(text)
                        .map(|text| ("text", CompactJsonText::String(text))),
                    ToolContent::Image { data, .. } | ToolContent::Binary { data, .. } => {
                        take_compact_string(data)
                            .map(|data| ("data", CompactJsonText::String(data)))
                    }
                    ToolContent::Json { value } => {
                        CompactJsonText::take_tool_content(value).map(|text| ("value", text))
                    }
                    _ => None,
                };
                let mut value = serde_json::to_value(item)?;
                if let Some((field, text)) = moved {
                    text.restore(
                        value.get_mut(field),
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
pub fn restore_messages(
    envelope: &mut Value,
    (messages, path, missing): MessageSlot,
) -> Result<()> {
    let serialized_messages = slot_at(envelope, path)
        .and_then(Value::as_array_mut)
        .context(missing)?;
    if messages.is_empty() {
        *serialized_messages = Vec::new();
        return Ok(());
    }
    // Reuse one empty backing page for DTO serialization instead of
    // allocating an empty MessageParts for every row. The real parts still
    // move into the existing per-row wire projection after the shell.
    let mut empty = MessageParts::default();
    // Map directly from the owned vector so the collector can reuse its
    // allocation. Box the result to discard spare input capacity before enqueueing it.
    *serialized_messages = messages
        .into_iter()
        .map(|mut message| {
            mem::swap(&mut empty, &mut message.parts);
            let mut value = serde_json::to_value(&message)?;
            mem::swap(&mut empty, &mut message.parts);
            restore_parts(&mut value, message.parts.into())?;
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
            ContentPart::Patch { patch } => Self::Text(
                take_compact_string(&mut patch.content)?,
                &["payload", "Patch", "patch", "content"],
            ),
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

pub fn restore_parts(value: &mut Value, parts: Vec<CanonicalPart>) -> Result<()> {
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

#[test]
fn native_message_reply_keeps_large_patch_buffer() {
    use proteus_contracts::{domain::Patch, model_standard::MessageRole};

    let content = "+обычное изменение\n"
        .repeat(65_536)
        .into_boxed_str()
        .into_string();
    let pointer = content.as_ptr();
    let row = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::Patch {
            patch: Patch::new(content),
        }],
    );
    let expected = serde_json::to_value(&row).unwrap();
    let mut reply = serde_json::json!({"messages":[]});
    restore_messages(&mut reply, (vec![row], &["messages"], "missing")).unwrap();
    assert!(reply["messages"][0] == expected);
    assert_eq!(
        reply["messages"][0]["parts"][0]["payload"]["Patch"]["patch"]["content"]
            .as_str()
            .unwrap()
            .as_ptr(),
        pointer
    );
}

#[test]
fn display_tool_result_moves_its_compact_large_text_metadata() {
    use proteus_contracts::model_standard::MessageRole;
    let text = "plain tool detail 🧪\n"
        .repeat(65_536)
        .into_boxed_str()
        .into_string();
    let pointer = text.as_ptr();
    let mut metadata = serde_json::Map::new();
    metadata.insert("detail".into(), Value::String(text));
    metadata.insert(
        "source".into(),
        serde_json::json!({"kind":"local", "extra": false}),
    );
    let result = ToolResult::ok("fixture".into(), "done").with_metadata(Value::Object(metadata));
    let row = CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]);
    let expected = serde_json::to_value(&row).unwrap();
    let mut reply = serde_json::json!({"messages":[]});
    restore_messages(&mut reply, (vec![row], &["messages"], "missing")).unwrap();
    assert!(reply["messages"][0] == expected);
    assert_eq!(
        reply["messages"][0]["parts"][0]["payload"]["ToolResult"]["result"]["metadata"]["detail"]
            .as_str()
            .unwrap()
            .as_ptr(),
        pointer
    );
}

#[test]
fn native_message_reply_moves_large_text_from_a_multifield_tool_call() {
    use proteus_contracts::model_standard::MessageRole;

    let text = "notes with Unicode 🧭, escapes \" \n"
        .repeat(40_000)
        .into_boxed_str()
        .into_string();
    let mut args = serde_json::json!({
        "path": "draft.md",
        "options": {"encoding":"utf-8", "force":false},
    });
    let ptr = text.as_ptr();
    args["content"] = Value::String(text);
    let row = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ToolCall {
            call: ToolCall::new("call", "write_file", args),
        }],
    );
    let expected = serde_json::to_value(&row).unwrap();
    let mut reply = serde_json::json!({"messages":[]});
    restore_messages(&mut reply, (vec![row], &["messages"], "missing")).unwrap();
    assert!(reply["messages"][0] == expected);
    let content =
        reply["messages"][0]["parts"][0]["payload"]["ToolCall"]["call"]["args"]["content"]
            .as_str()
            .unwrap();
    eprintln!(
        "{} tool argument bytes moved: {}",
        content.len(),
        std::ptr::eq(content.as_ptr(), ptr)
    );
    assert!(std::ptr::eq(content.as_ptr(), ptr));
}

#[test]
fn native_tool_result_moves_compact_structured_text_without_changing_sibling_json() {
    use proteus_contracts::model_standard::MessageRole;

    let text = "structured output λ 🧭 \"\n"
        .repeat(50_000)
        .into_boxed_str()
        .into_string();
    let ptr = text.as_ptr();
    let mut structured =
        serde_json::json!({"source":"fixture", "nested":[{"state":"ready"},false]});
    structured["detail"] = Value::String(text);
    let result = ToolResult::new(
        "fixture".into(),
        true,
        "done".into(),
        vec![ToolContent::Json { value: structured }],
        None,
        Value::Null,
    );
    let message =
        CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]);
    let expected = serde_json::to_value(&message).unwrap();
    let mut reply = serde_json::json!({"messages":[]});
    restore_messages(&mut reply, (vec![message], &["messages"], "missing")).unwrap();
    assert!(reply["messages"][0] == expected);
    let text =
        reply["messages"][0]["parts"][0]["payload"]["ToolResult"]["result"]["content"][0]["value"]
            ["detail"]
            .as_str()
            .unwrap();
    eprintln!(
        "{} structured result bytes moved: {}",
        text.len(),
        std::ptr::eq(text.as_ptr(), ptr)
    );
    assert!(std::ptr::eq(text.as_ptr(), ptr));
}

#[test]
fn structured_tool_history_keeps_nested_compact_leaves_only() {
    use proteus_contracts::model_standard::MessageRole;

    let text = "extract 🧪\n".repeat(65_536).into_boxed_str().into_string();
    let ptr = text.as_ptr();
    let mut spare = "another page".repeat(10_000);
    spare.reserve_exact(90_000);
    let spare_ptr = spare.as_ptr();
    let mut value = serde_json::json!({"rows":[{"z":0,"a":""},{"page":""}],"extra":null});
    value["rows"][0]["a"] = Value::String(text);
    value["rows"][1]["page"] = Value::String(spare);
    let result =
        ToolResult::ok("fixture".into(), "ready").with_content(vec![ToolContent::Json { value }]);
    let row = CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]);
    let expected = serde_json::to_vec(&serde_json::to_value(&row).unwrap()).unwrap();
    let mut reply = serde_json::json!({"messages":[]});
    restore_messages(&mut reply, (vec![row], &["messages"], "missing")).unwrap();
    assert!(serde_json::to_vec(&reply["messages"][0]).unwrap() == expected);
    let value =
        &reply["messages"][0]["parts"][0]["payload"]["ToolResult"]["result"]["content"][0]["value"];
    assert_eq!(value["rows"][0]["a"].as_str().unwrap().as_ptr(), ptr);
    let Value::String(rebuilt) = &value["rows"][1]["page"] else {
        panic!("missing string")
    };
    assert_ne!(rebuilt.as_ptr(), spare_ptr);
    assert_eq!(rebuilt.len(), rebuilt.capacity());
}

#[test]
fn structured_tool_walk_does_not_scan_past_the_bound_or_skip_direct_leaves() {
    let mut value = serde_json::json!({"array": vec![0; 768], "direct":null});
    value["array"][767] = Value::String("later".repeat(2048));
    value["direct"] = Value::String("root".repeat(2048));
    // A separate nested array proves the limit stops the deep traversal.
    let mut array = serde_json::json!(vec![0; 768]);
    array[767] = Value::String("later".repeat(2048));
    assert!(CompactJsonText::take_tool_content(&mut array).is_none());
    let moved = CompactJsonText::take_tool_content(&mut value);
    assert!(moved.is_some());
    assert_eq!(value["direct"], "");
    assert_eq!(value["array"][767].as_str().unwrap().len(), 5 * 2048);

    let mut deep = Value::String("depth-limited".repeat(1024));
    for _ in 0..=MAX_TOOL_JSON_NESTING {
        deep = Value::Array(vec![deep]);
    }
    assert!(CompactJsonText::take_tool_content(&mut deep).is_none());
}

#[test]
fn message_shell_reuse_keeps_distinct_shared_and_empty_parts() {
    use proteus_contracts::model_standard::{HistoryPages, MessageRole};

    let mut rows = vec![
        CanonicalMessage::text(MessageRole::Assistant, "старое 🦀".repeat(210_000)),
        CanonicalMessage::text(MessageRole::User, "second row"),
        CanonicalMessage::new(MessageRole::Assistant, Vec::new()),
    ];
    assert!(HistoryPages::default().evict(&mut rows).unwrap() > 0);
    assert!(rows[0].parts.is_cold());
    let retained = rows[0].clone();
    let old_parts = retained.parts.with_parts(|parts| parts.to_vec());
    let expected = serde_json::to_value(&rows).unwrap();

    let mut envelope = serde_json::json!({"messages":["replace me"],"other":true});
    restore_messages(&mut envelope, (rows, &["messages"], "missing")).unwrap();
    assert_eq!(envelope["messages"], expected);
    assert_eq!(
        serde_json::to_vec(&envelope["messages"]).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
    assert_eq!(envelope["other"], true);
    assert_eq!(retained.parts.with_parts(|parts| parts.to_vec()), old_parts);
    assert!(retained.parts.is_cold());

    restore_messages(&mut envelope, (Vec::new(), &["messages"], "missing")).unwrap();
    assert_eq!(envelope["messages"], serde_json::json!([]));
}
