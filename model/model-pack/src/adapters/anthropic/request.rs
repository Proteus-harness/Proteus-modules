use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::{AnthropicPromptCacheConfig, thinking::RedactedThinking};
use crate::{
    adapters::context_render::{
        context_text_block, into_file_reference_block, into_instruction_text, join_paragraphs,
        take_tool_result_text, text_block, tool_result_content,
    },
    domain::{ToolCallSurface, ToolChoice, ToolSurface},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, ContentPart, InstructionBlock, MessageRole,
        ModelOperation,
    },
};

#[cfg(test)]
pub(super) fn to_anthropic_request(request: &CanonicalModelRequest) -> Result<Value> {
    to_anthropic_request_with_cache(request.clone(), &AnthropicPromptCacheConfig::default())
}

pub(super) fn to_anthropic_request_with_cache(
    request: CanonicalModelRequest,
    prompt_cache: &AnthropicPromptCacheConfig,
) -> Result<Value> {
    if request.operation != ModelOperation::Complete {
        return Err(anyhow!(
            "anthropic.messages does not support native compaction"
        ));
    }
    let mut body = json!({
        "model": request.model.model,
        "max_tokens": request.limits.max_output_tokens.unwrap_or(2048),
        "messages": [],
    });
    // Replace the existing slot to preserve key order without reserializing
    // the already-built JSON array through json!.
    let (messages, system_parts) = to_anthropic_messages(request.messages)?;
    body["messages"] = Value::Array(messages);

    // One breakpoint, claimed in order: system prefix, last tool, then full context.
    let mut cache = prompt_cache.enabled.then_some(prompt_cache);
    let mut claim = |eligible| cache.take_if(|_| eligible).map(anthropic_cache_control);
    if let Some(system) = joined_instructions(request.instructions, system_parts) {
        body["system"] = if let Some(control) = claim(request.cache.cache_instructions) {
            let mut block = text_block("text", system);
            block["cache_control"] = control;
            Value::Array(vec![block])
        } else {
            Value::String(system)
        };
    }

    let mut unoffered = match &request.tool_choice {
        ToolChoice::Tool(name) => Some(name.as_str()),
        _ => None,
    };
    let mut tools = request
        .tools
        .into_iter()
        .map(|tool| {
            if unoffered == Some(tool.name.as_str()) {
                unoffered = None;
            }
            // Unknown declarations stay unsupported even if a later SDK maps them to Function.
            let surface = match tool.surface {
                ToolSurface::Function { .. }
                | ToolSurface::WorkflowFunction { .. }
                | ToolSurface::Freeform { .. } => tool.surface.call_surface(),
                _ => None,
            };
            validate_tool_surface("tool", &tool.name, surface)?;
            // Move only provider-facing fields. Scheduling and policy stay local.
            let mut value = serde_json::Map::with_capacity(3);
            value.insert("name".into(), Value::String(tool.name));
            value.insert("description".into(), Value::String(tool.description));
            value.insert("input_schema".into(), tool.input_schema);
            Ok(Value::Object(value))
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(name) = unoffered {
        return Err(anyhow!("tool_choice references unknown tool '{name}'"));
    }
    if let Some(last) = tools.last_mut() {
        if let Some(control) = claim(request.cache.cache_instructions) {
            last["cache_control"] = control;
        }
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = match &request.tool_choice {
            ToolChoice::None => json!({ "type": "none" }),
            ToolChoice::Required => json!({ "type": "any" }),
            ToolChoice::Tool(name) => json!({ "type": "tool", "name": name }),
            _ => json!({ "type": "auto" }),
        };
    }
    if let Some(control) = claim(request.cache.cache_context) {
        body["cache_control"] = control;
    }

    let reasoning = &request.reasoning;
    let thinking = match (reasoning.budget_tokens, reasoning.summary) {
        (Some(_), _) => Some("enabled"),
        (None, true) => Some("adaptive"),
        (None, false) => None,
    };
    if thinking.is_none() {
        if let Some(temperature) = request.sampling.temperature {
            body["temperature"] = json!(temperature);
        } else if let Some(top_p) = request.sampling.top_p {
            body["top_p"] = json!(top_p);
        }
    }

    // `none` omits the effort, not an explicit thinking budget or summary.
    if let Some(effort) = reasoning.effort.as_deref().filter(|value| *value != "none") {
        body["output_config"] = json!({ "effort": effort });
    }

    if let Some(mode) = thinking {
        let mut block = json!({ "type": mode });
        if let Some(budget) = reasoning.budget_tokens {
            block["budget_tokens"] = json!(budget);
        }
        if reasoning.summary {
            block["display"] = json!("summarized");
        }
        body["thinking"] = block;
    }

    Ok(body)
}

fn anthropic_cache_control(prompt_cache: &AnthropicPromptCacheConfig) -> Value {
    let mut cache = serde_json::Map::new();
    cache.insert("type".to_owned(), Value::String("ephemeral".to_owned()));
    if let Some(ttl) = prompt_cache.ttl.as_deref().filter(|ttl| *ttl != "5m") {
        cache.insert("ttl".to_owned(), Value::String(ttl.to_owned()));
    }
    Value::Object(cache)
}

fn joined_instructions(
    instructions: Vec<InstructionBlock>,
    mut systems: Vec<String>,
) -> Option<String> {
    let text = into_instruction_text(instructions);
    // A lone empty system message adds nothing. Multiple entries retain
    // their separators, including leading and trailing empty entries.
    let system = match systems.as_mut_slice() {
        [only] if text.is_empty() => std::mem::take(only),
        [only] if only.is_empty() => text,
        _ => join_paragraphs(text, systems.iter().map(String::as_str)),
    };
    (!system.is_empty()).then_some(system)
}

fn validate_tool_surface(kind: &str, name: &str, surface: Option<ToolCallSurface>) -> Result<()> {
    match surface {
        Some(ToolCallSurface::Function) => Ok(()),
        Some(ToolCallSurface::Freeform) => anyhow::bail!(
            "{kind} '{name}' uses freeform surface, which anthropic.messages does not support"
        ),
        _ => anyhow::bail!("{kind} '{name}' uses unsupported surface for anthropic.messages"),
    }
}

fn to_anthropic_messages(messages: Vec<CanonicalMessage>) -> Result<(Vec<Value>, Vec<String>)> {
    let mut out = Vec::new();
    let mut system_parts = Vec::new();
    let mut row = None;
    let mut finish = |row: Option<(&str, Vec<Value>)>| {
        if let Some((role, mut blocks)) = row {
            // Release spare capacity once per completed run, not on each append.
            blocks.shrink_to_fit();
            // Build the final row directly: assigning through Value indexing
            // creates another owned "content" key and looks it up again.
            let mut message = serde_json::Map::with_capacity(2);
            message.insert("role".into(), Value::String(role.into()));
            message.insert("content".into(), Value::Array(blocks));
            out.push(Value::Object(message));
        }
    };

    let mut messages = messages.into_iter();
    while let Some(message) = messages.next() {
        if message.role == MessageRole::System {
            system_parts.extend(
                message
                    .parts
                    .into_iter()
                    .filter_map(|part| match part.payload {
                        ContentPart::Text { text } => Some(text),
                        _ => None,
                    }),
            );
            continue;
        }

        // Tool results belong to the same user run, even across system messages.
        let role = anthropic_role(&message);
        let mut blocks = Vec::new();
        let target = match &mut row {
            Some((previous, content)) if *previous == role => content,
            _ => &mut blocks,
        };
        // A single text block between alternating turns cannot grow into a
        // same-role run. Leave merged, skipped and tool batches on their usual path.
        if target.is_empty()
            && message.role != MessageRole::Tool
            && single_text(&message)
            && messages.as_slice().first().is_none_or(|next| {
                matches!(next.role, MessageRole::User | MessageRole::Assistant)
                    && single_text(next)
                    && anthropic_role(next) != role
            })
        {
            target.reserve_exact(1);
        }
        append_content_blocks(message, target)?;
        // Empty or omitted parts must not break the preceding run.
        if !blocks.is_empty() {
            finish(row.replace((role, blocks)));
        }
    }

    finish(row);
    Ok((out, system_parts))
}

fn single_text(message: &CanonicalMessage) -> bool {
    matches!(message.parts.as_slice(), [part] if matches!(part.payload, ContentPart::Text { .. }))
}

fn anthropic_role(message: &CanonicalMessage) -> &'static str {
    // A tool result changes only an assistant message's wire role.
    if message.role == MessageRole::Assistant
        && !message
            .parts
            .iter()
            .any(|part| matches!(&part.payload, ContentPart::ToolResult { .. }))
    {
        "assistant"
    } else {
        "user"
    }
}

fn append_content_blocks(message: CanonicalMessage, blocks: &mut Vec<Value>) -> Result<()> {
    for part in message.parts {
        match part.payload {
            ContentPart::ToolResult { result } => blocks.push(tool_result_block(result)),
            // A tool envelope exposes only its results, not other attached parts.
            _ if message.role == MessageRole::Tool => continue,
            ContentPart::Text { text } => blocks.push(text_block("text", text)),
            ContentPart::Context { chunk } => {
                blocks.push(context_text_block("text", std::borrow::Cow::Owned(chunk)))
            }
            ContentPart::ToolCall { call } => {
                validate_tool_surface("tool call", &call.name, Some(call.surface))?;
                let mut block = serde_json::Map::with_capacity(4);
                block.insert("type".into(), Value::String("tool_use".into()));
                block.insert("id".into(), Value::String(call.id));
                block.insert("name".into(), Value::String(call.name));
                block.insert("input".into(), call.args);
                blocks.push(Value::Object(block));
            }
            ContentPart::ReasoningSummary { text } => {
                blocks.push(text_block("text", format!("Reasoning summary: {text}")));
            }
            ContentPart::Reasoning { text, signature } => {
                let mut block = serde_json::Map::with_capacity(3);
                block.insert("type".into(), "thinking".into());
                // Reuse owned replay fields without retaining spare streaming capacity.
                block.insert(
                    "thinking".into(),
                    Value::String(text.into_boxed_str().into_string()),
                );
                let signature = signature.unwrap_or_default().into_boxed_str().into_string();
                block.insert("signature".into(), Value::String(signature));
                blocks.push(Value::Object(block));
            }
            ContentPart::Opaque { format, data } => {
                if format != super::REDACTED_THINKING_FORMAT {
                    return Err(anyhow!(
                        "anthropic.messages does not support opaque format '{format}'"
                    ));
                }
                anyhow::ensure!(
                    data["type"] == "redacted_thinking"
                        && RedactedThinking::validate(&data).is_ok(),
                    "invalid opaque redacted_thinking block"
                );
                blocks.push(data);
            }
            ContentPart::Image { image } => {
                let data = super::super::images::encoded(&image)?;
                blocks.push(image_block(&image.mime_type, data));
            }
            ContentPart::FileRef { path, content } => {
                blocks.push(into_file_reference_block("text", &path, content));
            }
            ContentPart::Patch { patch } => blocks.push(text_block("text", patch.content)),
            _ => {}
        }
    }
    Ok(())
}

/// Provider wire shape shared by local attachments and inline tool images.
fn image_block(mime_type: &str, data: String) -> Value {
    let mut image = json!({
        "type": "image",
        "source": { "type": "base64", "media_type": mime_type, "data": null },
    });
    image["source"]["data"] = Value::String(data);
    image
}

#[cfg(test)]
#[test]
fn image_block_moves_the_encoded_payload_and_keeps_the_wire_layout() {
    let data = "ABCD".repeat(128 * 1024);
    let ptr = data.as_ptr();
    let expected = json!({
        "type": "image",
        "source": { "type": "base64", "media_type": "image/png", "data": data },
    });
    assert_ne!(expected["source"]["data"].as_str().unwrap().as_ptr(), ptr);
    let image = image_block("image/png", data);
    assert_eq!(image["source"]["data"].as_str().unwrap().as_ptr(), ptr);
    assert_eq!(
        serde_json::to_vec(&image).unwrap(),
        serde_json::to_vec(&expected).unwrap(),
    );
}

fn tool_result_block(mut result: crate::domain::ToolResult) -> Value {
    let text = take_tool_result_text(&mut result);
    // This encoder owns the history. Keep inline image bytes instead of cloning them.
    let images = result.content.into_iter().filter_map(|part| match part {
        crate::domain::ToolContent::Image { mime_type, data } => {
            Some(image_block(&mime_type, data.into_boxed_str().into_string()))
        }
        _ => None,
    });
    let mut block = serde_json::Map::with_capacity(4);
    block.insert("type".into(), "tool_result".into());
    let id = result.call_id.into_boxed_str().into_string();
    block.insert("tool_use_id".into(), Value::String(id));
    block.insert("content".into(), tool_result_content("text", text, images));
    block.insert("is_error".into(), Value::Bool(!result.ok));
    Value::Object(block)
}

#[test]
fn explicit_tool_choice_requires_a_matching_anthropic_tool() {
    use crate::domain::{ModelRef, ToolSafety, ToolSpec};

    let offered = ToolSpec::new("fixture", "Fixture", json!({}), ToolSafety::ReadOnly);
    let request = CanonicalModelRequest::new(ModelRef::new("anthropic", "fixture"), vec![])
        .with_tool_choice(ToolChoice::Tool("fixture".into()));
    for tools in [
        vec![],
        vec![ToolSpec::new("other", "", json!({}), ToolSafety::ReadOnly)],
    ] {
        assert_eq!(
            to_anthropic_request(&request.clone().with_tools(tools))
                .unwrap_err()
                .to_string(),
            "tool_choice references unknown tool 'fixture'"
        );
    }
    assert_eq!(
        to_anthropic_request(&request.with_tools(vec![offered])).unwrap()["tool_choice"],
        json!({"type": "tool", "name": "fixture"})
    );
}
