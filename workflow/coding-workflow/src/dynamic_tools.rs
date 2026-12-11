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

pub fn is_meta_tool(name: &str) -> bool {
    matches!(name, TOOL_SEARCH | TOOL_DESCRIBE | TOOL_CALL)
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
    let mut tools = vec![
        ToolSpec::new(
            TOOL_SEARCH,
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
        .with_surface(ToolSurface::workflow_function())
        .with_parallel_tool_calls(true)
        .with_metadata(json!({
            "category": "proteus_dynamic_tools",
            "hot": true,
        })),
        ToolSpec::new(
            TOOL_DESCRIBE,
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
        .with_surface(ToolSurface::workflow_function())
        .with_parallel_tool_calls(true)
        .with_metadata(json!({
            "category": "proteus_dynamic_tools",
            "hot": true,
        })),
    ];
    if phase == "plan" {
        return tools;
    }
    tools.push(
        ToolSpec::new(
            TOOL_CALL,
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
        )
        .with_surface(ToolSurface::workflow_function())
        .with_metadata(json!({
            "category": "proteus_dynamic_tools",
            "hot": true,
        })),
    );
    tools
}

pub fn all_policy_visible_tools(
    host: &WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
) -> Result<Vec<ToolSpec>, ProcessModuleError> {
    host.visible_tools(&input.task.cwd)
        .map_err(|error| ProcessModuleError::new(error.message))
}

fn validated_meta_args<'a>(call: &'a ToolCall, phase: &str) -> Result<Cow<'a, Value>, ToolResult> {
    let spec = meta_tool_specs_for_phase(phase)
        .into_iter()
        .find(|spec| spec.name == call.name)
        .ok_or_else(|| {
            ToolResult::error(
                call.id.clone(),
                "workflow tool is unavailable in this phase",
            )
        })?;
    if let Some(error) = proteus_contracts::domain::validate_tool_call_args(call, &spec) {
        return Err(ToolResult::error(call.id.clone(), error)
            .with_metadata(json!({"validation_error":true})));
    }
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
    let tools = all_policy_visible_tools(host, input)?;
    let query_terms = tokenize(query);
    let mut ranked = tools
        .iter()
        .filter(|tool| !is_meta_tool(&tool.name))
        .filter(|tool| safety_matches(tool, safety))
        .map(|tool| (score_tool(tool, &query_terms), tool))
        .filter(|(score, _)| *score > 0.0)
        .collect::<Vec<_>>();

    ranked.sort_by(|(left_score, left_tool), (right_score, right_tool)| {
        right_score
            .partial_cmp(left_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left_tool.name.cmp(&right_tool.name))
    });

    let matches = ranked
        .into_iter()
        .take(limit)
        .map(|(score, tool)| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "safety": safety_label(&tool.safety),
                "score": score,
                "required_args": required_args(tool),
                "metadata": compact_metadata(&tool.metadata),
            })
        })
        .collect::<Vec<_>>();
    json_result(
        call,
        json!({
            "matches": matches,
            "query": query,
            "searched": tools.len(),
        }),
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

fn required_args(tool: &ToolSpec) -> Vec<String> {
    tool.input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|required| {
            required
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn compact_metadata(metadata: &Value) -> Value {
    let mut compact = serde_json::Map::new();
    if let Some(tags) = metadata.get("tags") {
        compact.insert("tags".to_owned(), tags.clone());
    }
    if let Some(aliases) = metadata.get("aliases") {
        compact.insert("aliases".to_owned(), aliases.clone());
    }
    if let Some(category) = metadata.get("category") {
        compact.insert("category".to_owned(), category.clone());
    }
    Value::Object(compact)
}

fn score_tool(tool: &ToolSpec, query_terms: &HashSet<String>) -> f32 {
    if query_terms.is_empty() {
        return 0.0;
    }

    let mut score = 0.0;
    score += overlap(query_terms, &tokenize(&tool.name)) as f32 * 5.0;
    score += overlap(query_terms, &tokenize(&tool.description)) as f32 * 1.5;
    score += overlap(query_terms, &tokenize(&tool.input_schema.to_string())) as f32 * 0.5;
    score += overlap(query_terms, &metadata_terms(&tool.metadata)) as f32 * 2.0;
    score
}

fn tokenize(value: &str) -> HashSet<String> {
    let mut terms = HashSet::new();
    extend_terms(value, &mut terms);
    terms
}

fn extend_terms(value: &str, terms: &mut HashSet<String>) {
    terms.extend(
        value
            .to_lowercase()
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .filter(|term| term.len() > 2)
            .map(str::to_owned),
    );
}

fn overlap(left: &HashSet<String>, right: &HashSet<String>) -> usize {
    left.intersection(right).count()
}

fn metadata_terms(metadata: &Value) -> HashSet<String> {
    let mut terms = HashSet::new();
    collect_metadata_terms(metadata, &mut terms);
    terms
}

fn collect_metadata_terms(value: &Value, terms: &mut HashSet<String>) {
    match value {
        Value::String(text) => extend_terms(text, terms),
        Value::Array(items) => {
            for item in items {
                collect_metadata_terms(item, terms);
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                extend_terms(key, terms);
                collect_metadata_terms(value, terms);
            }
        }
        _ => {}
    }
}
