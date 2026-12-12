use std::{borrow::Cow, collections::HashSet};

use proteus_contracts::{
    contracts::ToolSelectionCandidate,
    domain::{ToolCall, ToolResult, ToolSafety, ToolSpec, ToolSurface},
    process_module::{ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput},
};
use serde_json::{Value, json};

use crate::host::execute_tool;

pub const TOOL_SEARCH: &str = "proteus_tool_search";
pub const TOOL_DESCRIBE: &str = "proteus_tool_describe";
pub const TOOL_CALL: &str = "proteus_tool_call";

pub const INSTRUCTIONS: &str = "\
You do not receive the full tool catalog up front. Use directly available \
tools for common tasks. If you need a capability that is not currently \
available, call proteus_tool_search with a natural-language query, then \
proteus_tool_describe if you need the argument schema. If proteus_tool_call is \
available, invoke a discovered tool with the discovered tool name and args. In \
planning, use search/describe only. Search may also return tools that are \
already directly available; prefer calling those directly. Do not guess hidden \
tool names unless they were returned by search or describe.";

const META_TOOL_NAMES: [&str; 3] = [TOOL_SEARCH, TOOL_DESCRIBE, TOOL_CALL];

pub fn is_meta_tool(name: &str) -> bool {
    META_TOOL_NAMES.contains(&name)
}

pub fn append_meta_tools_if_hidden(
    selected: &mut Vec<ToolSpec>,
    all_candidates: &[ToolSelectionCandidate],
    phase: &str,
) -> bool {
    let selected_names = selected
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    let has_hidden = all_candidates
        .iter()
        .filter(|tool| phase != "plan" || matches!(tool.safety, ToolSafety::ReadOnly))
        .any(|tool| !selected_names.contains(tool.name.as_str()));
    if !has_hidden {
        return false;
    }

    let mut missing = meta_tool_specs_for_phase(phase);
    missing.retain(|tool| !selected_names.contains(tool.name.as_str()));
    selected.extend(missing);
    true
}

pub fn meta_tool_specs_for_phase(phase: &str) -> Vec<ToolSpec> {
    META_TOOL_NAMES
        .into_iter()
        .filter_map(|name| meta_tool_spec(name, phase))
        .collect()
}

fn meta_tool_spec(name: &str, phase: &str) -> Option<ToolSpec> {
    let spec = match name {
        TOOL_SEARCH => ToolSpec::new(
            name,
            "Search all policy-visible Proteus tools by capability, including tools that are not in the current hot set. Returns compact matches without full schemas.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Natural-language capability or tool you need."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of matches to return."
                    },
                    "safety": {
                        "type": "string",
                        "enum": ["read_only", "writes_files", "runs_commands", "network", "dangerous"]
                    }
                },
                "required": ["query"]
            }),
            ToolSafety::ReadOnly,
        )
        .with_parallel_tool_calls(true),
        TOOL_DESCRIBE => ToolSpec::new(
            name,
            "Describe one policy-visible Proteus tool by exact name, including its input schema.",
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Tool name returned by proteus_tool_search."
                    }
                },
                "required": ["name"]
            }),
            ToolSafety::ReadOnly,
        )
        .with_parallel_tool_calls(true),
        TOOL_CALL if phase != "plan" => ToolSpec::new(
            name,
            "Invoke a policy-visible Proteus tool that is not directly available through the normal policy, approval, validation, timeout, and event-log path.",
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Hidden tool name returned by proteus_tool_search or proteus_tool_describe."
                    },
                    "args": {
                        "type": "object",
                        "description": "Arguments for the hidden tool. Use proteus_tool_describe first if unsure."
                    }
                },
                "required": ["name", "args"]
            }),
            ToolSafety::WritesFiles,
        ),
        _ => return None,
    };
    Some(
        spec.with_surface(ToolSurface::workflow_function())
            .with_metadata(json!({
                "category": "proteus_dynamic_tools",
                "hot": true,
            })),
    )
}

pub fn all_policy_visible_tools(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
) -> Result<Vec<ToolSpec>, ProcessModuleError> {
    host.visible_tools(&input.task.cwd)
        .map_err(|error| ProcessModuleError::new(error.message))
}

fn validated_meta_args<'a>(call: &'a ToolCall, phase: &str) -> Result<Cow<'a, Value>, ToolResult> {
    let Some(spec) = meta_tool_spec(&call.name, phase) else {
        return Err(ToolResult::error(
            call.id.clone(),
            "workflow tool is unavailable in this phase",
        ));
    };
    if let Some(error) = proteus_contracts::domain::validate_tool_call_args(call, &spec) {
        return Err(ToolResult::error(call.id.clone(), error)
            .with_metadata(json!({"validation_error":true})));
    }
    drop(spec);
    match call.raw_arguments.as_deref() {
        Some(raw) => serde_json::from_str(raw).map(Cow::Owned).map_err(|error| {
            ToolResult::error(
                call.id.clone(),
                format!("failed to parse function arguments: {error}"),
            )
        }),
        None => Ok(Cow::Borrowed(&call.args)),
    }
}

pub fn handle_meta_tool_call(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    call: &ToolCall,
    phase: &str,
) -> Result<ToolResult, ProcessModuleError> {
    // Deferred preparation normalizes its own call, including for checkpoints.
    if call.name == TOOL_CALL {
        return handle_deferred_call(host, input, call, phase);
    }
    let args = match validated_meta_args(call, phase) {
        Ok(args) => args,
        Err(result) => return Ok(result),
    };
    match call.name.as_str() {
        TOOL_SEARCH => handle_search(host, input, call, &args),
        TOOL_DESCRIBE => handle_describe(host, input, call, &args),
        _ => Ok(ToolResult::error(
            call.id.clone(),
            format!("unknown Proteus meta-tool '{}'", call.name),
        )),
    }
}

fn handle_search(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    call: &ToolCall,
    args: &Value,
) -> Result<ToolResult, ProcessModuleError> {
    let Some(args) = args.as_object() else {
        return Ok(ToolResult::error(
            call.id.clone(),
            "proteus_tool_search args must be an object",
        ));
    };
    let Some(query) = args.get("query").and_then(Value::as_str) else {
        return Ok(ToolResult::error(
            call.id.clone(),
            "proteus_tool_search requires string arg 'query'",
        ));
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 20) as usize;
    let safety = args.get("safety").and_then(Value::as_str);
    let mut tools = all_policy_visible_tools(host, input)?;
    let query_terms = tokenize(query);
    let mut ranked = tools
        .iter_mut()
        .filter(|tool| !is_meta_tool(&tool.name))
        .filter(|tool| safety_matches(tool, safety))
        .map(|tool| (score_tool(tool, &query_terms), tool))
        .filter(|(score, _)| *score > 0.0)
        .collect::<Vec<_>>();

    drop(query_terms);
    ranked.sort_by(|(left_score, left_tool), (right_score, right_tool)| {
        right_score
            .partial_cmp(left_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left_tool.name.cmp(&right_tool.name))
    });

    let matches = ranked
        .into_iter()
        .take(limit)
        .map(|(score, tool)| take_search_match(tool, score))
        .collect();
    let searched = tools.len();
    // Only the compact matches are needed while encoding the reply.
    drop(tools);
    json_result(
        call,
        Value::Object(serde_json::Map::from_iter([
            ("matches".into(), Value::Array(matches)),
            ("query".into(), query.into()),
            ("searched".into(), searched.into()),
        ])),
    )
}

fn handle_describe(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    call: &ToolCall,
    args: &Value,
) -> Result<ToolResult, ProcessModuleError> {
    let Some(args) = args.as_object() else {
        return Ok(ToolResult::error(
            call.id.clone(),
            "proteus_tool_describe args must be an object",
        ));
    };
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return Ok(ToolResult::error(
            call.id.clone(),
            "proteus_tool_describe requires string arg 'name'",
        ));
    };
    if is_meta_tool(name) {
        return Ok(ToolResult::error(
            call.id.clone(),
            "proteus_tool_describe cannot describe Proteus meta-tools",
        ));
    }

    let Some(tool) = all_policy_visible_tools(host, input)?
        .into_iter()
        .find(|tool| tool.name == name)
    else {
        return Ok(ToolResult::error(
            call.id.clone(),
            format!("tool '{name}' is not available or is denied by policy"),
        ));
    };
    let usage_hint = if matches!(tool.surface, ToolSurface::ProviderHosted { .. }) {
        "This provider-hosted tool must be exposed directly on a model request.".to_owned()
    } else {
        format!("Call through {TOOL_CALL} with name='{name}'.")
    };
    json_result(
        call,
        Value::Object(serde_json::Map::from_iter([
            ("name".into(), tool.name.into()),
            ("description".into(), tool.description.into()),
            ("safety".into(), safety_label(&tool.safety).into()),
            ("input_schema".into(), tool.input_schema),
            ("metadata".into(), tool.metadata),
            ("usage_hint".into(), usage_hint.into()),
        ])),
    )
}

pub(crate) enum DeferredCall {
    Execute(ToolCall),
    Rejected(ToolResult),
}

fn handle_deferred_call(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    outer_call: &ToolCall,
    phase: &str,
) -> Result<ToolResult, ProcessModuleError> {
    match prepare_deferred_call(host, input, outer_call, phase)? {
        DeferredCall::Execute(call) => execute_tool(host, input, &call),
        DeferredCall::Rejected(result) => Ok(result),
    }
}

pub(crate) fn prepare_deferred_call(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    outer_call: &ToolCall,
    phase: &str,
) -> Result<DeferredCall, ProcessModuleError> {
    let effective_args = match validated_meta_args(outer_call, phase) {
        Ok(args) => args,
        Err(result) => return Ok(DeferredCall::Rejected(result)),
    };
    let Some(args) = effective_args.as_object() else {
        return Ok(DeferredCall::Rejected(ToolResult::error(
            outer_call.id.clone(),
            "proteus_tool_call args must be an object",
        )));
    };
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return Ok(DeferredCall::Rejected(ToolResult::error(
            outer_call.id.clone(),
            "proteus_tool_call requires string arg 'name'",
        )));
    };
    if is_meta_tool(name) {
        return Ok(DeferredCall::Rejected(ToolResult::error(
            outer_call.id.clone(),
            "proteus_tool_call cannot call Proteus meta-tools",
        )));
    }

    let tools = all_policy_visible_tools(host, input)?;
    let Some(spec) = tools.iter().find(|tool| tool.name == name) else {
        return Ok(DeferredCall::Rejected(ToolResult::error(
            outer_call.id.clone(),
            format!("tool '{name}' is not available or is denied by policy"),
        )));
    };
    if matches!(spec.surface, ToolSurface::ProviderHosted { .. }) {
        return Ok(DeferredCall::Rejected(ToolResult::error(
            outer_call.id.clone(),
            format!(
                "provider-hosted tool '{name}' cannot be invoked through {TOOL_CALL}; it must be exposed directly on the model request"
            ),
        )));
    }
    if phase == "plan" && !matches!(spec.safety, ToolSafety::ReadOnly) {
        return Ok(DeferredCall::Rejected(ToolResult::error(
            outer_call.id.clone(),
            format!(
                "tool '{name}' is not available through proteus_tool_call in plan phase because it is {}",
                safety_label(&spec.safety)
            ),
        )));
    }

    // The execution call owns a compact copy of the arguments. Release
    // the catalog before building it, not after both payloads overlap.
    drop(tools);
    let inner_args = args.get("args").cloned().unwrap_or_else(|| json!({}));
    Ok(DeferredCall::Execute(ToolCall::new(
        outer_call.id.clone(),
        name,
        inner_args,
    )))
}

fn json_result(call: &ToolCall, value: Value) -> Result<ToolResult, ProcessModuleError> {
    Ok(ToolResult::ok(
        call.id.clone(),
        serde_json::to_string(&value)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?,
    )
    .with_metadata(json!({
        "tool": call.name,
    })))
}

fn safety_matches(tool: &ToolSpec, safety: Option<&str>) -> bool {
    let Some(safety) = safety else {
        return true;
    };
    safety_label(&tool.safety) == safety
}

fn safety_label(safety: &ToolSafety) -> &'static str {
    match safety {
        ToolSafety::ReadOnly => "read_only",
        ToolSafety::WritesFiles => "writes_files",
        ToolSafety::RunsCommands => "runs_commands",
        ToolSafety::Network => "network",
        ToolSafety::Dangerous => "dangerous",
    }
}

// Ranking is complete. Move only the public projection out of this request's
// disposable catalog, never a whole schema or arbitrary metadata.
fn take_search_match(tool: &mut ToolSpec, score: f32) -> Value {
    let mut required = tool
        .input_schema
        .get_mut("required")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    required.retain(Value::is_string);
    required.shrink_to_fit();
    let mut metadata = serde_json::Map::new();
    for key in ["tags", "aliases", "category"] {
        if let Some(value) = tool.metadata.get_mut(key) {
            metadata.insert(key.to_owned(), value.take());
        }
    }
    Value::Object(serde_json::Map::from_iter([
        ("name".into(), std::mem::take(&mut tool.name).into()),
        (
            "description".into(),
            std::mem::take(&mut tool.description).into(),
        ),
        ("safety".into(), safety_label(&tool.safety).into()),
        ("score".into(), score.into()),
        ("required_args".into(), Value::Array(required)),
        ("metadata".into(), Value::Object(metadata)),
    ]))
}

fn score_tool(tool: &ToolSpec, query_terms: &HashSet<String>) -> f32 {
    if query_terms.is_empty() {
        return 0.0;
    }

    // Each query word counts once per field, even across nested metadata.
    let overlap = |text: &str| {
        let mut matched = HashSet::new();
        collect_matches(text, query_terms, &mut matched);
        matched.len() as f32
    };
    let mut score = overlap(&tool.name) * 5.0;
    score += overlap(&tool.description) * 1.5;
    score += overlap(&tool.input_schema.to_string()) * 0.5;

    let mut matched = HashSet::new();
    collect_metadata_matches(&tool.metadata, query_terms, &mut matched);
    score + matched.len() as f32 * 2.0
}

fn tokenize(value: &str) -> HashSet<String> {
    words(&value.to_lowercase()).map(str::to_owned).collect()
}

fn words(lowercase: &str) -> impl Iterator<Item = &str> {
    lowercase
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|term| term.len() > 2)
}

fn collect_matches<'q>(value: &str, query: &'q HashSet<String>, matched: &mut HashSet<&'q str>) {
    if matched.len() == query.len() {
        return;
    }
    let lowercase = if value
        .bytes()
        .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
    {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(value.to_lowercase())
    };
    for word in words(&lowercase) {
        if let Some(term) = query.get(word) {
            matched.insert(term.as_str());
            if matched.len() == query.len() {
                break;
            }
        }
    }
}

fn collect_metadata_matches<'q>(
    value: &Value,
    query: &'q HashSet<String>,
    matched: &mut HashSet<&'q str>,
) {
    match value {
        Value::String(text) => collect_matches(text, query, matched),
        Value::Array(items) => {
            for item in items {
                collect_metadata_matches(item, query, matched);
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                collect_matches(key, query, matched);
                collect_metadata_matches(value, query, matched);
            }
        }
        _ => {}
    }
}
