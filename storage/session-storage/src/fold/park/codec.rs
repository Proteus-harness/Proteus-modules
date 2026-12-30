//! In-process framing, not a new journal or IPC format. The outer frame
//! already supplies the end of the last field. Use raw UTF-8 for strings,
//! keep arbitrary JSON arguments as JSON and fall back for richer envelopes.
//! Capture checks both value equality and byte-for-byte re-encoding.
use super::BLOCK;
use anyhow::{Context, Result};
use proteus_contracts::{
    domain::{ToolCall, ToolCallSurface, ToolResult},
    model_standard::{
        CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
    },
};
use std::io::Write;
use uuid::Uuid;

const CANONICAL: u8 = 0;
const MODEL: u8 = 1;
const TOOL_SHELL: u8 = 2;
const TEXT: u8 = 3;
const REASONING: u8 = 4;
const CALL: u8 = 5;
const RESULT: u8 = 6;

fn put_string(out: &mut impl Write, s: &str) -> Result<()> {
    out.write_all(&u32::try_from(s.len())?.to_le_bytes())?;
    out.write_all(s.as_bytes())?;
    Ok(())
}

// Every fast path elides only known defaults. The field order is tag,
// message UUID, part UUID (except for a cold shell), then the payload.
fn header(out: &mut impl Write, tag: u8, message: Uuid, part: Uuid) -> Result<()> {
    out.write_all(&[tag])?;
    out.write_all(message.as_bytes())?;
    out.write_all(part.as_bytes())?;
    Ok(())
}

fn model_part(mut out: impl Write, message: Uuid, part: &CanonicalPart) -> Result<()> {
    match &part.payload {
        ContentPart::Text { text } => {
            header(&mut out, TEXT, message, part.part_id)?;
            out.write_all(text.as_bytes())?;
        }
        ContentPart::Reasoning {
            text,
            signature: None,
        } => {
            header(&mut out, REASONING, message, part.part_id)?;
            out.write_all(text.as_bytes())?;
        }
        ContentPart::ToolCall { call }
            if call.raw_arguments.is_none() && call.surface == ToolCallSurface::Function =>
        {
            header(&mut out, CALL, message, part.part_id)?;
            put_string(&mut out, &call.id)?;
            put_string(&mut out, &call.name)?;
            serde_json::to_writer(out, &call.args)?;
        }
        payload => {
            header(&mut out, MODEL, message, part.part_id)?;
            serde_json::to_writer(out, payload)?;
        }
    }
    Ok(())
}

pub(super) fn encode(row: &CanonicalMessage, bytes: &mut Vec<u8>) -> Result<()> {
    bytes.clear();
    let mut out = crate::io::limited_writer(bytes, BLOCK - 4, "standby row too large");
    if row.name.is_none() && row.phase.is_none() && row.metadata.is_null() {
        match (&row.role, &row.tool_call_id, row.parts.as_slice()) {
            (MessageRole::Assistant, None, [part])
                if part.scope == PartScope::Conversation
                    && part.provenance == PartProvenance::Model =>
            {
                return model_part(out, row.id, part);
            }
            (MessageRole::Tool, Some(id), []) => {
                out.write_all(&[TOOL_SHELL])?;
                out.write_all(row.id.as_bytes())?;
                out.write_all(id.as_bytes())?;
                return Ok(());
            }
            (MessageRole::Tool, Some(id), [part])
                if part.scope == PartScope::Conversation
                    && part.provenance == PartProvenance::Tool =>
            {
                if let ContentPart::ToolResult { result } = &part.payload
                    && result.call_id == *id
                    && result.ok
                    && result.error.is_none()
                    && result.content.is_empty()
                    && result.metadata.is_null()
                {
                    header(&mut out, RESULT, row.id, part.part_id)?;
                    put_string(&mut out, id)?;
                    out.write_all(result.output.as_bytes())?;
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    out.write_all(&[CANONICAL])?;
    serde_json::to_writer(out, row)?;
    Ok(())
}

fn text(bytes: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(bytes)?.to_owned())
}

fn take_string(input: &mut &[u8]) -> Result<String> {
    let (size, rest) = input.split_at_checked(4).context("missing field length")?;
    let len = u32::from_le_bytes(size.try_into()?) as usize;
    let (bytes, rest) = rest.split_at_checked(len).context("short field")?;
    *input = rest;
    text(bytes)
}

// Use empty SDK envelopes to avoid fresh random IDs and a copy-on-write
// detachment for every restored part. No live mutable row is shared.
pub(super) struct Decoder {
    model: CanonicalMessage,
    tool: CanonicalMessage,
    part: CanonicalPart,
}

impl Decoder {
    pub(super) fn new() -> Self {
        Self {
            model: CanonicalMessage::from_parts(MessageRole::Assistant, vec![]),
            tool: CanonicalMessage::from_parts(MessageRole::Tool, vec![]),
            part: CanonicalPart::new(
                PartProvenance::Model,
                PartScope::Conversation,
                ContentPart::Text {
                    text: String::new(),
                },
            ),
        }
    }

    pub(super) fn decode(&self, bytes: &[u8]) -> Result<CanonicalMessage> {
        let (&tag, data) = bytes.split_first().context("empty standby row")?;
        if tag == CANONICAL {
            return Ok(serde_json::from_slice(data)?);
        }
        let (id, rest) = data.split_at_checked(16).context("missing row id")?;
        let id = Uuid::from_slice(id)?;
        if tag == TOOL_SHELL {
            return Ok(self.tool.clone().with_id(id).with_tool_call_id(text(rest)?));
        }
        let (part_id, mut body) = rest.split_at_checked(16).context("missing part id")?;
        let mut part = self.part.clone().with_id(Uuid::from_slice(part_id)?);
        let mut row = if tag == RESULT {
            let call_id = take_string(&mut body)?;
            part.provenance = PartProvenance::Tool;
            part.payload = ContentPart::ToolResult {
                result: ToolResult::ok(call_id.clone(), text(body)?),
            };
            self.tool.clone().with_tool_call_id(call_id)
        } else {
            part.payload = match tag {
                TEXT => ContentPart::Text { text: text(body)? },
                REASONING => ContentPart::Reasoning {
                    text: text(body)?,
                    signature: None,
                },
                CALL => {
                    let id = take_string(&mut body)?;
                    let name = take_string(&mut body)?;
                    ContentPart::ToolCall {
                        call: ToolCall::new(id, name, serde_json::from_slice(body)?),
                    }
                }
                MODEL => serde_json::from_slice(body)?,
                _ => anyhow::bail!("unknown standby row"),
            };
            self.model.clone()
        };
        row.parts = vec![part].into();
        Ok(row.with_id(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(payload: ContentPart) -> CanonicalMessage {
        CanonicalMessage::new(MessageRole::Assistant, vec![payload])
    }

    fn tool(result: ToolResult) -> CanonicalMessage {
        let id = result.call_id.clone();
        CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }])
            .with_tool_call_id(id)
    }

    fn assert_frame(tag: u8, row: CanonicalMessage) {
        let mut frame = Vec::new();
        encode(&row, &mut frame).unwrap();
        assert_eq!(frame[0], tag);
        let restored = Decoder::new().decode(&frame).unwrap();
        assert_eq!(
            serde_json::to_vec(&restored).unwrap(),
            serde_json::to_vec(&row).unwrap()
        );
        let mut again = Vec::new();
        encode(&restored, &mut again).unwrap();
        assert_eq!(frame, again);
    }

    #[test]
    fn plain_frames_preserve_utf8_nul_empty_strings_and_json_values() {
        let id = "вызов\0🤖";
        let output = "\n\t\"текст\"\0\\\\";
        assert_frame(TEXT, CanonicalMessage::text(MessageRole::Assistant, output));
        assert_frame(
            REASONING,
            assistant(ContentPart::Reasoning {
                text: String::new(),
                signature: None,
            }),
        );
        assert_frame(
            CALL,
            assistant(ContentPart::ToolCall {
                call: ToolCall::new(
                    id,
                    "δοκιμή",
                    serde_json::json!({"例": [null,true,-2,3.5,output]}),
                ),
            }),
        );
        assert_frame(RESULT, tool(ToolResult::ok(id.into(), output)));
        assert_frame(
            TOOL_SHELL,
            CanonicalMessage::from_parts(MessageRole::Tool, vec![])
                .with_tool_call_id(String::new()),
        );
    }

    #[test]
    fn elided_fields_require_exact_defaults() {
        let call = ToolCall::new("a", "b", serde_json::Value::Null);
        assert_frame(
            MODEL,
            assistant(ContentPart::ToolCall {
                call: call.clone().with_raw_arguments("not-json"),
            }),
        );
        assert_frame(
            MODEL,
            assistant(ContentPart::ToolCall {
                call: call.with_surface(ToolCallSurface::Freeform),
            }),
        );
        assert_frame(
            MODEL,
            assistant(ContentPart::Reasoning {
                text: "x".into(),
                signature: Some(String::new()),
            }),
        );
        let mut row = CanonicalMessage::text(MessageRole::Assistant, "x");
        row.parts[0].scope = PartScope::Trace;
        assert_frame(CANONICAL, row);
        let mut result = ToolResult::ok("a".into(), "x");
        assert_frame(
            CANONICAL,
            tool(result.clone()).with_tool_call_id("b".into()),
        );
        result.metadata = serde_json::json!({"encoding":"text"});
        assert_frame(CANONICAL, tool(result));
        assert_frame(CANONICAL, tool(ToolResult::error("a".into(), "failed")));
        assert_frame(
            CANONICAL,
            CanonicalMessage::from_parts(MessageRole::Tool, vec![]),
        );
    }

    #[test]
    fn reject_bad_lengths_invalid_utf8_and_oversized_payloads() {
        let decoder = Decoder::new();
        let mut frame = vec![CALL];
        frame.resize(33, 0);
        frame.extend_from_slice(&u32::MAX.to_le_bytes());
        for i in 0..=frame.len() {
            assert!(decoder.decode(&frame[..i]).is_err());
        }
        frame[0] = TEXT;
        assert!(decoder.decode(&frame).is_err());
        frame[0] = 255;
        assert!(decoder.decode(&frame).is_err());
        let mut buffer = Vec::new();
        let mut row = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(BLOCK - 37));
        encode(&row, &mut buffer).unwrap();
        assert_eq!(buffer.len(), BLOCK - 4);
        let ContentPart::Text { text } = &mut row.parts[0].payload else {
            panic!()
        };
        text.push('a');
        assert!(encode(&row, &mut buffer).is_err());
    }
}
