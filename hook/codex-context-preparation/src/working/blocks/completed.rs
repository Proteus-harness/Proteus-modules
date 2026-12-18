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

// Only singleton exchanges can supply evidence. Parallel groups, request
// repairs, secret answers and ambiguous IDs keep the conservative rules.
fn exchange<'a>(
    pair: &'a [CanonicalMessage],
    counts: &HashMap<&str, usize>,
) -> Option<(&'a ToolCall, &'a ToolResult)> {
    let [a, b] = pair else { return None };
    let ([x], [y]) = (a.parts.as_slice(), b.parts.as_slice()) else {
        return None;
    };
    let (ContentPart::ToolCall { call }, ContentPart::ToolResult { result }) =
        (&x.payload, &y.payload)
    else {
        return None;
    };
    (a.role == MessageRole::Assistant
        && b.role == MessageRole::Tool
        && a.tool_call_id.is_none()
        && x.provenance == PartProvenance::Model
        && y.provenance == PartProvenance::Tool
        && x.scope == PartScope::Conversation
        && y.scope == PartScope::Conversation
        && !call.id.is_empty()
        && call.id == result.call_id
        && counts.get(call.id.as_str()) == Some(&2)
        && b.tool_call_id.as_ref().is_none_or(|id| id == &call.id)
        && result.ok
        && result.error.is_none()
        && !protected(&a.metadata)
        && !protected(&b.metadata)
        && !protected(&call.args)
        && !protected_flags(&result.metadata)
        && call.args.get("questions").is_none())
    .then_some((call, result))
}

/// A launch may outlive the client that could poll it. A retired terminal
/// is evidence of lost access, *not* an exit receipt. Do not unlock stdin,
/// infer a return code, or correlate an older command by a reused number.
pub(super) fn detached<'a>(
    group: &'a [CanonicalMessage],
    counts: &HashMap<&str, usize>,
    unbound: &HashSet<String>,
) -> Option<&'a str> {
    let (call, result) = exchange(group, counts)?;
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

pub(super) fn completed(
    messages: &[CanonicalMessage],
    counts: &HashMap<&str, usize>,
) -> HashSet<usize> {
    let mut processes = HashMap::<ExecutionId, Process>::new();
    let mut children = HashMap::new();
    let mut complete = HashSet::new();
    for (i, pair) in messages.windows(2).enumerate() {
        if i > 0 && has_calls(&messages[i - 1])
            || messages
                .get(i + 2)
                .is_some_and(|m| m.role == MessageRole::Tool)
        {
            continue;
        }
        let Some((call, result)) = exchange(pair, counts) else {
            continue;
        };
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
                    ("write_stdin", Some((_, id)), Some(exited))
                        if !process.closed && call.args["session_id"].as_i64() == Some(id) =>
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
