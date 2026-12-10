use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::AnthropicPromptCacheConfig;
use crate::{
    adapters::context_render::{
        context_text_block, file_reference_block, instruction_text, text_block,
    },
    domain::{ToolCallSurface, ToolChoice, ToolContent, ToolSurface},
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
    let (messages, system_parts) = to_anthropic_messages(&request.messages)?;
    body["messages"] = Value::Array(messages);

    let cache_control = anthropic_cache_control(&request, prompt_cache);
    let system = joined_instructions(&request.instructions, &system_parts);
    let system_cache_control = cache_control
        .as_ref()
        .filter(|_| request.cache.cache_instructions && system.is_some());
    let mut has_stable_cache_breakpoint = system_cache_control.is_some();
    if let Some(system) = system {
        body["system"] = anthropic_system_value(system, system_cache_control);
    }

    if !request.tools.is_empty() {
        let tool_cache_index = if request.cache.cache_instructions && system_cache_control.is_none()
        {
            Some(request.tools.len().saturating_sub(1))
        } else {
            None
        };
        has_stable_cache_breakpoint |= tool_cache_index.is_some();
        body["tools"] = Value::Array(
            request
                .tools
                .into_iter()
                .enumerate()
                .map(|(index, tool)| {
                    let tool_cache_control = cache_control
                        .as_ref()
                        .filter(|_| tool_cache_index == Some(index));
                    to_anthropic_tool(
                        tool.name,
                        tool.description,
                        tool.input_schema,
                        tool.surface,
                        tool_cache_control,
                    )
                })
                .collect::<Result<Vec<_>>>()?,
        );
        body["tool_choice"] = match &request.tool_choice {
            ToolChoice::None => json!({ "type": "none" }),
            ToolChoice::Auto => json!({ "type": "auto" }),
            ToolChoice::Required => json!({ "type": "any" }),
            ToolChoice::Tool(name) => json!({ "type": "tool", "name": name }),
            _ => json!({ "type": "auto" }),
        };
    }
    if request.cache.cache_context
        && !has_stable_cache_breakpoint
        && let Some(cache_control) = cache_control.as_ref()
    {
        body["cache_control"] = cache_control.clone();
    }

    let thinking_requested = request.reasoning.budget_tokens.is_some() || request.reasoning.summary;
    if !thinking_requested {
        if let Some(temperature) = request.sampling.temperature {
            body["temperature"] = json!(temperature);
        } else if let Some(top_p) = request.sampling.top_p {
            body["top_p"] = json!(top_p);
        }
    }

    // Canonical `none` disables reasoning; it is not an Anthropic effort value.
    if let Some(effort) = request
        .reasoning
        .effort
        .as_deref()
        .filter(|value| *value != "none")
    {
        body["output_config"] = json!({ "effort": effort });
    }

    if thinking_requested {
        let mut thinking = serde_json::Map::new();
        if let Some(budget_tokens) = request.reasoning.budget_tokens {
            thinking.insert("type".to_owned(), Value::String("enabled".to_owned()));
            thinking.insert("budget_tokens".to_owned(), json!(budget_tokens));
        } else {
            thinking.insert("type".to_owned(), Value::String("adaptive".to_owned()));
        }
        if request.reasoning.summary {
            thinking.insert("display".to_owned(), Value::String("summarized".to_owned()));
        }
        body["thinking"] = Value::Object(thinking);
    }

    Ok(body)
}

fn anthropic_cache_control(
    request: &CanonicalModelRequest,
    prompt_cache: &AnthropicPromptCacheConfig,
) -> Option<Value> {
    if !prompt_cache.enabled || !(request.cache.cache_instructions || request.cache.cache_context) {
        return None;
    }
    let mut cache = serde_json::Map::new();
    cache.insert("type".to_owned(), Value::String("ephemeral".to_owned()));
    if let Some(ttl) = prompt_cache.ttl.as_deref().filter(|ttl| *ttl != "5m") {
        cache.insert("ttl".to_owned(), Value::String(ttl.to_owned()));
    }
    Some(Value::Object(cache))
}

fn anthropic_system_value(system: String, cache_control: Option<&Value>) -> Value {
    if let Some(cache_control) = cache_control {
        let mut blocks = json!([{
            "type": "text",
            "text": null,
            "cache_control": cache_control,
        }]);
        blocks[0]["text"] = Value::String(system);
        blocks
    } else {
        Value::String(system)
    }
}

fn joined_instructions(instructions: &[InstructionBlock], systems: &[&str]) -> Option<String> {
    let mut text = instruction_text(instructions);
    // A single group is already the final system prefix.
    if text.is_empty() {
        let systems = systems.join("\n\n");
        return (!systems.is_empty()).then_some(systems);
    }
    if systems.len() > 1 || systems.first().is_some_and(|text| !text.is_empty()) {
        let bytes = systems
            .iter()
            .try_fold(0usize, |len, part| {
                len.checked_add(2)?.checked_add(part.len())
            })
            .expect("system prefix capacity overflow");
        text.reserve_exact(bytes);
        for system in systems {
            text.push_str("\n\n");
            text.push_str(system);
        }
    }
    Some(text)
}

fn to_anthropic_tool(
    name: String,
    description: String,
    input_schema: Value,
    surface: ToolSurface,
    cache_control: Option<&Value>,
) -> Result<Value> {
    match surface {
        ToolSurface::Function { .. } | ToolSurface::WorkflowFunction { .. } => {
            // These fields are already owned; move their strings and schema into the wire object.
            let mut value =
                serde_json::Map::with_capacity(3 + usize::from(cache_control.is_some()));
            value.insert("name".to_owned(), Value::String(name));
            value.insert("description".to_owned(), Value::String(description));
            value.insert("input_schema".to_owned(), input_schema);
            if let Some(cache_control) = cache_control {
                value.insert("cache_control".to_owned(), cache_control.clone());
            }
            Ok(Value::Object(value))
        }
        ToolSurface::Freeform { .. } => Err(anyhow!(
            "tool '{}' uses freeform surface, which anthropic.messages does not support",
            name
        )),
        _ => Err(anyhow!(
            "tool '{}' uses unsupported surface for anthropic.messages",
            name
        )),
    }
}

fn to_anthropic_messages(messages: &[CanonicalMessage]) -> Result<(Vec<Value>, Vec<&str>)> {
    let mut out = Vec::new();
    let mut system_parts = Vec::new();
    let mut pending_tool_results = Vec::new();

    for message in messages {
        if message.role == MessageRole::System {
            system_parts.extend(message.parts.iter().filter_map(|part| match &part.payload {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            }));
            continue;
        }
        if message.role == MessageRole::Tool {
            pending_tool_results.extend(tool_result_blocks(message));
            continue;
        }

        if !pending_tool_results.is_empty() {
            push_message(&mut out, "user", std::mem::take(&mut pending_tool_results));
        }

        let role = anthropic_role(message);
        let mut blocks = Vec::new();
        append_content_blocks(
            message,
            last_role_content(&mut out, role).unwrap_or(&mut blocks),
        )?;
        if !blocks.is_empty() {
            push_new_message(&mut out, role, blocks);
        }
    }

    if !pending_tool_results.is_empty() {
        push_message(&mut out, "user", pending_tool_results);
    }

    Ok((out, system_parts))
}

fn anthropic_role(message: &CanonicalMessage) -> &'static str {
    if message
        .parts
        .iter()
        .any(|part| matches!(&part.payload, ContentPart::ToolResult { .. }))
    {
        return "user";
    }

    match message.role {
        MessageRole::Assistant => "assistant",
        _ => "user",
    }
}

fn append_content_blocks(message: &CanonicalMessage, blocks: &mut Vec<Value>) -> Result<()> {
    for part in &message.parts {
        match &part.payload {
            ContentPart::Text { text } => blocks.push(json!({ "type": "text", "text": text })),
            ContentPart::Context { chunk } => blocks.push(context_text_block("text", chunk)),
            ContentPart::ToolCall { call } => match call.surface {
                ToolCallSurface::Function => blocks.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": call.args,
                })),
                ToolCallSurface::Freeform => {
                    return Err(anyhow!(
                        "tool call '{}' uses freeform surface, which anthropic.messages does not support",
                        call.name
                    ));
                }
                _ => {
                    return Err(anyhow!(
                        "tool call '{}' uses unsupported surface for anthropic.messages",
                        call.name
                    ));
                }
            },
            ContentPart::ToolResult { result } => blocks.push(tool_result_block(result)),
            ContentPart::ReasoningSummary { text } => {
                blocks.push(text_block("text", format!("Reasoning summary: {text}")));
            }
            ContentPart::Reasoning { text, signature } => blocks.push(json!({
                "type": "thinking",
                "thinking": text,
                "signature": signature.as_deref().unwrap_or_default(),
            })),
            ContentPart::Opaque { format, data } => {
                if format != super::REDACTED_THINKING_FORMAT {
                    return Err(anyhow!(
                        "anthropic.messages does not support opaque format '{format}'"
                    ));
                }
                if data.get("type").and_then(Value::as_str) != Some("redacted_thinking")
                    || data.get("data").and_then(Value::as_str).is_none()
                {
                    return Err(anyhow!("invalid opaque redacted_thinking block"));
                }
                blocks.push(data.clone());
            }
            ContentPart::Image { image } => {
                let data = super::super::images::encoded(image)?;
                blocks.push(image_block(&image.mime_type, data));
            }
            ContentPart::FileRef { path, content } => {
                blocks.push(file_reference_block("text", path, content.as_deref()));
            }
            ContentPart::Patch { patch } => blocks.push(json!({
                "type": "text",
                "text": patch.content
            })),
            _ => {}
        }
    }
    Ok(())
}

fn tool_result_blocks(message: &CanonicalMessage) -> impl Iterator<Item = Value> + '_ {
    message.parts.iter().filter_map(|part| match &part.payload {
        ContentPart::ToolResult { result } => Some(tool_result_block(result)),
        _ => None,
    })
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

fn tool_result_block(result: &crate::domain::ToolResult) -> Value {
    let mut images = result
        .content
        .iter()
        .filter_map(|content| match content {
            ToolContent::Image { mime_type, data } => Some((mime_type, data)),
            _ => None,
        })
        .peekable();
    let content = if images.peek().is_some() {
        // Retain the existing text/error projection, then preserve inline images.
        let mut text = json!({ "type": "text", "text": null });
        text["text"] = Value::String(result.text_or_status());
        let mut blocks = vec![text];
        for (mime_type, data) in images {
            blocks.push(image_block(mime_type, data.clone()));
        }
        Value::Array(blocks)
    } else {
        Value::String(result.text_or_status())
    };
    let mut block = json!({
        "type": "tool_result",
        "tool_use_id": result.call_id,
        "content": null,
        "is_error": !result.ok,
    });
    block["content"] = content;
    block
}

fn last_role_content<'a>(out: &'a mut [Value], role: &str) -> Option<&'a mut Vec<Value>> {
    let last = out.last_mut()?;
    if last.get("role").and_then(Value::as_str) != Some(role) {
        return None;
    }
    last.get_mut("content").and_then(Value::as_array_mut)
}

fn push_message(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(content) = last_role_content(out, role) {
        content.extend(blocks);
    } else {
        push_new_message(out, role, blocks);
    }
}

fn push_new_message(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    let mut message = json!({ "role": role, "content": [] });
    message["content"] = Value::Array(blocks);
    out.push(message);
}
