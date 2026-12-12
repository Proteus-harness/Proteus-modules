use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::{OpenAiPromptCacheConfig, model_profile::OpenAiModelProfile};
use crate::{
    adapters::{
        context_render::{
            context_text_block, file_reference_block, instruction_text, into_instruction_text,
            take_tool_result_text, text_block,
        },
        tool_view::ModelTool,
    },
    domain::{
        CacheHints, ContextChunk, ContextRenderMode, FileSearchHostedToolConfig, HostedToolConfig,
        ResponseFormat, ToolCall, ToolCallSurface, ToolChoice, ToolSurface,
        WebSearchHostedToolConfig,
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

#[cfg(test)]
pub(super) fn to_openai_request_with_cache(
    request: &CanonicalModelRequest,
    prompt_cache: &OpenAiPromptCacheConfig,
    profile: &OpenAiModelProfile,
) -> Result<Value> {
    encode_request(&mut request.clone(), prompt_cache, profile, false)
}

pub(super) fn encode_request(
    request: &mut CanonicalModelRequest,
    prompt_cache: &OpenAiPromptCacheConfig,
    profile: &OpenAiModelProfile,
    keep_history: bool,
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
        // Provider response storage is off until canonical history carries provider item IDs.
        "store": false,
    });
    // Replace the existing slot to preserve key order without reserializing
    // the already-built JSON array through json!.
    body["input"] = Value::Array(to_openai_input(
        &mut request.messages,
        profile.supports_image_input,
        profile.supports_compaction,
        keep_history,
    )?);

    let instructions = if keep_history {
        instruction_text(&request.instructions)
    } else {
        request.messages = Vec::new();
        into_instruction_text(std::mem::take(&mut request.instructions))
    };
    if !instructions.is_empty() {
        body["instructions"] = Value::String(instructions);
    }

    let mut selected_tool = None;
    let mut include_file_results = false;
    let mut include_web_sources = false;
    if !request.tools.is_empty() {
        let mut has_hosted_tools = false;
        let mut tools = Vec::with_capacity(request.tools.len());
        for mut tool in request.tools.iter_mut().map(ModelTool::from) {
            let declaration = to_openai_tool(&mut tool, keep_history)?;
            if selected_tool.is_none()
                && matches!(&request.tool_choice, ToolChoice::Tool(name) if name == tool.name)
            {
                selected_tool = Some(openai_named_tool_choice(&declaration));
            }
            tools.push(declaration);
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
        if has_hosted_tools && let Some(max_tool_calls) = profile.hosted_tools.max_tool_calls() {
            body["max_tool_calls"] = json!(max_tool_calls);
        }
    }

    if let ToolChoice::Tool(name) = &request.tool_choice {
        body["tool_choice"] =
            selected_tool.ok_or_else(|| anyhow!("tool_choice references unknown tool '{name}'"))?;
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
        &mut request.response_format,
        keep_history,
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

    apply_openai_prompt_cache(&request.cache, prompt_cache, &mut body);
    if let Some(service_tier) = profile.service_tier.as_deref() {
        body["service_tier"] = Value::String(service_tier.to_owned());
    }
    if let Some(client_metadata) =
        openai_client_metadata(&profile.client_metadata, &request.client_metadata)
    {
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
    response_format: &mut ResponseFormat,
    keep_history: bool,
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
        } => {
            // Keep wire order while moving the tree directly into its slot.
            let mut format = json!({
                "type": "json_schema", "name": null, "schema": null, "strict": *strict,
            });
            format["name"] = Value::String(history_string(name, keep_history));
            format["schema"] = if keep_history {
                schema.clone()
            } else {
                schema.take()
            };
            Some(format)
        }
        _ => None,
    };
    if let Some(format) = format {
        controls.insert("format".to_owned(), format);
    }
    (!controls.is_empty()).then_some(Value::Object(controls))
}

fn openai_client_metadata(
    configured: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
) -> Option<Value> {
    if overrides.is_empty() {
        return (!configured.is_empty()).then(|| json!(configured));
    }
    let surviving_defaults = configured
        .iter()
        .filter(|(key, _)| !overrides.contains_key(*key));
    let default_count = surviving_defaults.clone().count();
    if default_count == 0 {
        return Some(json!(overrides));
    }
    let mut metadata = serde_json::Map::with_capacity(default_count + overrides.len());
    metadata.extend(
        surviving_defaults
            .take(default_count)
            .chain(overrides)
            .map(|(key, value)| (key.clone(), Value::String(value.clone()))),
    );
    // Restore BTreeMap order after combining keys from both sources.
    metadata.sort_keys();
    Some(Value::Object(metadata))
}

fn apply_openai_prompt_cache(
    hints: &CacheHints,
    prompt_cache: &OpenAiPromptCacheConfig,
    body: &mut Value,
) {
    if !prompt_cache.enabled || !(hints.cache_instructions || hints.cache_context) {
        return;
    }

    let key = prompt_cache.key.as_deref().or_else(|| {
        hints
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

fn to_openai_tool(tool: &mut ModelTool<'_>, keep_history: bool) -> Result<Value> {
    match tool.surface {
        ToolSurface::Function {
            strict,
            output_schema,
        }
        | ToolSurface::WorkflowFunction {
            strict,
            output_schema,
        } => {
            let parameters = if keep_history {
                tool.input_schema.clone()
            } else {
                tool.input_schema.take()
            };
            let mut value =
                serde_json::Map::with_capacity(5 + usize::from(output_schema.is_some()));
            value.insert("type".into(), Value::String("function".into()));
            value.insert("name".into(), Value::String(tool.name.into()));
            value.insert(
                "description".into(),
                Value::String(history_string(tool.description, keep_history)),
            );
            value.insert("parameters".into(), parameters);
            value.insert("strict".into(), Value::Bool(*strict));
            if let Some(output_schema) = output_schema {
                value.insert("output_schema".into(), output_schema.clone());
            }
            Ok(Value::Object(value))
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

// A hosted declaration carries only a wire type. Function and custom tools
// also expose the name as part of their selector.
fn openai_named_tool_choice(declaration: &Value) -> Value {
    let mut choice = json!({ "type": declaration["type"] });
    if let Some(name) = declaration.get("name") {
        choice["name"] = name.clone();
    }
    choice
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

// Only a diagnostic fallback re-encodes the same history. All other
// requests can hand the owned payload directly to the wire representation.
fn history_string(value: &mut String, keep_history: bool) -> String {
    if keep_history {
        value.clone()
    } else {
        std::mem::take(value).into_boxed_str().into_string()
    }
}

fn to_openai_input(
    messages: &mut [CanonicalMessage],
    supports_image_input: bool,
    supports_compaction: bool,
    keep_history: bool,
) -> Result<Vec<Value>> {
    let mut input: Vec<Value> = Vec::new();
    // Function results are the default, even when the call is absent from the
    // retained history. Only preceding freeform calls need an index entry.
    let mut freeform_call_ids = HashSet::new();
    for message in messages {
        let mut blocks: Option<Vec<Value>> = None;
        for part in &mut message.parts {
            // Citations have no model-facing item and do not split a content run.
            let block = match &mut part.payload {
                ContentPart::Text { text } => Some(text_block(
                    content_text_type(&message.role),
                    history_string(text, keep_history),
                )),
                ContentPart::Image { image } => {
                    Some(openai_image_block(super::super::images::data_url(image)?))
                }
                ContentPart::Citation { .. } => continue,
                _ => None,
            };
            if let Some(block) = block {
                blocks
                    .get_or_insert_with(|| Vec::with_capacity(1))
                    .push(block);
                continue;
            }
            flush_message_blocks(&mut input, &mut blocks, &message.role, message.phase);
            match &mut part.payload {
                ContentPart::Context { chunk } => {
                    let chunk = if keep_history {
                        Cow::Borrowed(&*chunk)
                    } else {
                        // The formatter moves verbatim text; avoid keeping its spare capacity.
                        let mut owned = std::mem::replace(chunk, ContextChunk::new("", ""));
                        if owned.render_mode == ContextRenderMode::Verbatim {
                            owned.content.shrink_to_fit();
                        }
                        Cow::Owned(owned)
                    };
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
                            let arguments = match &mut call.raw_arguments {
                                Some(raw) => history_string(raw, keep_history),
                                None => serde_json::to_string(&call.args)?,
                            };
                            if !keep_history {
                                // Only the wire string is needed while encoding later calls.
                                call.args = Value::Null;
                            }
                            item["arguments"] = Value::String(arguments);
                            input.push(item);
                        }
                        ToolCallSurface::Freeform => {
                            input.push(openai_freeform_call(call, keep_history)?);
                            // The index outlives the rendered message, but only needs its ID.
                            freeform_call_ids.insert(if keep_history {
                                Box::<str>::from(call.id.as_str())
                            } else {
                                std::mem::take(&mut call.id).into_boxed_str()
                            });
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
                    item["output"] =
                        openai_tool_output(result, supports_image_input, keep_history)?;
                    if !keep_history {
                        // Later outputs only need their own source. Retire rendered media,
                        // private metadata and any output shadowed by an error now.
                        result.content = Vec::new();
                        result.metadata = Value::Null;
                        result.output = String::new();
                    }
                    input.push(item);
                }
                ContentPart::ReasoningSummary { text } => {
                    input.push(openai_reasoning_item(text, None, keep_history))
                }
                ContentPart::Reasoning { text, signature } => input.push(openai_reasoning_item(
                    text,
                    signature.as_mut(),
                    keep_history,
                )),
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
                    // Move the validated ciphertext, not arbitrary spare
                    // capacity from opaque, provider-defined metadata.
                    if !keep_history
                        && let Some(Value::String(ciphertext)) = data.get_mut("encrypted_content")
                    {
                        let ciphertext = history_string(ciphertext, false);
                        let mut item = data.clone();
                        item["encrypted_content"] = Value::String(ciphertext);
                        input.push(item);
                    } else {
                        input.push(data.clone());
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
        flush_message_blocks(&mut input, &mut blocks, &message.role, message.phase);
        if !keep_history {
            // Retire each canonical part buffer as its wire items become authoritative.
            message.parts = Vec::new();
            message.metadata = Value::Null;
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
    result: &mut crate::domain::ToolResult,
    supports_image_input: bool,
    keep_history: bool,
) -> Result<Value> {
    use super::super::images::tool_images;

    if !supports_image_input && tool_images(&result.content).next().is_some() {
        return Err(anyhow!(
            "tool result '{}' contains images, but openai.responses image input is disabled",
            result.call_id
        ));
    }
    let text = if keep_history {
        result.text_or_status()
    } else {
        take_tool_result_text(result)
    };
    let mut images = tool_images(&result.content).peekable();
    if !supports_image_input || images.peek().is_none() {
        return Ok(Value::String(text));
    }
    let mut blocks = vec![text_block("input_text", text)];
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

/// The message role and phase belong to the whole run, not to its first block.
fn flush_message_blocks(
    input: &mut Vec<Value>,
    blocks: &mut Option<Vec<Value>>,
    role: &MessageRole,
    phase: Option<MessagePhase>,
) {
    let Some(blocks) = blocks.take() else { return };
    let mut value = json!({
        "type": "message",
        "role": role_to_openai(role),
        "content": null,
    });
    value["content"] = Value::Array(blocks);
    if *role == MessageRole::Assistant
        && let Some(phase) = phase
    {
        let phase = match phase {
            MessagePhase::Commentary => "commentary",
            MessagePhase::FinalAnswer => "final_answer",
        };
        value["phase"] = Value::String(phase.to_owned());
    }
    input.push(value);
}

fn openai_reasoning_item(
    summary: &mut String,
    encrypted_content: Option<&mut String>,
    keep_history: bool,
) -> Value {
    let mut item = json!({
        "type": "reasoning",
        "summary": [],
        "encrypted_content": null,
    });
    if !summary.trim().is_empty() {
        item["summary"] = Value::Array(vec![text_block(
            "summary_text",
            history_string(summary, keep_history),
        )]);
    }
    if let Some(content) = encrypted_content {
        item["encrypted_content"] = Value::String(history_string(content, keep_history));
    }
    item
}

fn openai_freeform_call(call: &mut ToolCall, keep_history: bool) -> Result<Value> {
    let Some(Value::String(input)) = call.args.get_mut("input") else {
        return Err(anyhow!(
            "freeform tool call '{}' requires string arg 'input'",
            call.name
        ));
    };
    let mut item = json!({
        "type": "custom_tool_call",
        "call_id": call.id,
        "name": call.name,
        "input": null,
    });
    *item.get_mut("input").expect("freeform input slot") =
        Value::String(history_string(input, keep_history));
    Ok(item)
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
