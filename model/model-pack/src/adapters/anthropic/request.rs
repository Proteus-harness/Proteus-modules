use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::AnthropicPromptCacheConfig;
use crate::{
    adapters::context_render::{
        context_text_block, file_reference_block, into_instruction_text, take_tool_result_text,
        text_block,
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

    // Exactly one breakpoint: system prefix, last tool, then request-level context.
    let mut cache = prompt_cache.enabled.then_some(prompt_cache);
    if let Some(system) = joined_instructions(request.instructions, system_parts) {
        body["system"] =
            anthropic_system_value(system, cache.take_if(|_| request.cache.cache_instructions));
    }

    let mut unoffered = match &request.tool_choice {
        ToolChoice::Tool(name) => Some(name.as_str()),
        _ => None,
    };
    if !request.tools.is_empty() {
        let last_tool = request.tools.len() - 1;
        body["tools"] = Value::Array(
            request
                .tools
                .into_iter()
                .enumerate()
                .map(|(index, tool)| {
                    if unoffered == Some(tool.name.as_str()) {
                        unoffered = None;
                    }
                    to_anthropic_tool(
                        tool.name,
                        tool.description,
                        tool.input_schema,
                        tool.surface,
                        cache.take_if(|_| request.cache.cache_instructions && index == last_tool),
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
    if let Some(name) = unoffered {
        return Err(anyhow!("tool_choice references unknown tool '{name}'"));
    }
    if request.cache.cache_context
        && let Some(cache) = cache
    {
        body["cache_control"] = anthropic_cache_control(cache);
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

fn anthropic_cache_control(prompt_cache: &AnthropicPromptCacheConfig) -> Value {
    let mut cache = serde_json::Map::new();
    cache.insert("type".to_owned(), Value::String("ephemeral".to_owned()));
    if let Some(ttl) = prompt_cache.ttl.as_deref().filter(|ttl| *ttl != "5m") {
        cache.insert("ttl".to_owned(), Value::String(ttl.to_owned()));
    }
    Value::Object(cache)
}

fn anthropic_system_value(system: String, cache: Option<&AnthropicPromptCacheConfig>) -> Value {
    if let Some(cache) = cache {
        let mut block = serde_json::Map::with_capacity(3);
        block.insert("type".to_owned(), Value::String("text".to_owned()));
        block.insert("text".to_owned(), Value::String(system));
        block.insert("cache_control".to_owned(), anthropic_cache_control(cache));
        Value::Array(vec![Value::Object(block)])
    } else {
        Value::String(system)
    }
}

fn joined_instructions(
    instructions: Vec<InstructionBlock>,
    mut systems: Vec<String>,
) -> Option<String> {
    let mut text = into_instruction_text(instructions);
    // A single group is already the final system prefix.
    if text.is_empty() {
        let systems = if systems.len() == 1 {
            systems.pop().expect("one system instruction")
        } else {
            systems.join("\n\n")
        };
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
            text.push_str(&system);
        }
    }
    Some(text)
}

fn to_anthropic_tool(
    name: String,
    description: String,
    input_schema: Value,
    surface: ToolSurface,
    cache: Option<&AnthropicPromptCacheConfig>,
) -> Result<Value> {
    match surface {
        ToolSurface::Function { .. } | ToolSurface::WorkflowFunction { .. } => {
            // These fields are already owned; move their strings and schema into the wire object.
            let mut value = serde_json::Map::with_capacity(3 + usize::from(cache.is_some()));
            value.insert("name".to_owned(), Value::String(name));
            value.insert("description".to_owned(), Value::String(description));
            value.insert("input_schema".to_owned(), input_schema);
            if let Some(cache) = cache {
                value.insert("cache_control".to_owned(), anthropic_cache_control(cache));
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

fn to_anthropic_messages(messages: Vec<CanonicalMessage>) -> Result<(Vec<Value>, Vec<String>)> {
    let mut out = Vec::new();
    let mut system_parts = Vec::new();
    let mut pending_tool_results = Vec::new();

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
        if message.role == MessageRole::Tool {
            // Reuse spare final slots; a pending batch must still flush in order.
            let target = if pending_tool_results.is_empty()
                && let Some(blocks) = last_role_content(&mut out, "user")
                && message.parts.len() <= blocks.capacity() - blocks.len()
            {
                blocks
            } else {
                &mut pending_tool_results
            };
            target.extend(tool_result_blocks(message));
            continue;
        }

        if !pending_tool_results.is_empty() {
            push_message(&mut out, "user", std::mem::take(&mut pending_tool_results));
        }

        let role = anthropic_role(&message);
        let mut blocks = Vec::new();
        let target = last_role_content(&mut out, role).unwrap_or(&mut blocks);
        // A single text block between alternating turns cannot grow into a
        // same-role run. Leave merged, skipped and tool batches on their usual path.
        if target.is_empty()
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
        if !blocks.is_empty() {
            push_new_message(&mut out, role, blocks);
        }
    }

    if !pending_tool_results.is_empty() {
        push_message(&mut out, "user", pending_tool_results);
    }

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
            ContentPart::Text { text } => blocks.push(text_block("text", text)),
            ContentPart::Context { chunk } => {
                blocks.push(context_text_block("text", std::borrow::Cow::Owned(chunk)))
            }
            ContentPart::ToolCall { call } => match call.surface {
                ToolCallSurface::Function => {
                    let mut block = serde_json::Map::with_capacity(4);
                    block.insert("type".into(), Value::String("tool_use".into()));
                    block.insert("id".into(), Value::String(call.id));
                    block.insert("name".into(), Value::String(call.name));
                    block.insert("input".into(), call.args);
                    blocks.push(Value::Object(block));
                }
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
                if data.get("type").and_then(Value::as_str) != Some("redacted_thinking")
                    || data.get("data").and_then(Value::as_str).is_none()
                {
                    return Err(anyhow!("invalid opaque redacted_thinking block"));
                }
                blocks.push(data);
            }
            ContentPart::Image { image } => {
                let data = super::super::images::encoded(&image)?;
                blocks.push(image_block(&image.mime_type, data));
            }
            ContentPart::FileRef { path, content } => {
                blocks.push(file_reference_block("text", &path, content.as_deref()));
            }
            ContentPart::Patch { patch } => blocks.push(text_block("text", patch.content)),
            _ => {}
        }
    }
    Ok(())
}

fn tool_result_blocks(message: CanonicalMessage) -> impl Iterator<Item = Value> {
    message
        .parts
        .into_iter()
        .filter_map(|part| match part.payload {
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

fn tool_result_block(mut result: crate::domain::ToolResult) -> Value {
    let text = take_tool_result_text(&mut result);
    // This encoder owns the history. Keep inline image bytes instead of cloning them.
    let mut images = result
        .content
        .into_iter()
        .filter_map(|part| match part {
            crate::domain::ToolContent::Image { mime_type, data } => Some((mime_type, data)),
            _ => None,
        })
        .peekable();
    let content = if images.peek().is_some() {
        // Retain the existing text/error projection, then preserve inline images.
        let mut blocks = vec![text_block("text", text)];
        for (mime_type, data) in images {
            blocks.push(image_block(&mime_type, data.into_boxed_str().into_string()));
        }
        Value::Array(blocks)
    } else {
        Value::String(text)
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
