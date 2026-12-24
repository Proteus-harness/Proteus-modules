//! Read-only projection of the unfiltered request. Only complete, unambiguous
//! conversation segments may be excluded. No journal or message is modified.
mod completed;
use completed::completed;
pub(super) use completed::{Exchange, exchanges};

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use proteus_contracts::{
    domain::{ToolCall, ToolContent, ToolResult},
    model_standard::{CanonicalMessage, ContentPart, MessageRole, PartProvenance, PartScope},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Block {
    pub id: String,
    // The visible fields' digest, before applying the occurrence ordinal.
    // Replaying the ordinal is required when the input contains gaps.
    key: [u8; 32],
    pub range: Range<usize>,
    retired: bool,
    pub unbound: bool,
    pub label: String,
    pub preview: String,
    pub bytes: usize,
}

#[derive(Default)]
pub(super) struct Occurrences(HashMap<[u8; 32], u64>);

impl Occurrences {
    fn next(&mut self, key: [u8; 32]) -> String {
        let ordinal = self.0.entry(key).or_default();
        let digest = Sha256::new()
            .chain_update(key)
            .chain_update(ordinal.to_be_bytes())
            .finalize();
        *ordinal += 1;
        hex::encode(&digest[..12])
    }

    pub(super) fn replay(&mut self, block: &Block) -> String {
        self.next(block.key)
    }
}

impl Block {
    pub(super) fn is_local(&self) -> bool {
        !self.retired && !self.unbound
    }

    /// A later receipt can complete (or invalidate) a process or agent, and
    /// availability can change without altering a single canonical row. Keep
    /// those exchanges in the normal scan, including the final exit receipt.
    pub(super) fn independent(&self, group: &[CanonicalMessage]) -> bool {
        self.is_local()
            && !group.iter().flat_map(|m| &m.parts).any(|p| {
                matches!(&p.payload, ContentPart::ToolResult { result }
                    if !result.metadata["exec_generation"].is_null())
            })
    }
}

#[cfg(test)]
pub(super) fn scan(messages: &[CanonicalMessage]) -> Vec<Block> {
    scan_request(messages, &HashSet::new())
}

pub(super) fn scan_request(messages: &[CanonicalMessage], unbound: &HashSet<String>) -> Vec<Block> {
    collect(messages, request_boundary(messages).unwrap_or(0), unbound)
}

pub(super) fn request_boundary(messages: &[CanonicalMessage]) -> Option<usize> {
    // A request may end with injected context. It doesn't prove the model has
    // seen the last tool output or moved on from the last answer.
    messages.iter().rposition(|message| {
        message.parts.iter().any(|part| {
            if part.scope != PartScope::Conversation {
                return false;
            }
            match (&message.role, part.provenance, &part.payload) {
                (MessageRole::User, PartProvenance::User, _) => true,
                (MessageRole::Assistant, PartProvenance::Model, ContentPart::ToolCall { .. }) => {
                    true
                }
                (MessageRole::Assistant, PartProvenance::Model, ContentPart::Text { text }) => {
                    !text.trim().is_empty()
                }
                _ => false,
            }
        })
    })
}

#[cfg(test)]
fn scan_for_archive(messages: &[CanonicalMessage]) -> Vec<Block> {
    settled(messages, &HashSet::new())
}

/// Manual compaction can preserve the settled tail without making it prunable.
pub(super) fn settled(messages: &[CanonicalMessage], unbound: &HashSet<String>) -> Vec<Block> {
    collect(messages, messages.len(), unbound)
}

/// Only newly completed, self-contained exchanges receive a meter. In
/// particular, later retirement of a terminal must not change its old prefix.
pub(super) fn completed_tail(messages: &[CanonicalMessage]) -> bool {
    let tools = messages
        .iter()
        .rev()
        .take_while(|m| m.role == MessageRole::Tool)
        .count();
    let end = messages.len() - tools;
    let calls = messages[..end]
        .iter()
        .rev()
        .take_while(|m| has_calls(m))
        .count();
    tools != 0 && calls != 0 && project(&messages[end - calls..], false, |_| {}).is_some()
}

fn has_calls(message: &CanonicalMessage) -> bool {
    message.role == MessageRole::Assistant
        && message
            .parts
            .iter()
            .any(|part| matches!(part.payload, ContentPart::ToolCall { .. }))
}

// An adapter may split a single model response into a private prelude and
// a visible item. Only the immediately adjacent, model-only prelude follows
// its owner. No checkpoints, context, user data or standalone index entries.
pub(super) fn prelude(message: &CanonicalMessage) -> bool {
    message.role == MessageRole::Assistant
        && message.tool_call_id.is_none()
        && !message.parts.is_empty()
        && !protected(&message.metadata)
        && message.parts.iter().all(|part| {
            part.scope == PartScope::Conversation
                && part.provenance == PartProvenance::Model
                && matches!(
                    part.payload,
                    ContentPart::Reasoning { .. } | ContentPart::ReasoningSummary { .. }
                )
        })
}

/// A removed block starts with an assistant and ends with a complete result
/// or text. Joining its neighbours must not form a larger parallel exchange,
/// attach a reasoning prelude to a different owner or change singleton checks.
pub(super) fn safe_join(messages: &[CanonicalMessage], at: usize) -> bool {
    !at.checked_sub(1)
        .and_then(|i| messages.get(i))
        .is_some_and(|m| has_calls(m) || prelude(m))
        && !messages
            .get(at)
            .is_some_and(|m| m.role == MessageRole::Tool)
}

/// A page may end inside the prelude, parallel launches or result drain.
pub(super) fn continues(previous: &CanonicalMessage, next: &CanonicalMessage) -> bool {
    (prelude(previous) && next.role == MessageRole::Assistant)
        || (has_calls(previous) && has_calls(next))
        || (next.role == MessageRole::Tool
            && (has_calls(previous) || previous.role == MessageRole::Tool))
}

pub(super) fn standalone(message: &CanonicalMessage) -> bool {
    !prelude(message) && !has_calls(message) && message.role != MessageRole::Tool
}

pub(super) fn counts(messages: &[CanonicalMessage]) -> HashMap<&str, usize> {
    // Count even protected messages. A reused ID or a second output elsewhere
    // makes removal ambiguous.
    let mut counts = HashMap::<&str, usize>::new();
    for part in messages.iter().flat_map(|m| &m.parts) {
        let id = match &part.payload {
            ContentPart::ToolCall { call } => &call.id,
            ContentPart::ToolResult { result } => &result.call_id,
            _ => continue,
        };
        *counts.entry(id).or_default() += 1;
    }

    counts
}

fn collect(
    messages: &[CanonicalMessage],
    boundary: usize,
    unbound: &HashSet<String>,
) -> Vec<Block> {
    let counts = counts(messages);
    let pairs = exchanges(messages, &counts);
    let completed = completed(&messages[..boundary], &pairs);
    // A batch with one running process used to pin all its siblings forever.
    // Relax the live guard only if *every* result is individually accounted
    // for. Permission, agent and control batches never take this shortcut.
    let verified: HashSet<_> = pairs
        .iter()
        .filter(|p| {
            matches!(p.call.name.as_str(), "exec_command" | "write_stdin")
                && (completed.contains(&p.end)
                    || (p.result.metadata["exited"] == true
                        && p.result.metadata["session_id"].is_null()))
        })
        .map(|p| p.end)
        .collect();
    let mut blocks = Vec::new();
    let mut occurrences = Occurrences::default();
    let mut cursor = 0;
    while cursor < boundary {
        let start = cursor;
        cursor += 1;
        if messages[start].role != MessageRole::Assistant || messages[start].parts.is_empty() {
            continue;
        }
        // Responses emits one assistant item per call. Other adapters bundle
        // several in one message. Workflow drains all the results afterwards.
        if has_calls(&messages[start]) {
            while cursor < messages.len() && has_calls(&messages[cursor]) {
                cursor += 1;
            }
            while cursor < messages.len() && messages[cursor].role == MessageRole::Tool {
                cursor += 1;
            }
        }
        if cursor > boundary {
            break;
        }
        let range = start..cursor;
        let group = &messages[range.clone()];
        if group.iter().flat_map(|m| &m.parts).any(|part| {
            matches!(&part.payload, ContentPart::ToolCall { call } if counts.get(call.id.as_str()) != Some(&2))
        }) {
            continue;
        }
        // Message, part and call IDs are transport identities. Hash framed
        // visible fields instead, without cloning long transcripts per scan.
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let closed = if group.len() == 2 {
            completed.contains(&(start + 1))
        } else {
            range.clone().any(|i| completed.contains(&i))
                && range
                    .clone()
                    .filter(|&i| messages[i].role == MessageRole::Tool)
                    .all(|i| verified.contains(&i))
        };
        let detached = if closed || unbound.is_empty() {
            None
        } else {
            completed::detached(group, &counts, unbound)
        };
        let retired = closed || detached.is_some();
        if let Some(id) = detached {
            hash.update(b"detached-v1");
            hash.update(id.as_bytes());
        } else if closed {
            // Late eligibility must not renumber any previously indexed
            // block with the same visible output (including reused handles).
            hash.update(b"retired-v1");
            for part in group.iter().flat_map(|m| &m.parts) {
                if let ContentPart::ToolResult { result } = &part.payload
                    && let Some(generation) = result.metadata["exec_generation"].as_str()
                {
                    hash.update(generation.as_bytes());
                }
            }
        }
        let mut bytes = if detached.is_some() {
            UNAVAILABLE.len()
        } else {
            0
        };
        let mut preview = String::new();
        let Some(label) = project(group, retired, |field| {
            if preview.is_empty() && !field.starts_with('[') {
                let line = field.lines().next().unwrap_or("").trim();
                preview.push_str(&line[..line.floor_char_boundary(120.min(line.len()))]);
            }
            hash.update(&(field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
            bytes += field.len() + 1;
        }) else {
            continue;
        };
        let key: [u8; 32] = hash.finish().as_ref().try_into().expect("SHA256");
        let id = occurrences.next(key);
        // The range can grow; the visible digest, archive, and occurrence
        // order must not. Existing selections keep their original IDs.
        let mut range = range;
        while range.start > 0 && prelude(&messages[range.start - 1]) {
            range.start -= 1;
        }
        blocks.push(Block {
            id,
            key,
            range,
            retired,
            unbound: detached.is_some(),
            label,
            preview,
            bytes,
        });
    }
    blocks
}

const UNAVAILABLE: &str = "[terminal unavailable; command outcome unknown]\n";

pub(super) fn write_archive(
    block: &Block,
    messages: &[CanonicalMessage],
    mut out: impl std::io::Write,
) -> std::io::Result<()> {
    let unavailable = || std::io::Error::other("unavailable context block");
    let group = messages.get(block.range.clone()).ok_or_else(unavailable)?;
    if block.unbound {
        out.write_all(UNAVAILABLE.as_bytes())?;
    }
    let mut written = Ok(());
    project(group, block.retired, |field| {
        if written.is_ok() {
            written = out
                .write_all(field.as_bytes())
                .and_then(|_| out.write_all(b"\n"));
        }
    })
    .ok_or_else(unavailable)?;
    written?;
    out.flush()
}

#[cfg(test)]
fn archive(block: &Block, messages: &[CanonicalMessage]) -> String {
    let mut bytes = Vec::new();
    write_archive(block, messages, &mut bytes).unwrap();
    String::from_utf8(bytes).unwrap()
}

fn project(
    group: &[CanonicalMessage],
    completed: bool,
    mut emit: impl FnMut(&str),
) -> Option<String> {
    let mut pending = HashMap::new();
    let mut tools = 0;
    let mut label = "assistant";
    let mut visible = false;
    for message in group {
        let assistant = message.role == MessageRole::Assistant;
        if message.parts.is_empty()
            || protected(&message.metadata)
            || (!assistant && message.role != MessageRole::Tool)
            || (assistant && message.tool_call_id.is_some())
        {
            return None;
        }
        let mut returned = false;
        for part in &message.parts {
            if part.scope != PartScope::Conversation {
                return None;
            }
            match (assistant, part.provenance, &part.payload) {
                (true, PartProvenance::Model, ContentPart::Text { text }) => {
                    if !text.trim().is_empty() {
                        visible = true;
                        emit("[assistant]");
                        emit(text);
                    }
                }
                (true, PartProvenance::Model, ContentPart::ToolCall { call }) => {
                    let (name, subject) = match call.name.as_str() {
                        "spawn_agent" if completed => {
                            ("spawn_agent", call.args["task_name"].as_str())
                        }
                        "wait_agent" if completed => ("wait_agent", None),
                        _ => tool(call)?,
                    };
                    tools += 1;
                    if call.id.is_empty()
                        || pending.insert(call.id.as_str(), (tools, name)).is_some()
                    {
                        return None;
                    }
                    label = name;
                    emit(&format!("[{tools} {name}]"));
                    if let Some(value) = subject {
                        emit(value);
                    }
                }
                (false, PartProvenance::Tool, ContentPart::ToolResult { result }) => {
                    let (index, name) = pending.remove(result.call_id.as_str())?;
                    if message
                        .tool_call_id
                        .as_ref()
                        .is_some_and(|id| id != &result.call_id)
                        || (!completed
                            && (protected(&result.metadata)
                                || !result.metadata["session_id"].is_null()
                                || (name == "write_stdin" && result.metadata["exited"] != true)
                                || (name == "shell"
                                    && result.output.lines().take(2).any(|line| {
                                        line.starts_with("Process running with session ID ")
                                    }))))
                    {
                        return None;
                    }
                    returned = true;
                    emit(&format!(
                        "[{index} {name} {}]",
                        if result.ok { "result" } else { "error" }
                    ));
                    result_text(result, &mut emit);
                }
                (_, PartProvenance::Tool, ContentPart::Patch { patch }) => {
                    emit("[patch]");
                    emit(&patch.content);
                }
                // Some adapters attach these to an otherwise visible message.
                // Never render them or make a reasoning-only item a candidate.
                (
                    true,
                    PartProvenance::Model,
                    ContentPart::Reasoning { .. }
                    | ContentPart::ReasoningSummary { .. }
                    | ContentPart::Citation { .. },
                ) => {}
                // Retain opaque provider checkpoints, request injections,
                // runtime messages and unknown future payloads.
                _ => return None,
            }
        }
        if !assistant && !returned {
            return None;
        }
    }
    if !pending.is_empty() || (tools == 0 && !visible) {
        return None;
    }
    Some(if tools > 1 {
        format!("{tools} tools")
    } else {
        label.into()
    })
}

fn protected(value: &Value) -> bool {
    value["exited"] == false || protected_flags(value)
}

fn protected_flags(value: &Value) -> bool {
    ["secret", "is_secret", "background", "running", "pending"]
        .iter()
        .any(|key| value[*key] == true)
        || matches!(
            value["status"].as_str(),
            Some("running" | "pending" | "in_progress" | "queued")
        )
}

// Only known, visible argument fields have a display representation. In
// particular never serialize raw_arguments, stdin, provider data or metadata.
fn tool(call: &ToolCall) -> Option<(&'static str, Option<&str>)> {
    let args = &call.args;
    if protected(args) || args.get("questions").is_some() {
        return None;
    }
    let name = call.name.rsplit('.').next()?;
    let (kind, fields): (_, &[&str]) = match name {
        "request_user_input"
        | "AskUserQuestion"
        | "ask_user_question"
        | "request_permissions"
        | "update_plan"
        | "task"
        | "subagent"
        | "spawn_agent"
        | "list_agents"
        | "wait_agent"
        | "interrupt_agent"
        | "send_message"
        | "followup_task" => return None,
        // A poll can carry the final stdout. Require an explicit exit receipt
        // on its result and never copy the typed characters into the archive.
        "write_stdin" => ("write_stdin", &[]),
        "bash" | "shell" | "shell_command" | "exec_command" => ("shell", &["cmd", "command"]),
        "code_mode" => ("code_mode", &["code"]),
        "web_fetch" => ("web_fetch", &[]),
        "apply_patch" => ("patch", &["patch", "input"]),
        "grep" | "grep_files" | "search" | "find_files" | "web_search" => {
            ("search", &["pattern", "query"])
        }
        "read_file" | "list_dir" | "edit_file" | "write_file" => ("file", &["path"]),
        _ => ("tool", &[]),
    };
    Some((kind, fields.iter().find_map(|field| args[*field].as_str())))
}

fn result_text(result: &ToolResult, emit: &mut impl FnMut(&str)) {
    if let Some(error) = result.error.as_deref().filter(|s| !s.is_empty()) {
        emit(error);
    }
    if !result.output.is_empty() {
        emit(&result.output);
    } else if result.error.as_deref().is_none_or(str::is_empty) {
        for content in &result.content {
            match content {
                ToolContent::Text { text } => emit(text),
                ToolContent::Json { value } if public_json(value) => emit(&value.to_string()),
                _ => {}
            }
        }
    }
}

fn public_json(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().all(public_json),
        Value::Object(map) => map.iter().all(|(key, value)| {
            !matches!(
                key.as_str(),
                "secret"
                    | "is_secret"
                    | "metadata"
                    | "reasoning"
                    | "signature"
                    | "data"
                    | "binary"
                    | "image"
            ) && public_json(value)
        }),
        _ => true,
    }
}

#[cfg(test)]
mod tests;
