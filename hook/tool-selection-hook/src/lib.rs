//! Proteus request-time tool selection heuristic as an ordinary hook.
//!
//! This stable hot-set and optional intent-ranking strategy is not upstream
//! Codex parity. It only narrows the preceding policy-visible tools.

use std::collections::{HashMap, HashSet};

use proteus_contracts::{
    contracts::{HookEvent, HookInput, HookResponse, ToolSelectionOutput, ToolSelectionRequest},
    domain::{ToolSafety, ToolSpec, ToolSurface},
    process_module::{HookModule, HookModuleHost, ModuleRegistry, ProcessModuleError},
};
use proteus_json_byte_count::serialized_json_len;
use proteus_tool_lexical::{score as lexical_score, tokenize};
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
    fn needs_conversation(&self) -> bool {
        false
    }

    fn invoke(
        &self,
        hook: &HookInput,
        _host: &mut dyn HookModuleHost,
    ) -> Result<HookResponse, ProcessModuleError> {
        // Rank only the preceding policy-visible candidate. The immutable
        // catalog and the conversation are not inputs to this heuristic.
        Ok(match &hook.event {
            HookEvent::BeforeToolSelection { input, output } => HookResponse::ToolSelection {
                output: select_tools(&input.request, &output.tools, &self.config),
            },
            _ => HookResponse::Continue,
        })
    }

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
            HookEvent::BeforeToolSelection { input, output } => {
                drop(input.candidates);
                HookResponse::ToolSelection {
                    output: select_owned_tools(&input.request, output.tools, &self.config),
                }
            }
            _ => HookResponse::Continue,
        };
        serde_json::to_string(&response).map_err(error)
    }
}

#[cfg(test)]
std::thread_local! {
    static RANK_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
std::thread_local! {
    static REQUIRED_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn required_candidate(candidates: &[&ToolSpec], name: &str) -> Option<usize> {
    candidates.iter().position(|tool| {
        #[cfg(test)]
        REQUIRED_PROBES.update(|count| count + 1);
        tool.name == name
    })
}

fn select_owned_tools(
    request: &ToolSelectionRequest,
    tools: Vec<ToolSpec>,
    config: &DynamicSelectionConfig,
) -> ToolSelectionOutput {
    let plan = plan_selection(request, &tools, config);
    let mut tools: Vec<_> = tools.into_iter().map(Some).collect();
    let selected = plan
        .indices
        .iter()
        .map(|&i| tools[i].take().expect("candidate selected only once"))
        .collect();
    drop(tools);
    plan.finish(selected)
}

fn select_tools(
    request: &ToolSelectionRequest,
    tools: &[ToolSpec],
    config: &DynamicSelectionConfig,
) -> ToolSelectionOutput {
    let plan = plan_selection(request, tools, config);
    let selected = plan.indices.iter().map(|&i| tools[i].clone()).collect();
    plan.finish(selected)
}

struct SelectionPlan {
    indices: Vec<usize>,
    candidate_count: usize,
    max_tools: usize,
    query: String,
    phase: Option<String>,
    omitted_tokens: usize,
    reasons: Map<String, Value>,
}

impl SelectionPlan {
    fn finish(self, selected: Vec<ToolSpec>) -> ToolSelectionOutput {
        output(
            selected,
            self.candidate_count,
            self.max_tools,
            self.query,
            self.phase,
            self.omitted_tokens,
            self.reasons,
        )
    }
}

fn plan_selection(
    request: &ToolSelectionRequest,
    tools: &[ToolSpec],
    config: &DynamicSelectionConfig,
) -> SelectionPlan {
    let candidate_count = tools.len();
    let configured_max_tools = request.max_tools.unwrap_or(config.max_hot_tools).max(1);
    let phase = request.phase.clone();
    let query = request
        .query
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_default()
        .to_owned();
    let mut omitted_tokens = 0;
    let mut ordinals = Vec::new();
    let candidates = tools
        .iter()
        .enumerate()
        .filter_map(|(index, tool)| {
            let allowed = phase_allows(tool, phase.as_deref());
            if !allowed {
                omitted_tokens += estimate_tool_schema_tokens([tool]);
            }
            if allowed {
                ordinals.push(index);
            }
            allowed.then_some(tool)
        })
        .collect::<Vec<_>>();
    // Small hot sets keep their allocation-free scan. For a large list,
    // index only the configured names, preserving each first allowed row.
    // Quota expansion and final selection use the same lazy index.
    let required_index = std::cell::OnceCell::new();
    let find_required = |name: &str| {
        if config.always_include.len() <= 16 {
            return required_candidate(&candidates, name);
        }
        let index = required_index.get_or_init(|| {
            let mut index: HashMap<_, Option<usize>> = config
                .always_include
                .iter()
                .map(|name| (name.as_str(), None))
                .collect();
            let mut missing = index.len();
            for (ordinal, tool) in candidates.iter().enumerate() {
                #[cfg(test)]
                REQUIRED_PROBES.update(|count| count + 1);
                if let Some(slot @ None) = index.get_mut(tool.name.as_str()) {
                    *slot = Some(ordinal);
                    missing -= 1;
                    if missing == 0 {
                        break;
                    }
                }
            }
            index
        });
        #[cfg(test)]
        REQUIRED_PROBES.update(|count| count + 1);
        index.get(name).copied().flatten()
    };
    let max_tools = selection_limit(
        &candidates,
        configured_max_tools,
        &config.always_include,
        &find_required,
    );

    if candidates.len() <= max_tools {
        let reasons = candidates
            .iter()
            .map(|tool| (tool.name.clone(), Value::from("all_candidates_fit")))
            .collect();
        return SelectionPlan {
            indices: ordinals,
            candidate_count,
            max_tools,
            query,
            phase,
            omitted_tokens,
            reasons,
        };
    }

    let mut selected_indices = Vec::new();
    // The report map is also the membership index for required selections.
    let mut reasons = Map::new();
    let mut select_required =
        |indices: &mut Vec<usize>, index: usize, tool: &ToolSpec, reason: &str| {
            if !reasons.contains_key(&tool.name) {
                reasons.insert(tool.name.clone(), reason.into());
                indices.push(index);
            }
        };

    for name in &config.always_include {
        if selected_indices.len() >= max_tools {
            break;
        }

        let ordinal = find_required(name);
        if let Some(index) = ordinal {
            select_required(
                &mut selected_indices,
                index,
                candidates[index],
                "always_include",
            );
        }
    }

    for (index, tool) in candidates
        .iter()
        .enumerate()
        .filter(|(_, tool)| matches!(tool.surface, ToolSurface::ProviderHosted { .. }))
    {
        select_required(&mut selected_indices, index, tool, "provider_hosted_direct");
    }

    for (index, tool) in candidates
        .iter()
        .enumerate()
        .filter(|(_, tool)| metadata_category(&tool.metadata) == Some("proteus_agent_control"))
    {
        select_required(&mut selected_indices, index, tool, "control_group");
    }

    let remaining = max_tools.saturating_sub(selected_indices.len());
    if remaining > 0 {
        let query_terms = tokenize(&query);
        let mut ranked = candidates
            .iter()
            .enumerate()
            .filter(|(_, tool)| !reasons.contains_key(&tool.name))
            .map(|(index, tool)| {
                let scored = score_tool(tool, &query_terms);
                (scored.score, scored.reason, index)
            })
            .filter(|(score, _, _)| *score > 0.0)
            .collect::<Vec<_>>();

        // The original ordinal preserves the stable order of equal names
        // and scores without an auxiliary buffer for the ranked list.
        let compare = |(left_score, _, left): &(f32, &'static str, usize),
                       (right_score, _, right): &(f32, &'static str, usize)| {
            #[cfg(test)]
            RANK_COMPARISONS.update(|count| count + 1);
            right_score
                .partial_cmp(left_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| candidates[*left].name.cmp(&candidates[*right].name))
                .then_with(|| left.cmp(right))
        };
        if ranked.len() > remaining {
            // Preserve the exact sorted prefix while avoiding a full order
            // for candidates that cannot enter the result.
            ranked.select_nth_unstable_by(remaining, compare);
            ranked.truncate(remaining);
        }
        ranked.sort_unstable_by(compare);

        // Ranked rows may share a name. Keep both rows and the last reason.
        for (_, reason, index) in ranked {
            reasons.insert(candidates[index].name.clone(), reason.into());
            selected_indices.push(index);
        }
    }

    let mut slots = candidates.into_iter().map(Some).collect::<Vec<_>>();
    let indices = selected_indices
        .into_iter()
        .map(|index| {
            slots[index].take().expect("candidate selected only once");
            ordinals[index]
        })
        .collect();
    omitted_tokens += estimate_tool_schema_tokens(slots.into_iter().flatten());
    SelectionPlan {
        indices,
        candidate_count,
        max_tools,
        query,
        phase,
        omitted_tokens,
        reasons,
    }
}

fn selection_limit(
    candidates: &[&ToolSpec],
    configured_max_tools: usize,
    always_include: &[String],
    find_required: &impl Fn(&str) -> Option<usize>,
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
        .filter(|name| find_required(name).is_some())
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

    let lexical = lexical_score(tool, query_terms, [6.0, 2.0, 1.0]);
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
    omitted_tokens: usize,
    reasons: Map<String, Value>,
) -> ToolSelectionOutput {
    let selected_count = tools.len();
    // Selected and omitted candidates partition the input. Count each schema
    // just once, including rows rejected before ranking by the phase filter.
    let after = estimate_tool_schema_tokens(&tools);
    let before = after + omitted_tokens;
    let selected_tools = tools
        .iter()
        .map(|tool| Value::String(tool.name.clone()))
        .collect();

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
    metadata.insert("selected_tool_reasons".into(), Value::Object(reasons));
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

fn estimate_tool_schema_tokens<'a>(tools: impl IntoIterator<Item = &'a ToolSpec>) -> usize {
    tools
        .into_iter()
        .filter_map(|tool| serialized_json_len(tool).ok())
        .map(|bytes| bytes / 4)
        .sum()
}

fn has_any(terms: &HashSet<String>, needles: &[&str]) -> bool {
    needles.iter().any(|needle| terms.contains(*needle))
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
