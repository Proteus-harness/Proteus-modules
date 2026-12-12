//! Proteus request-time tool selection heuristic as an ordinary hook.
//!
//! This stable hot-set and optional intent-ranking strategy is not upstream
//! Codex parity. It only narrows the preceding policy-visible tools.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::{self, Write},
};

use proteus_contracts::{
    contracts::{HookEvent, HookInput, HookResponse, ToolSelectionInput, ToolSelectionOutput},
    domain::{ToolSafety, ToolSpec, ToolSurface},
    process_module::{HookModule, HookModuleHost, ModuleRegistry, ProcessModuleError},
};
#[cfg(test)]
use serde_json::json;
use serde_json::{Map, Value};

mod config;
mod config_schema;
use config::DynamicSelectionConfig;
pub use config_schema::config_schema;

const MODULE_ID: &str = "tool_selection.dynamic";
const DEFAULT_MAX_HOT_TOOLS: usize = 10;
const DEFAULT_ALWAYS_INCLUDE: &[&str] = &["request_user_input", "update_plan"];

const STABLE_PRIORITY: &[&str] = &[
    "read_file",
    "read_many_files",
    "grep",
    "search",
    "git_diff",
    "git_status",
    "find_files",
    "list_dir",
    "apply_patch",
    "write_file",
    "shell",
    "remember_fact",
];

const SHELL_TERMS: &[&str] = &[
    "test", "tests", "build", "run", "cargo", "npm", "python", "pytest", "command", "shell", "bash",
];
const EDIT_TERMS: &[&str] = &[
    "edit",
    "fix",
    "patch",
    "change",
    "modify",
    "replace",
    "refactor",
    "implement",
    "update",
];
const WRITE_TERMS: &[&str] = &["write", "create", "generate", "new", "file"];
const MEMORY_TERMS: &[&str] = &["remember", "preference", "fact", "memory"];

#[derive(Default)]
pub struct DynamicToolSelectionHook {
    config: DynamicSelectionConfig,
}

impl HookModule for DynamicToolSelectionHook {
    fn invoke_json(
        &self,
        input_json: String,
        _host: &mut dyn HookModuleHost,
    ) -> Result<String, ProcessModuleError> {
        // Validate the whole envelope, then retain only the event during selection.
        let event = serde_json::from_str::<HookInput>(&input_json)
            .map_err(error)?
            .event;
        drop(input_json);
        let response = match event {
            HookEvent::BeforeToolSelection { mut input, output } => {
                // Narrow only the validated preceding candidate, never restore tools.
                input.candidates = output.tools;
                HookResponse::ToolSelection {
                    output: select_tools(input, &self.config),
                }
            }
            _ => HookResponse::Continue,
        };
        serde_json::to_string(&response).map_err(error)
    }
}

fn select_tools(input: ToolSelectionInput, config: &DynamicSelectionConfig) -> ToolSelectionOutput {
    let candidate_count = input.candidates.len();
    // Release the task and request context before inspecting the tool catalog.
    let (query, phase, configured_max_tools) = {
        let request = input.request;
        let limit = request.max_tools.unwrap_or(config.max_hot_tools).max(1);
        (request.query, request.phase, limit)
    };
    let query = query
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_default();
    let before = estimate_tool_schema_tokens(&input.candidates);
    let candidates = input
        .candidates
        .into_iter()
        .filter(|tool| phase_allows(tool, phase.as_deref()))
        .collect::<Vec<_>>();
    let max_tools = selection_limit(&candidates, configured_max_tools, &config.always_include);

    if candidates.len() <= max_tools {
        let reasons = candidates
            .iter()
            .map(|tool| (tool.name.clone(), "all_candidates_fit".to_owned()))
            .collect();
        return output(
            candidates,
            candidate_count,
            max_tools,
            query,
            phase,
            before,
            reasons,
        );
    }

    let mut selected_indices = Vec::new();
    let mut selected_names = HashSet::new();
    let mut selected_reasons = HashMap::new();

    for name in &config.always_include {
        if selected_indices.len() >= max_tools {
            break;
        }
        if let Some((index, tool)) = candidates
            .iter()
            .enumerate()
            .find(|(_, tool)| tool.name == name.as_str())
            && selected_names.insert(tool.name.clone())
        {
            selected_reasons.insert(tool.name.clone(), "always_include".to_owned());
            selected_indices.push(index);
        }
    }

    for (index, tool) in candidates
        .iter()
        .enumerate()
        .filter(|(_, tool)| matches!(tool.surface, ToolSurface::ProviderHosted { .. }))
    {
        if selected_names.insert(tool.name.clone()) {
            selected_reasons.insert(tool.name.clone(), "provider_hosted_direct".to_owned());
            selected_indices.push(index);
        }
    }

    for (index, tool) in candidates
        .iter()
        .enumerate()
        .filter(|(_, tool)| metadata_category(&tool.metadata) == Some("proteus_agent_control"))
    {
        if selected_names.insert(tool.name.clone()) {
            selected_reasons.insert(tool.name.clone(), "control_group".to_owned());
            selected_indices.push(index);
        }
    }

    let remaining = max_tools.saturating_sub(selected_indices.len());
    if remaining > 0 {
        let query_terms = tokenize(&query);
        let mut ranked = candidates
            .iter()
            .enumerate()
            .filter(|(_, tool)| !selected_names.contains(&tool.name))
            .map(|(index, tool)| {
                let scored = score_tool(tool, &query_terms);
                (scored.score, scored.reason, index)
            })
            .filter(|(score, _, _)| *score > 0.0)
            .collect::<Vec<_>>();

        ranked.sort_by(|(left_score, _, left), (right_score, _, right)| {
            right_score
                .partial_cmp(left_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| candidates[*left].name.cmp(&candidates[*right].name))
        });

        for (_, reason, index) in ranked.into_iter().take(remaining) {
            selected_reasons.insert(candidates[index].name.clone(), reason.to_owned());
            selected_indices.push(index);
        }
    }

    // Keep the ranking read-only, then move the chosen schemas in rank order.
    let mut slots = candidates.into_iter().map(Some).collect::<Vec<_>>();
    let selected = selected_indices
        .into_iter()
        .map(|index| slots[index].take().expect("candidate selected only once"))
        .collect();
    drop(slots);

    output(
        selected,
        candidate_count,
        max_tools,
        query,
        phase,
        before,
        selected_reasons,
    )
}

fn selection_limit(
    candidates: &[ToolSpec],
    configured_max_tools: usize,
    always_include: &[String],
) -> usize {
    // Root-owned collaboration tools form one protocol: exposing spawn but
    // hiding wait/follow-up (or vice versa) leaves the model with a broken
    // control surface. Keep the group atomic and grow the stable hot-set floor
    // only while those candidates are actually registered. Switching
    // agent_control.surface back to task removes the group without config edits.
    let control_names = candidates
        .iter()
        .filter(|tool| metadata_category(&tool.metadata) == Some("proteus_agent_control"))
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    // Provider-hosted tools cannot be invoked through the workflow's deferred
    // meta-call. If policy allowed one, it must stay on the direct surface.
    let hosted_names = candidates
        .iter()
        .filter(|tool| matches!(tool.surface, ToolSurface::ProviderHosted { .. }))
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    // Collaboration controls are an auxiliary protocol surface, not part of
    // the model's ordinary hot-tool budget. Adding the group must therefore
    // preserve the same number of direct read/search/edit tools that the
    // profile selected before collaboration was enabled.
    let max_tools = configured_max_tools
        .saturating_add(control_names.len())
        .saturating_add(hosted_names.len());
    // The union cannot exceed either the catalog size or the sum of the
    // three group sizes. Only a tighter budget needs an exact union.
    if max_tools >= candidates.len() || configured_max_tools >= always_include.len() {
        return max_tools;
    }
    let required_names = always_include
        .iter()
        .filter(|name| candidates.iter().any(|tool| tool.name == name.as_str()))
        .map(String::as_str)
        .chain(control_names.iter().copied())
        .chain(hosted_names.iter().copied())
        .collect::<HashSet<_>>();
    max_tools.max(required_names.len())
}

struct ScoredTool {
    score: f32,
    reason: &'static str,
}

fn score_tool(tool: &ToolSpec, query_terms: &HashSet<String>) -> ScoredTool {
    let mut score = 0.0;
    let mut reason = "codex_hot_set";

    if tool.name == "shell" && has_any(query_terms, SHELL_TERMS) {
        score += 100.0;
        reason = "intent_match";
    }
    if tool.name == "apply_patch" && has_any(query_terms, EDIT_TERMS) {
        score += 90.0;
        reason = "intent_match";
    }
    if tool.name == "write_file" && has_any(query_terms, WRITE_TERMS) {
        score += 70.0;
        reason = "intent_match";
    }
    if tool.name == "remember_fact" && has_any(query_terms, MEMORY_TERMS) {
        score += 55.0;
        reason = "intent_match";
    }

    let priority = codex_priority(&tool.name);
    if let Some(priority) = priority {
        score += priority;
    }
    if metadata_hot(&tool.metadata) {
        score += 25.0;
        reason = "metadata_hot";
    }

    let lexical = lexical_score(tool, query_terms);
    if lexical > 0.0 {
        score += lexical;
        if reason == "codex_hot_set" && priority.is_none() {
            reason = "lexical_match";
        }
    }

    score += safety_adjustment(&tool.safety);
    ScoredTool { score, reason }
}

/// Plan-фаза read-only: workflow всё равно вырежет write/shell из запроса,
/// поэтому selector не тратит на них hot set.
fn phase_allows(tool: &ToolSpec, phase: Option<&str>) -> bool {
    phase != Some("plan") || matches!(tool.safety, ToolSafety::ReadOnly)
}

fn codex_priority(name: &str) -> Option<f32> {
    STABLE_PRIORITY
        .iter()
        .position(|candidate| *candidate == name)
        .map(|index| (STABLE_PRIORITY.len() - index) as f32)
}

fn lexical_score(tool: &ToolSpec, query_terms: &HashSet<String>) -> f32 {
    if query_terms.is_empty() {
        return 0.0;
    }
    // Each query word counts once per field, even across nested metadata.
    let overlap = |text: &str| {
        let mut matched = HashSet::new();
        collect_matches(text, query_terms, &mut matched);
        matched.len() as f32
    };
    let mut score = overlap(&tool.name) * 6.0;
    score += overlap(&tool.description) * 2.0;
    score += overlap(&tool.input_schema.to_string());

    let mut matched = HashSet::new();
    collect_metadata_matches(&tool.metadata, query_terms, &mut matched);
    score + matched.len() as f32 * 2.0
}

fn safety_adjustment(safety: &ToolSafety) -> f32 {
    match safety {
        ToolSafety::ReadOnly => 0.5,
        ToolSafety::WritesFiles => 0.0,
        ToolSafety::RunsCommands => -0.5,
        ToolSafety::Network => -1.0,
        ToolSafety::Dangerous => -2.0,
    }
}

fn output(
    tools: Vec<ToolSpec>,
    candidate_count: usize,
    max_tools: usize,
    query: String,
    phase: Option<String>,
    before: usize,
    mut selected_reasons: HashMap<String, String>,
) -> ToolSelectionOutput {
    let selected_count = tools.len();
    // Selection only removes candidates; if none were removed, the total is unchanged.
    let after = if selected_count == candidate_count {
        before
    } else {
        estimate_tool_schema_tokens(&tools)
    };
    let mut selected_tools = Vec::with_capacity(selected_count);
    let mut reason_map = Map::new();
    for tool in &tools {
        selected_tools.push(Value::String(tool.name.clone()));
        // Keep list order and duplicates, but only one reason per name.
        let (name, reason) = selected_reasons
            .remove_entry(&tool.name)
            .unwrap_or_else(|| (tool.name.clone(), "selected".to_owned()));
        reason_map.entry(name).or_insert(Value::String(reason));
    }

    let query_source = if query.is_empty() {
        "stable_hot_set"
    } else {
        "explicit"
    };
    // Move strings, names and reasons into the result instead of serializing them again.
    let mut metadata = Map::new();
    metadata.insert("selector".into(), MODULE_ID.into());
    metadata.insert("query".into(), query.into());
    metadata.insert("query_source".into(), query_source.into());
    metadata.insert("phase".into(), phase.into());
    metadata.insert("candidate_count".into(), candidate_count.into());
    metadata.insert("selected_count".into(), selected_count.into());
    metadata.insert(
        "hidden_count".into(),
        candidate_count.saturating_sub(selected_count).into(),
    );
    metadata.insert("max_tools".into(), max_tools.into());
    metadata.insert("selected_tools".into(), Value::Array(selected_tools));
    metadata.insert("selected_tool_reasons".into(), Value::Object(reason_map));
    metadata.insert("estimated_schema_tokens_before".into(), before.into());
    metadata.insert("estimated_schema_tokens_after".into(), after.into());
    metadata.insert(
        "estimated_schema_tokens_saved".into(),
        before.saturating_sub(after).into(),
    );

    let mut output = ToolSelectionOutput::new(tools);
    output.metadata = Value::Object(metadata);
    output
}

fn estimate_tool_schema_tokens(tools: &[ToolSpec]) -> usize {
    tools
        .iter()
        .filter_map(|tool| serialized_json_len(tool).ok())
        .map(|bytes| bytes / 4)
        .sum()
}

fn serialized_json_len(value: &impl serde::Serialize) -> serde_json::Result<usize> {
    let mut counter = JsonByteCounter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

struct JsonByteCounter(usize);

impl Write for JsonByteCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Match the representable length of to_string's Vec<u8>, not a
        // saturating estimate or a serialization error that would be skipped.
        self.0 = self
            .0
            .checked_add(bytes.len())
            .filter(|length| *length <= isize::MAX as usize)
            .expect("capacity overflow");
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn has_any(terms: &HashSet<String>, needles: &[&str]) -> bool {
    needles.iter().any(|needle| terms.contains(*needle))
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

fn metadata_hot(metadata: &Value) -> bool {
    metadata
        .get("hot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn metadata_category(metadata: &Value) -> Option<&str> {
    metadata.get("category").and_then(Value::as_str)
}

fn error(error: impl std::fmt::Display) -> ProcessModuleError {
    ProcessModuleError::new(error.to_string())
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let hook = DynamicToolSelectionHook {
        config: DynamicSelectionConfig::from_value(registry.module_config())?,
    };
    registry.register_hook(MODULE_ID.to_owned(), Box::new(hook))
}

#[cfg(test)]
mod tests;
