use std::collections::HashSet;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::{OpenAiPromptCacheConfig, model_profile::OpenAiModelProfile};
use crate::{
    adapters::{
        context_render::{context_text_block, file_reference_block, instruction_text, text_block},
        tool_view::ModelTool,
    },
    domain::{
        FileSearchHostedToolConfig, HostedToolConfig, ResponseFormat, ToolCall, ToolCallSurface,
        ToolChoice, ToolContent, ToolSurface, WebSearchHostedToolConfig,
    },
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, ContentPart, MessagePhase, MessageRole,
        ModelOperation,
    },
};

#[cfg(test)]
pub(super) fn to_openai_request(request: &CanonicalModelRequest) -> Result<Value> {
    let profile = OpenAiModelProfile::from_provider_config(&json!({
        "capabilities": {
            "supports_parallel_tool_calls": true,
            "supports_json_schema": true,
            "supports_reasoning_config": true
        }
    }))?;
    to_openai_request_with_cache(request, &OpenAiPromptCacheConfig::default(), &profile)
}

pub(super) fn to_openai_request_with_cache(
    request: &CanonicalModelRequest,
    prompt_cache: &OpenAiPromptCacheConfig,
    profile: &OpenAiModelProfile,
) -> Result<Value> {
    match request.operation {
        ModelOperation::Complete => {}
        ModelOperation::Compact if profile.supports_compaction => {}
        ModelOperation::Compact => {
            return Err(anyhow!(
                "openai.responses endpoint does not support native compaction"
            ));
        }
        _ => {
            return Err(anyhow!(
                "openai.responses does not support this model operation"
            ));
        }
    }
    let mut body = json!({
        "model": request.model.model,
        "input": [],
        "tool_choice": match &request.tool_choice {
            ToolChoice::None => "none",
            ToolChoice::Required => "required",
            _ => "auto",
        },
        "parallel_tool_calls": profile.supports_parallel_tool_calls,
        "store": profile.store,
    });
    // Replace the existing slot to preserve key order without reserializing
    // the already-built JSON array through json!.
    body["input"] = Value::Array(to_openai_input(
        &request.messages,
        profile.supports_image_input,
        profile.supports_compaction,
    )?);

    if let Some(instructions) = joined_instructions(request) {
        body["instructions"] = Value::String(instructions);
    }

    let mut include_file_results = false;
    let mut include_web_sources = false;
    if !request.tools.is_empty() {
        let mut has_hosted_tools = false;
        let mut tools = Vec::with_capacity(request.tools.len());
        for tool in request.tools.iter().map(ModelTool::from) {
            tools.push(to_openai_tool(tool)?);
            if let ToolSurface::ProviderHosted { config } = tool.surface {
                has_hosted_tools = true;
                match config {
                    HostedToolConfig::FileSearch { config } => {
                        include_file_results |= config.include_results;
                    }
                    HostedToolConfig::WebSearch { config } => {
                        include_web_sources |= config.include_sources;
                    }
                    _ => {}
                }
            }
        }
        body["tools"] = Value::Array(tools);
        if let ToolChoice::Tool(name) = &request.tool_choice {
            let tools = request.tools.iter().map(ModelTool::from);
            body["tool_choice"] = openai_named_tool_choice(tools, name)?;
        }
        if has_hosted_tools && let Some(max_tool_calls) = profile.hosted_tools.max_tool_calls() {
            body["max_tool_calls"] = json!(max_tool_calls);
        }
    }

    if let Some(temperature) = request.sampling.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(top_p) = request.sampling.top_p {
        body["top_p"] = json!(top_p);
    }
    if let Some(max_output_tokens) = request.limits.max_output_tokens {
        body["max_output_tokens"] = json!(max_output_tokens);
    }

    if let Some(text) = openai_text_controls(
        request.operation,
        &request.response_format,
        profile.effective_verbosity(),
    ) {
        body["text"] = text;
    }

    let include_reasoning = request.reasoning.effort.is_some() || request.reasoning.summary;
    if include_reasoning {
        let mut reasoning = serde_json::Map::new();
        if let Some(effort) = &request.reasoning.effort {
            reasoning.insert("effort".to_owned(), Value::String(effort.clone()));
        }
        if request.reasoning.summary {
            reasoning.insert("summary".to_owned(), Value::String("auto".to_owned()));
        }
        body["reasoning"] = Value::Object(reasoning);
    }
    // These are the only include fields; preserve their sorted wire order.
    let fields = [
        include_file_results.then_some("file_search_call.results"),
        include_reasoning.then_some("reasoning.encrypted_content"),
        include_web_sources.then_some("web_search_call.action.sources"),
    ];
    let mut include = Vec::with_capacity(fields.iter().flatten().count());
    include.extend(
        fields
            .into_iter()
            .flatten()
            .map(|field| Value::String(field.to_owned())),
    );
    body["include"] = Value::Array(include);

    apply_openai_prompt_cache(request, prompt_cache, &mut body);
    if let Some(service_tier) = profile.service_tier.as_deref() {
        body["service_tier"] = Value::String(service_tier.to_owned());
    }
    if let Some(client_metadata) = openai_client_metadata(request, profile) {
        body["client_metadata"] = client_metadata;
    }

    if request.operation == ModelOperation::Compact {
        if let Some(text) = body.get_mut("text").and_then(Value::as_object_mut) {
            text.remove("format");
            if text.is_empty() {
                body.as_object_mut().unwrap().remove("text");
            }
        }
        body["input"]
            .as_array_mut()
            .expect("Responses input array")
            .push(json!({"type": "compaction_trigger"}));
    }

    Ok(body)
}

fn openai_text_controls(
    operation: ModelOperation,
    response_format: &ResponseFormat,
    verbosity: Option<&str>,
) -> Option<Value> {
    let mut controls = serde_json::Map::new();
    if let Some(verbosity) = verbosity {
        controls.insert("verbosity".to_owned(), Value::String(verbosity.to_owned()));
    }
    let format = match response_format {
        // The compact encoder removes this slot after assembling the body. Keep
        // its position for preserve_order builds, without copying a discarded schema.
        ResponseFormat::Json | ResponseFormat::JsonSchema { .. }
            if operation == ModelOperation::Compact =>
        {
            Some(Value::Null)
        }
        ResponseFormat::Json => Some(json!({ "type": "json_object" })),
        ResponseFormat::JsonSchema {
            name,
            schema,
            strict,
        } => Some(json!({
            "type": "json_schema",
            "name": name,
            "schema": schema,
            "strict": strict,
        })),
        _ => None,
    };
    if let Some(format) = format {
        controls.insert("format".to_owned(), format);
    }
    (!controls.is_empty()).then_some(Value::Object(controls))
}

fn openai_client_metadata(
    request: &CanonicalModelRequest,
    profile: &OpenAiModelProfile,
) -> Option<Value> {
    let configured = &profile.client_metadata;
    let overrides = &request.client_metadata;
    if configured.is_empty() && overrides.is_empty() {
        return None;
    }
    let surviving_defaults = configured
        .iter()
        .filter(|(key, _)| !overrides.contains_key(*key));
    let default_count = if overrides.is_empty() {
        configured.len()
    } else {
        surviving_defaults.clone().count()
    };
    let mut metadata = serde_json::Map::with_capacity(default_count + overrides.len());
    metadata.extend(
        surviving_defaults
            .chain(overrides)
            .map(|(key, value)| (key.clone(), Value::String(value.clone()))),
    );
    // Preserve the BTreeMap key order even with serde_json/preserve_order.
    metadata.sort_keys();
    Some(Value::Object(metadata))
}

fn apply_openai_prompt_cache(
    request: &CanonicalModelRequest,
    prompt_cache: &OpenAiPromptCacheConfig,
    body: &mut Value,
) {
    if !prompt_cache.enabled || !(request.cache.cache_instructions || request.cache.cache_context) {
        return;
    }

    let key = prompt_cache.key.as_deref().or_else(|| {
        request
            .cache
            .routing_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    });
    if let Some(key) = key {
        body["prompt_cache_key"] = Value::String(key.to_owned());
    }
    if let Some(retention) = prompt_cache.retention.as_deref() {
        body["prompt_cache_retention"] = Value::String(retention.to_owned());
    }
}

fn joined_instructions(request: &CanonicalModelRequest) -> Option<String> {
    let text = instruction_text(&request.instructions);
    if text.is_empty() { None } else { Some(text) }
}

fn to_openai_tool(tool: ModelTool<'_>) -> Result<Value> {
    match tool.surface {
        ToolSurface::Function {
            strict,
            output_schema,
        }
        | ToolSurface::WorkflowFunction {
            strict,
            output_schema,
        } => {
            let mut value = json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
                "strict": strict,
            });
            if let Some(output_schema) = output_schema {
                value["output_schema"] = output_schema.clone();
            }
            Ok(value)
        }
        ToolSurface::Freeform { format } => Ok(json!({
            "type": "custom",
            "name": tool.name,
            "description": tool.description,
            "format": format,
        })),
        ToolSurface::ProviderHosted { config } => to_openai_hosted_tool(config),
        _ => Err(anyhow!(
            "tool '{}' uses unsupported surface for openai.responses",
            tool.name
        )),
    }
}

fn openai_named_tool_choice<'a>(
    mut tools: impl Iterator<Item = ModelTool<'a>>,
    name: &str,
) -> Result<Value> {
    let tool = tools
        .find(|tool| tool.name == name)
        .ok_or_else(|| anyhow!("tool_choice references unknown tool '{name}'"))?;
    match tool.surface {
        ToolSurface::Function { .. } | ToolSurface::WorkflowFunction { .. } => {
            Ok(json!({ "type": "function", "name": name }))
        }
        ToolSurface::Freeform { .. } => Ok(json!({ "type": "custom", "name": name })),
        ToolSurface::ProviderHosted { config } => Ok(json!({ "type": config.kind().as_str() })),
        _ => Err(anyhow!(
            "tool '{}' uses unsupported surface for openai.responses",
            tool.name
        )),
    }
}

fn to_openai_hosted_tool(config: &HostedToolConfig) -> Result<Value> {
    match config {
        HostedToolConfig::WebSearch { config } => Ok(to_openai_web_search_tool(config)),
        HostedToolConfig::FileSearch { config } => Ok(to_openai_file_search_tool(config)),
        _ => Err(anyhow!(
            "unsupported provider-hosted tool for openai.responses"
        )),
    }
}

fn to_openai_web_search_tool(config: &WebSearchHostedToolConfig) -> Value {
    let mut value = json!({ "type": "web_search" });
    if let Some(size) = config.search_context_size {
        value["search_context_size"] = Value::String(size.as_str().to_owned());
    }
    if !config.allowed_domains.is_empty() || !config.blocked_domains.is_empty() {
        let mut filters = serde_json::Map::new();
        if !config.allowed_domains.is_empty() {
            filters.insert("allowed_domains".to_owned(), json!(config.allowed_domains));
        }
        if !config.blocked_domains.is_empty() {
            filters.insert("blocked_domains".to_owned(), json!(config.blocked_domains));
        }
        value["filters"] = Value::Object(filters);
    }
    if let Some(external_web_access) = config.external_web_access {
        value["external_web_access"] = Value::Bool(external_web_access);
    }
    value
}

fn to_openai_file_search_tool(config: &FileSearchHostedToolConfig) -> Value {
    let mut value = json!({
        "type": "file_search",
        "vector_store_ids": config.vector_store_ids,
    });
    if let Some(max_num_results) = config.max_num_results {
        value["max_num_results"] = json!(max_num_results);
    }
    value
}

fn to_openai_input(
    messages: &[CanonicalMessage],
    supports_image_input: bool,
    supports_compaction: bool,
) -> Result<Vec<Value>> {
    let mut input: Vec<Value> = Vec::new();
    // Function results are the default, even when the call is absent from the
    // retained history. Only preceding freeform calls need an index entry.
    let mut freeform_call_ids = HashSet::new();
    for message in messages {
        let mut text_message_index: Option<usize> = None;
        for part in &message.parts {
            // Keep text parts of one message in one content array. Non-text
            // items split the run to preserve reasoning/tool ordering; citation
            // annotations do not introduce a separate model-facing item.
            if !matches!(
                part.payload,
                ContentPart::Text { .. } | ContentPart::Image { .. } | ContentPart::Citation { .. }
            ) {
                text_message_index = None;
            }
            match &part.payload {
                ContentPart::Text { text } => {
                    if let Some(index) = text_message_index {
                        let content = input[index]["content"]
                            .as_array_mut()
                            .expect("text content array");
                        content.push(json!({
                            "type": content_text_type(&message.role), "text": text,
                        }));
                    } else {
                        text_message_index = Some(input.len());
                        input.push(openai_text_message(message, text)?);
                    }
                }
                ContentPart::Context { chunk } => {
                    input.push(user_input_message(context_text_block("input_text", chunk)));
                }
                ContentPart::ToolCall { call } => {
                    match call.surface {
                        ToolCallSurface::Function => {
                            // If the ID was reused, the latest call sets the surface.
                            freeform_call_ids.remove(call.id.as_str());
                            let mut item = json!({
                                "type": "function_call",
                                "call_id": call.id,
                                "name": call.name,
                                "arguments": null,
                            });
                            let arguments = match &call.raw_arguments {
                                Some(raw) => raw.clone(),
                                None => serde_json::to_string(&call.args)?,
                            };
                            item["arguments"] = Value::String(arguments);
                            input.push(item);
                        }
                        ToolCallSurface::Freeform => {
                            freeform_call_ids.insert(call.id.as_str());
                            input.push(json!({
                                "type": "custom_tool_call",
                                "call_id": call.id,
                                "name": call.name,
                                "input": freeform_tool_input(call)?,
                            }));
                        }
                        _ => {
                            return Err(anyhow!(
                                "tool call '{}' uses unsupported surface for openai.responses",
                                call.name
                            ));
                        }
                    }
                }
                ContentPart::ToolResult { result } => {
                    let output_type = if freeform_call_ids.contains(result.call_id.as_str()) {
                        "custom_tool_call_output"
                    } else {
                        "function_call_output"
                    };
                    let mut item = json!({
                        "type": output_type,
                        "call_id": result.call_id,
                        "output": null,
                    });
                    item["output"] = openai_tool_output(result, supports_image_input)?;
                    input.push(item);
                }
                ContentPart::ReasoningSummary { text } => {
                    input.push(openai_reasoning_item(text, None))
                }
                ContentPart::Reasoning { text, signature } => {
                    input.push(openai_reasoning_item(text, signature.as_deref()))
                }
                ContentPart::Opaque { format, data } => {
                    if format != super::compaction::FORMAT {
                        return Err(anyhow!(
                            "openai.responses does not support opaque format '{format}'"
                        ));
                    }
                    if !supports_compaction {
                        return Err(anyhow!(
                            "openai.responses endpoint cannot replay compaction checkpoints"
                        ));
                    }
                    super::compaction::validate_item(data)?;
                    input.push(data.clone());
                }
                ContentPart::Image { image } => {
                    let block = openai_image_block(super::super::images::data_url(image)?);
                    if let Some(index) = text_message_index {
                        input[index]["content"]
                            .as_array_mut()
                            .expect("message content array")
                            .push(block);
                    } else {
                        text_message_index = Some(input.len());
                        let mut item = json!({ "type":"message", "role":role_to_openai(&message.role), "content":null });
                        *item.get_mut("content").expect("message content slot") =
                            Value::Array(vec![block]);
                        input.push(item);
                    }
                }
                ContentPart::FileRef { path, content } => {
                    input.push(user_input_message(file_reference_block(
                        "input_text",
                        path,
                        content.as_deref(),
                    )));
                }
                ContentPart::Patch { patch } => input.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": patch.content }]
                })),
                _ => {}
            }
        }
    }
    Ok(input)
}

fn user_input_message(block: Value) -> Value {
    let mut message = json!({ "type": "message", "role": "user", "content": [] });
    *message
        .get_mut("content")
        .expect("context message has a content slot") = Value::Array(vec![block]);
    message
}

fn openai_tool_output(
    result: &crate::domain::ToolResult,
    supports_image_input: bool,
) -> Result<Value> {
    let mut images = result
        .content
        .iter()
        .filter_map(|content| match content {
            ToolContent::Image { mime_type, data } => Some((mime_type, data)),
            _ => None,
        })
        .peekable();
    if images.peek().is_none() {
        return Ok(Value::String(result.text_or_status()));
    }
    if !supports_image_input {
        return Err(anyhow!(
            "tool result '{}' contains images, but openai.responses image input is disabled",
            result.call_id
        ));
    }
    // Retain the existing text/error projection, then preserve inline images.
    let mut blocks = vec![text_block("input_text", result.text_or_status())];
    for (mime_type, data) in images {
        // Joining borrowed pieces builds the complete URL in one buffer.
        let url = ["data:", mime_type, ";base64,", data].concat();
        blocks.push(openai_image_block(url));
    }
    Ok(Value::Array(blocks))
}

fn openai_image_block(url: String) -> Value {
    let mut block = serde_json::Map::with_capacity(3);
    block.insert("type".into(), Value::String("input_image".into()));
    block.insert("image_url".into(), Value::String(url));
    block.insert("detail".into(), Value::String("auto".into()));
    Value::Object(block)
}

fn openai_text_message(message: &CanonicalMessage, text: &str) -> Result<Value> {
    let mut value = json!({
        "type": "message",
        "role": role_to_openai(&message.role),
        "content": [{ "type": content_text_type(&message.role), "text": text }]
    });
    if message.role == MessageRole::Assistant
        && let Some(phase) = message.phase
    {
        let phase = match phase {
            MessagePhase::Commentary => "commentary",
            MessagePhase::FinalAnswer => "final_answer",
        };
        value["phase"] = Value::String(phase.to_owned());
    }
    Ok(value)
}

fn openai_reasoning_item(summary: &str, encrypted_content: Option<&str>) -> Value {
    let mut item = json!({
        "type": "reasoning",
        "summary": [],
        "encrypted_content": encrypted_content,
    });
    if !summary.trim().is_empty() {
        item["summary"] = Value::Array(vec![json!({ "type": "summary_text", "text": summary })]);
    }
    item
}

fn freeform_tool_input(call: &ToolCall) -> Result<&str> {
    call.args
        .get("input")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow!(
                "freeform tool call '{}' requires string arg 'input'",
                call.name
            )
        })
}

fn role_to_openai(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::System => "system",
        MessageRole::Developer => "developer",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
        _ => "user",
    }
}

fn content_text_type(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::Assistant => "output_text",
        _ => "input_text",
    }
}
