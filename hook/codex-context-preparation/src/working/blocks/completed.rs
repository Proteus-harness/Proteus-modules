//! Evidence that a previous exchange can be selected. Never infer completion
//! from a rendered shell line, an idle timeout or a reused session number.
use super::*;
use proteus_contracts::{
    contracts::{
        AGENT_CONTROL_SCHEMA_VERSION, AgentLifecycleStatus as Status, AgentSpawnReceipt,
        AgentWaitSnapshot,
    },
    domain::ExecutionId,
};

// Resolve a tool's output by call ID, even when steering separated it from
// the call or several parallel calls drain in a different order. This is not
// permission to remove the interval between them.
pub(in crate::working) struct Exchange<'a> {
    pub start: usize,
    pub end: usize,
    pub call: &'a ToolCall,
    pub result: &'a ToolResult,
}

pub(in crate::working) fn exchanges<'a>(
    messages: &'a [CanonicalMessage],
    counts: &HashMap<&str, usize>,
) -> Vec<Exchange<'a>> {
    let mut calls = HashMap::new();
    let mut pairs = Vec::new();
    for (i, row) in messages.iter().enumerate() {
        // Do not materialize lazy JSON metadata for thousands of HistoryRef
        // placeholders. A row without any parts cannot contain either side.
        if row.parts.is_empty() || protected(&row.metadata) {
            continue;
        }
        if row.role == MessageRole::Assistant && row.tool_call_id.is_none() {
            for part in &row.parts {
                if let ContentPart::ToolCall { call } = &part.payload
                    && part.scope == PartScope::Conversation
                    && part.provenance == PartProvenance::Model
                    && !call.id.is_empty()
                    && counts.get(call.id.as_str()) == Some(&2)
                    && !protected(&call.args)
                    && call.args.get("questions").is_none()
                {
                    calls.insert(call.id.as_str(), (i, call));
                }
            }
        } else if row.role == MessageRole::Tool
            && let [part] = row.parts.as_slice()
            && part.provenance == PartProvenance::Tool
            && part.scope == PartScope::Conversation
            && let ContentPart::ToolResult { result } = &part.payload
            && row
                .tool_call_id
                .as_ref()
                .is_none_or(|id| id == &result.call_id)
            && result.ok
            && result.error.is_none()
            && !protected_flags(&result.metadata)
            && let Some((start, call)) = calls.remove(result.call_id.as_str())
        {
            pairs.push(Exchange {
                start,
                end: i,
                call,
                result,
            });
        }
    }
    pairs
}

/// A launch may outlive the client that could poll it. A retired terminal
/// is evidence of lost access, *not* an exit receipt. Do not unlock stdin,
/// infer a return code, or correlate an older command by a reused number.
pub(super) fn detached<'a>(
    group: &'a [CanonicalMessage],
    counts: &HashMap<&str, usize>,
    unbound: &HashSet<String>,
) -> Option<&'a str> {
    if group.len() != 2 || group[0].parts.len() != 1 {
        return None;
    }
    let Exchange { call, result, .. } = exchanges(group, counts).pop()?;
    let meta = &result.metadata;
    if call.name != "exec_command"
        || meta["exited"] != false
        || !meta["session_id"].as_i64().is_some_and(|id| id > 0)
    {
        return None;
    }
    let raw = meta["tool_terminal"]["id"].as_str()?;
    if !unbound.contains(raw) {
        return None;
    }
    let terminal: proteus_contracts::contracts::ToolTerminalRef =
        serde::Deserialize::deserialize(&meta["tool_terminal"]).ok()?;
    (terminal.id.get_version_num() == 4 && terminal.id.to_string() == raw).then_some(raw)
}

#[derive(Default)]
struct Process {
    start: Option<(usize, i64)>,
    polls: Vec<usize>,
    closed: bool,
    invalid: bool,
}

// Key by result position, not the start of a possibly multi-call message.
// A terminal receipt must follow the launch and match both generation and
// handle. A cross-generation handle collision never supplies evidence.
pub(in crate::working) fn completed(
    messages: &[CanonicalMessage],
    pairs: &[Exchange<'_>],
) -> HashSet<usize> {
    let mut processes = HashMap::<ExecutionId, Process>::new();
    let mut children = HashMap::new();
    let mut complete = HashSet::new();
    for &Exchange {
        start,
        end: i,
        call,
        result,
    } in pairs
    {
        if i >= messages.len() {
            break;
        }
        if !matches!(call.name.as_str(), "exec_command" | "write_stdin")
            && (start + 1 != i
                || messages[start].parts.len() != 1
                || start > 0 && has_calls(&messages[start - 1])
                || messages
                    .get(i + 1)
                    .is_some_and(|m| m.role == MessageRole::Tool))
        {
            continue;
        }
        let meta = &result.metadata;
        match call.name.as_str() {
            "exec_command" | "write_stdin" => {
                let Some(generation): Option<ExecutionId> = meta
                    .get("exec_generation")
                    .and_then(|value| serde::Deserialize::deserialize(value).ok())
                else {
                    continue;
                };
                if generation.into_uuid().get_version_num() != 4 {
                    continue;
                }
                let process = processes.entry(generation).or_default();
                let handle = meta["session_id"].as_i64().filter(|n| *n > 0);
                match (call.name.as_str(), process.start, meta["exited"].as_bool()) {
                    ("exec_command", None, Some(false)) if let Some(id) = handle => {
                        process.start = Some((i, id))
                    }
                    ("write_stdin", Some((launch, id)), Some(exited))
                        if start > launch
                            && !process.closed
                            && call.args["session_id"].as_i64() == Some(id) =>
                    {
                        if exited && meta["session_id"].is_null() {
                            process.closed = true;
                        } else if !exited && handle == Some(id) {
                            process.polls.push(i);
                        } else {
                            process.invalid = true;
                        }
                    }
                    _ => process.invalid = true,
                }
            }
            "spawn_agent" if meta["tool"] == "spawn_agent" => {
                let Ok(receipt) = serde_json::from_str::<AgentSpawnReceipt>(&result.output) else {
                    continue;
                };
                if receipt.schema_version == AGENT_CONTROL_SCHEMA_VERSION
                    && receipt.status == Status::Running
                    && receipt.generation > 0
                    && receipt.path.task_name() == Some(receipt.task_name.as_str())
                    && meta["path"] == receipt.path.as_str()
                    && call.args["task_name"] == receipt.task_name
                    && call.args["agent_type"] == receipt.agent_type
                {
                    children
                        .entry((receipt.path, receipt.generation))
                        .and_modify(|candidate| *candidate = None)
                        .or_insert(Some((i, receipt.agent_type, false)));
                }
            }
            "wait_agent" if meta["tool"] == "wait_agent" => {
                let Ok(receipt) = serde_json::from_str::<AgentWaitSnapshot>(&result.output) else {
                    continue;
                };
                if receipt.timed_out
                    || receipt.agents.is_empty()
                    || !receipt.agents.iter().all(|a| {
                        a.generation > 0
                            && a.path.task_name() == Some(a.task_name.as_str())
                            && matches!(
                                a.status,
                                Status::Completed
                                    | Status::Errored
                                    | Status::Cancelled
                                    | Status::TimedOut
                            )
                    })
                {
                    continue;
                }
                // The terminal report remains independently selectable.
                complete.insert(i);
                for agent in receipt.agents {
                    if let Some(Some((_, kind, done))) =
                        children.get_mut(&(agent.path, agent.generation))
                        && *kind == agent.agent_type
                    {
                        *done = true;
                    }
                }
            }
            _ => {}
        }
    }
    for p in processes.into_values().filter(|p| p.closed && !p.invalid) {
        if let Some((start, _)) = p.start {
            complete.insert(start);
            complete.extend(p.polls);
        }
    }
    for (start, _, done) in children.into_values().flatten() {
        if done {
            complete.insert(start);
        }
    }
    complete
}
