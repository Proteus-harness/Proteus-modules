//! Bounded, request-only reminders. Never echo commands or result content,
//! change the model's selection, or turn a heuristic into a tool denial.
use super::*;
use proteus_contracts::model_standard::{PartProvenance, PartScope};

// A soft budget for *selectable* material, not a guessed context window.
const BATCH: usize = 256 * 1024;

pub(super) fn removable_bytes(blocks: &[Block], excluded: &[String]) -> usize {
    let excluded: HashSet<_> = excluded.iter().collect();
    blocks
        .iter()
        .filter(|b| !excluded.contains(&b.id))
        .fold(0usize, |total, b| total.saturating_add(b.bytes))
}

/// Record the high-water mark with the existing meter. Warn on entering a
/// band, not on every request in it, or a small oscillation around a boundary.
/// Dropping back below the threshold re-arms the reminder. Missing/corrupt
/// meter data can only cause a repeat notification.
pub(super) fn budget(
    store: &Store,
    window: Option<u32>,
    tokens: u32,
    selectable: usize,
) -> (Option<&'static str>, u32) {
    let (band, message) = match window {
        Some(n) if n > 0 && tokens >= n - n / 5 => {
            let percent = u64::from(tokens) * 100 / u64::from(n);
            let band = match percent {
                90.. => 3,
                85.. => 2,
                _ => 1,
            };
            (
                band,
                "Context at least 80% full. Keep current progress and pending work in notes; exclude only settled blocks if helpful.",
            )
        }
        None if selectable >= BATCH => (
            (selectable / BATCH).min(u32::MAX as usize) as u32,
            "At least 256 KiB of selectable history. Window size unknown. If needed, save progress and prune settled blocks in one batch.",
        ),
        _ => return (None, 0),
    };
    let previous = store.last_warning_band(window);
    ((band > previous).then_some(message), previous.max(band))
}

/// Only look at singleton, settled calls in the current user turn. Three
/// consecutive probes (even as part of different compound commands) or the
/// same call three times are a cue to reconsider, not proof of a loop.
pub(super) fn repetition(messages: &[CanonicalMessage]) -> Option<&'static str> {
    let mut latest = None;
    let mut identical = 0;
    let mut probes = 0;
    let mut seen = 0;
    for pair in messages.windows(2).rev().take(32) {
        let [a, b] = pair else { unreachable!() };
        if b.role == MessageRole::User
            && b.parts.iter().any(|part| {
                part.scope == PartScope::Conversation && part.provenance == PartProvenance::User
            })
        {
            break;
        }
        if b.role != MessageRole::Tool {
            continue;
        }
        let ([x], [y]) = (a.parts.as_slice(), b.parts.as_slice()) else {
            break;
        };
        let (ContentPart::ToolCall { call }, ContentPart::ToolResult { result }) =
            (&x.payload, &y.payload)
        else {
            break;
        };
        if a.role != MessageRole::Assistant
            || x.provenance != PartProvenance::Model
            || y.provenance != PartProvenance::Tool
            || x.scope != PartScope::Conversation
            || y.scope != PartScope::Conversation
            || !matches!(call.name.as_str(), "exec_command" | "shell")
            || call.id != result.call_id
            || b.tool_call_id.as_ref().is_some_and(|id| id != &call.id)
            || !result.ok
            || result.metadata["exited"] == false
            || !result.metadata["session_id"].is_null()
        {
            break;
        }
        let Some(cmd) = call.args["cmd"]
            .as_str()
            .or_else(|| call.args["command"].as_str())
        else {
            break;
        };
        if cmd.contains("PROTEUS_MEMORY") {
            break;
        }
        let first = *latest.get_or_insert(call);
        if identical == seen && first.name == call.name && first.args == call.args {
            identical += 1;
        }
        if probes == seen
            && cmd.contains("PROTEUS_CONTEXT")
            && (cmd.contains("meter.json") || cmd.contains("index.jsonl"))
        {
            probes += 1;
        }
        seen += 1;
        if seen == 4 || (identical < seen && probes < seen) {
            break;
        }
    }
    if probes == 3 {
        Some(
            "Repeated context checks. No routine polling is needed. Use the existing measurements and continue the user's task.",
        )
    } else if identical == 3 {
        Some(
            "Same command repeated three times. If nothing relevant changed, use its result, change approach or report the blocker.",
        )
    } else {
        None
    }
}
