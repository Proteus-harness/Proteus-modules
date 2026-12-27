use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::{OpenAiPromptCacheConfig, message_item, model_profile::OpenAiModelProfile};
use crate::{
    adapters::context_render::{
        context_text_block, file_reference_block, instruction_text, into_instruction_text,
        take_tool_result_text, text_block, tool_result_content,
    },
    domain::{
        CacheHints, ContextChunk, ContextRenderMode, FileSearchHostedToolConfig, HostedToolConfig,
        ResponseFormat, ToolCall, ToolCallSurface, ToolChoice, ToolSpec, ToolSurface,
        WebSearchHostedToolConfig,
    },
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, ContentPart, MessageParts, MessageRole,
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
        ModelOperation::Compact if profile.capabilities.supports_compaction => {}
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
        "parallel_tool_calls": profile.capabilities.supports_parallel_tool_calls,
        // Provider response storage is off until canonical history carries provider item IDs.
        "store": false,
    });
    // Replace the existing slot to preserve key order without reserializing
    // the already-built JSON array through json!.
    body["input"] = Value::Array(to_openai_input(
        &mut request.messages,
        profile.capabilities.supports_image_input,
        profile.capabilities.supports_compaction,
        (profile.public_api || profile.codex_gateway)
            && super::reasoning::supports_persistent(&request.model.model),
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
        for tool in &mut request.tools {
            let declaration = if let ToolSurface::ProviderHosted { config } = &tool.surface {
                has_hosted_tools = true;
                match config {
                    HostedToolConfig::FileSearch { config } => {
                        include_file_results |= config.include_results;
                        to_openai_file_search_tool(config)
                    }
                    HostedToolConfig::WebSearch { config } => {
                        include_web_sources |= config.include_sources;
                        to_openai_web_search_tool(config)
                    }
                    _ => anyhow::bail!("unsupported provider-hosted tool for openai.responses"),
                }
            } else {
                to_openai_local_tool(tool, keep_history)?
            };
            let added = tools.push_mut(declaration);
            if selected_tool.is_none()
                && matches!(&request.tool_choice, ToolChoice::Tool(name) if name == &tool.name)
            {
                selected_tool = Some(openai_named_tool_choice(added));
            }
        }
        body["tools"] = Value::Array(tools);
        if has_hosted_tools && let Some(max_tool_calls) = profile.hosted_tools.max_tool_calls {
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
        profile.verbosity,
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
    if let Some(service_tier) = super::service_option::resolve(profile, request)? {
        body["service_tier"] = Value::String(service_tier.to_owned());
    }
    if let Some(client_metadata) =
        openai_client_metadata(&profile.client_metadata, &request.client_metadata)
    {
        body["client_metadata"] = client_metadata;
    }

    if request.operation == ModelOperation::Compact {
        if body["text"].as_object().is_some_and(|text| text.is_empty()) {
            body.as_object_mut().unwrap().remove("text");
        }
        body["input"]
            .as_array_mut()
            .expect("Responses input array")
            .push(json!({"type": "compaction_trigger"}));
    }

    if profile.capabilities.supports_image_input && request.operation == ModelOperation::Complete {
        super::video::attach(&mut body);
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
        // Compact keeps verbosity, never format. Retain even an empty text slot
        // until body assembly finishes: removing it earlier changes preserve_order.
        ResponseFormat::Json | ResponseFormat::JsonSchema { .. }
            if operation == ModelOperation::Compact =>
        {
            return Some(Value::Object(controls));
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
            format["schema"] = history_field(schema, keep_history);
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
    let defaults = configured
        .iter()
        .filter(|(key, _)| !overrides.contains_key(*key));
    let kept = match (configured.len(), overrides.len()) {
        (0, 0) => return None,
        (n, 0) => n,
        _ => defaults.clone().count(),
    };
    let mut metadata = serde_json::Map::with_capacity(kept + overrides.len());
    for (key, value) in defaults.take(kept).chain(overrides) {
        metadata.insert(key.clone(), Value::String(value.clone()));
    }
    // Either input is already sorted. Only mixed sources can be out of order.
    if kept != 0 && !overrides.is_empty() {
        metadata.sort_keys();
    }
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

// Only the model-facing fields belong on the wire, never policy or scheduling metadata.
fn to_openai_local_tool(tool: &mut ToolSpec, keep_history: bool) -> Result<Value> {
    let mut declaration = |kind: &str, capacity| {
        let mut value = serde_json::Map::with_capacity(capacity);
        let text = history_string(&mut tool.description, keep_history);
        value.insert("type".into(), kind.into());
        value.insert("name".into(), tool.name.clone().into());
        value.insert("description".into(), text.into());
        value
    };
    match &mut tool.surface {
        ToolSurface::Function {
            strict,
            output_schema,
        }
        | ToolSurface::WorkflowFunction {
            strict,
            output_schema,
        } => {
            let parameters = history_field(&mut tool.input_schema, keep_history);
            let mut value = declaration("function", 5 + usize::from(output_schema.is_some()));
            value.insert("parameters".into(), parameters);
            value.insert("strict".into(), Value::Bool(*strict));
            if let Some(schema) = output_schema {
                value.insert("output_schema".into(), history_field(schema, keep_history));
            }
            Ok(Value::Object(value))
        }
        ToolSurface::Freeform { format } => {
            let mut value = declaration("custom", 4);
            value.insert("format".into(), json!(format));
            Ok(Value::Object(value))
        }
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
fn history_field<T: Clone + Default>(value: &mut T, keep_history: bool) -> T {
    if keep_history {
        value.clone()
    } else {
        std::mem::take(value)
    }
}

fn history_string(value: &mut String, keep_history: bool) -> String {
    String::from(history_field(value, keep_history).into_boxed_str())
}

pub(super) fn to_openai_input(
    messages: &mut [CanonicalMessage],
    supports_image_input: bool,
    supports_compaction: bool,
    replay_timing: bool,
    keep_history: bool,
) -> Result<Vec<Value>> {
    let mut input: Vec<Value> = Vec::new();
    // Function results are the default, even when the call is absent from the
    // retained history. Only preceding freeform calls need an index entry.
    let mut freeform_call_ids = HashSet::new();
    let user_item = |block| message_item("user", vec![block], None, None);
    let mut retired_parts = None;
    let mut messages = messages.iter_mut();
    while let Some(message) = messages.next() {
        if message.parts.is_empty() {
            if !keep_history {
                message.metadata = Default::default();
            }
            continue;
        }
        // By the time this wide item vector is full, a short tail of
        // singleton rows can be sized without preallocating against the
        // canonical history or approaching double the final wire capacity.
        if input.len() >= 1024
            && input.len() == input.capacity()
            && messages.len() < input.len() - input.len() / 4
            && one_wire_item(message)
            // A part emits at most one wire item. len() does not load a
            // paged body, and omissions can only lower the eventual length.
            && messages.as_slice().iter().all(|row| row.parts.len() <= 1)
        {
            input.reserve_exact(messages.len() + 1);
        }
        let (role, text_type, phase) = match &message.role {
            MessageRole::System => ("system", "input_text", None),
            MessageRole::Developer => ("developer", "input_text", None),
            MessageRole::Assistant => ("assistant", "output_text", message.phase),
            MessageRole::Tool => ("tool", "input_text", None),
            _ => ("user", "input_text", None),
        };
        // Even runs after a tool call retain the message's role and phase.
        let run_item = |blocks| message_item(role, blocks, phase, None);

        let mut blocks: Option<Vec<Value>> = None;
        for part in &mut message.parts {
            // Citations have no model-facing item and do not split a content run.
            let block = match &mut part.payload {
                ContentPart::Text { text } => {
                    Some(text_block(text_type, history_string(text, keep_history)))
                }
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
            input.extend(blocks.take().map(run_item));
            let item = match &mut part.payload {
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
                    user_item(context_text_block("input_text", chunk))
                }
                ContentPart::ToolCall { call } => {
                    openai_tool_call(call, &mut freeform_call_ids, keep_history)?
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
                    item
                }
                ContentPart::ReasoningSummary { text } => {
                    openai_reasoning_item(text, None, keep_history)
                }
                ContentPart::Reasoning { text, signature } => {
                    openai_reasoning_item(text, signature.as_mut(), keep_history)
                }
                ContentPart::Opaque { format, data }
                    if format == super::reasoning::TIMING_FORMAT =>
                {
                    // A model switch can retain API timing history in the journal.
                    if !replay_timing {
                        continue;
                    }
                    if !super::reasoning::is_timing_item(data) {
                        return Err(anyhow!("invalid OpenAI persistent timing item"));
                    }
                    history_field(data, keep_history)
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
                    // Move the validated ciphertext, not arbitrary spare
                    // capacity from opaque, provider-defined metadata.
                    if !keep_history
                        && let Some(Value::String(ciphertext)) = data.get_mut("encrypted_content")
                    {
                        let ciphertext = history_string(ciphertext, false);
                        let mut item = data.clone();
                        item["encrypted_content"] = Value::String(ciphertext);
                        item
                    } else {
                        data.clone()
                    }
                }
                ContentPart::FileRef { path, content } => {
                    // Release each consumed source immediately after adding
                    // its header; do not pin a second copy for the whole row.
                    let owned;
                    let text = if keep_history {
                        content.as_deref()
                    } else {
                        owned = content.take();
                        owned.as_deref()
                    };
                    user_item(file_reference_block("input_text", path, text))
                }
                ContentPart::Patch { patch } => {
                    let block = text_block(
                        "output_text",
                        history_string(&mut patch.content, keep_history),
                    );
                    message_item("assistant", vec![block], None, None)
                }
                _ => continue,
            };
            input.push(item);
        }
        input.extend(blocks.map(run_item));
        if !keep_history {
            // Retire the old body as each row is written. All cleared rows
            // can share the same immutable empty page until the request is
            // dropped, instead of allocating and freeing one Arc per row.
            message.parts = retired_parts
                .get_or_insert_with(MessageParts::default)
                .clone();
            message.metadata = Default::default();
        }
    }
    Ok(input)
}

// A deliberately narrow capacity hint, not another validator or projection.
// Unfamiliar, omitted or multi-part shapes retain the normal growth path.
fn one_wire_item(message: &CanonicalMessage) -> bool {
    !message.parts.is_cold()
        && matches!(
            message.parts.as_slice(),
            [part] if matches!(
                part.payload,
                ContentPart::Text { .. }
                    | ContentPart::Context { .. }
                    | ContentPart::ToolCall { .. }
                    | ContentPart::ToolResult { .. }
                    | ContentPart::FileRef { .. }
                    | ContentPart::Patch { .. }
            )
        )
}

#[test]
fn wide_responses_input_sizes_a_short_singleton_tail_without_touching_history() {
    use crate::model_standard::{CanonicalPart, PartProvenance, PartScope};
    const COUNT: usize = 1_601;
    let fixture = |index| {
        let role = if index % 2 == 0 {
            MessageRole::User
        } else {
            MessageRole::Assistant
        };
        CanonicalMessage::text(
            role,
            format!(
                "строка {index} 🦀
"
            ),
        )
    };
    let mut history: Vec<_> = (0..COUNT).map(fixture).collect();
    let expected: Vec<_> = history
        .chunks_mut(101)
        .flat_map(|rows| to_openai_input(rows, true, false, false, true).unwrap())
        .collect();
    let actual = to_openai_input(&mut history, true, false, false, true).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.capacity(), COUNT);
    assert!(history.iter().all(|row| row.parts.len() == 1));

    // A later multi-part row may split into several wire items. Do not
    // assume it is covered by the singleton tail reservation.
    history.last_mut().unwrap().parts.push(CanonicalPart::new(
        PartProvenance::Model,
        PartScope::Conversation,
        ContentPart::Text {
            text: "extra".into(),
        },
    ));
    let expected: Vec<_> = history
        .chunks_mut(101)
        .flat_map(|rows| to_openai_input(rows, true, false, false, true).unwrap())
        .collect();
    let actual = to_openai_input(&mut history, true, false, false, false).unwrap();
    assert_eq!(actual, expected);
    assert!(history.iter().all(|row| row.parts.is_empty()));
}

#[cfg(unix)]
#[test]
fn a_cold_singleton_is_never_loaded_by_the_tail_capacity_hint() {
    use crate::model_standard::HistoryPages;

    let mut rows = [CanonicalMessage::text(
        MessageRole::User,
        "x".repeat(2 * 1024 * 1024 + 1),
    )];
    let pages = HistoryPages::default();
    pages.evict(&mut rows).unwrap();
    assert!(rows[0].parts.is_cold());
    assert_eq!(rows[0].parts.len(), 1);
    assert!(!one_wire_item(&rows[0]));
    assert!(rows[0].parts.is_cold());
}

#[test]
fn retired_request_rows_stay_empty_and_detach_if_reused() {
    use crate::model_standard::{CanonicalPart, PartProvenance, PartScope};

    let text = || CanonicalMessage::text(MessageRole::User, "текст 🦀");
    let empty = CanonicalMessage::new(MessageRole::Assistant, Vec::new())
        .with_metadata(json!({"source":"empty row"}));
    let mut rows = [text(), empty, text()];
    let prior = rows.clone();
    let expected = to_openai_input(&mut rows.clone(), true, false, false, true).unwrap();
    assert_eq!(
        to_openai_input(&mut rows, true, false, false, false).unwrap(),
        expected
    );
    assert!(
        rows.iter()
            .all(|row| row.parts.is_empty() && row.metadata.is_null())
    );
    assert_eq!(prior[0].parts.len(), 1);
    assert_eq!(prior[1].metadata["source"], "empty row");
    rows[0].parts.push(CanonicalPart::new(
        PartProvenance::User,
        PartScope::Conversation,
        ContentPart::Text {
            text: "later edit".into(),
        },
    ));
    assert!(rows[1..].iter().all(|row| row.parts.is_empty()));
}

// The latest preceding call with this ID sets the result type. Both surfaces
// share the same envelope but keep their own wire key and argument rules.
fn openai_tool_call(
    call: &mut ToolCall,
    freeform_ids: &mut HashSet<Box<str>>,
    keep_history: bool,
) -> Result<Value> {
    let item = |kind: &str, field: &str, text: String| {
        let mut value = json!({ "type": kind, "call_id": call.id, "name": call.name });
        value[field] = Value::String(text);
        value
    };
    match call.surface {
        ToolCallSurface::Function => {
            freeform_ids.remove(call.id.as_str());
            // Raw arguments are authoritative even if the JSON is malformed.
            let arguments = match &mut call.raw_arguments {
                Some(raw) => history_string(raw, keep_history),
                None => serde_json::to_string(&call.args)?,
            };
            if !keep_history {
                call.args = Value::Null;
            }
            Ok(item("function_call", "arguments", arguments))
        }
        ToolCallSurface::Freeform => {
            let Some(Value::String(input)) = call.args.get_mut("input") else {
                anyhow::bail!(
                    "freeform tool call '{}' requires string arg 'input'",
                    call.name
                );
            };
            let text = history_string(input, keep_history);
            let value = item("custom_tool_call", "input", text);
            freeform_ids.insert(history_string(&mut call.id, keep_history).into_boxed_str());
            Ok(value)
        }
        _ => anyhow::bail!(
            "tool call '{}' uses unsupported surface for openai.responses",
            call.name
        ),
    }
}

fn openai_tool_output(
    result: &mut crate::domain::ToolResult,
    supports_image_input: bool,
    keep_history: bool,
) -> Result<Value> {
    use super::super::images::{data_url_parts, tool_images};

    if !supports_image_input && tool_images(&result.content).next().is_some() {
        return Err(anyhow!(
            "tool result '{}' contains images, but openai.responses image input is disabled",
            result.call_id
        ));
    }
    if keep_history {
        let text = result.text_or_status();
        if !supports_image_input {
            return Ok(Value::String(text));
        }
        let images = tool_images(&result.content)
            .map(|(mime_type, data)| openai_image_block(data_url_parts(mime_type, data).concat()));
        return Ok(tool_result_content("input_text", text, images));
    }

    let text = take_tool_result_text(result);
    if !supports_image_input {
        return Ok(Value::String(text));
    }
    // The status above may describe media and other content. Once rendered,
    // those sources are no longer needed. Drop each encoded image as soon as
    // its new data URL exists, rather than retaining every overlapping pair.
    let images = std::mem::take(&mut result.content)
        .into_iter()
        .filter_map(|part| match part {
            crate::domain::ToolContent::Image { mime_type, data } => Some(openai_image_block(
                data_url_parts(&mime_type, &data).concat(),
            )),
            _ => None,
        });
    Ok(tool_result_content("input_text", text, images))
}

#[cfg(test)]
#[test]
fn owned_inline_media_retires_sources_after_rendering_the_original_caption() {
    use crate::domain::{ToolContent, ToolResult};

    let mut result = ToolResult::ok("fixture".into(), "").with_content(vec![
        ToolContent::Text {
            text: "шаг 1".into(),
        },
        ToolContent::Image {
            mime_type: "image/png".into(),
            data: "a".repeat(96 * 1024),
        },
        ToolContent::Binary {
            mime_type: "application/zip".into(),
            data: "never sent".into(),
        },
        ToolContent::Image {
            mime_type: "image/gif".into(),
            data: "b".repeat(64 * 1024),
        },
    ]);
    let original = result.clone();
    let borrowed = openai_tool_output(&mut result, true, true).unwrap();
    assert_eq!(result, original);
    assert_eq!(borrowed[0]["text"], original.text_or_status());
    assert_eq!(borrowed.as_array().unwrap().len(), 3);
    assert_eq!(
        borrowed[1]["image_url"],
        format!("data:image/png;base64,{}", "a".repeat(96 * 1024))
    );
    assert_eq!(
        borrowed[2]["image_url"],
        format!("data:image/gif;base64,{}", "b".repeat(64 * 1024))
    );
    let error = openai_tool_output(&mut result, false, false).unwrap_err();
    assert!(error.to_string().contains("image input is disabled"));
    assert_eq!(result, original);
    let owned = openai_tool_output(&mut result, true, false).unwrap();
    assert_eq!(owned.to_string(), borrowed.to_string());
    assert_eq!(result.content.capacity(), 0);
}

fn openai_image_block(url: String) -> Value {
    let mut block = serde_json::Map::with_capacity(3);
    block.insert("type".into(), Value::String("input_image".into()));
    block.insert("image_url".into(), Value::String(url));
    block.insert("detail".into(), Value::String("auto".into()));
    Value::Object(block)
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
