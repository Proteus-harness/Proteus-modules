//! Bounded, request-only reminders. Never echo commands or result content,
//! change the model's selection, or turn a heuristic into a tool denial.
use super::*;
use proteus_contracts::model_standard::{PartProvenance, PartScope};

use proteus_contracts::domain::{MessageId, ModelRef};

// A measurement is about the *previous* request. Rebase only when that
// request is still a prefix; a prune, checkpoint or switch invalidates it.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Previous {
    model: Option<ModelRef>,
    revision: u64,
    window_tokens: Option<u32>,
    target_tokens: u32,
    estimated_input_tokens: u32,
    visible_count: usize,
    last_message_id: Option<MessageId>,
    warning_band: u32,
    target_band: u32,
}

pub(super) struct Advice {
    pub notice: Option<String>,
    pub window_band: u32,
    pub target_band: u32,
}

pub(super) fn removable_bytes(blocks: &[Block], excluded: &[String]) -> usize {
    let excluded: HashSet<_> = excluded.iter().collect();
    blocks
        .iter()
        .filter(|b| !excluded.contains(&b.id))
        .fold(0usize, |total, b| total.saturating_add(b.bytes))
}

impl Previous {
    pub fn baseline(
        &self,
        request: &CanonicalModelRequest,
        messages: &[CanonicalMessage],
        revision: u64,
        reading: Option<(MessageId, steps::Reading)>,
    ) -> Option<(u32, u32)> {
        let (_, reading) = reading?;
        if self.model.as_ref() != Some(&request.model)
            || self.revision != revision
            || self.estimated_input_tokens == 0
            || self.window_tokens != request.limits.max_input_tokens
            || self.visible_count == 0
            || self.visible_count >= messages.len()
            || Some(messages[self.visible_count - 1].id) != self.last_message_id
        {
            return None;
        }
        Some((reading.input, self.estimated_input_tokens))
    }

    /// Separate high-water marks: a soft reminder must not suppress 80/85/90%
    /// safety warnings. Keep a wide working range so a prune pays for its cache miss.
    pub fn budget(
        &self,
        window: Option<u32>,
        target: u32,
        projected: u32,
        approx: u32,
        selectable_tokens: u32,
    ) -> Advice {
        let window_band = match window {
            Some(n) if n > 0 && approx >= n - n / 5 => match u64::from(approx) * 100 / u64::from(n)
            {
                90.. => 3,
                85.. => 2,
                _ => 1,
            },
            _ => 0,
        };
        let step = (target / 5).max(1);
        let target_band = if selectable_tokens >= step {
            projected.saturating_sub(target) / step
        } else {
            0
        };
        let same_window = window == self.window_tokens;
        let prev_window = if same_window && window_band > 0 {
            self.warning_band
        } else {
            0
        };
        let prev_target = if same_window && self.target_tokens == target && target_band > 0 {
            self.target_band
        } else {
            0
        };
        let notice = if window_band > prev_window {
            Some("Context at least 80% full. Save progress and pending work; exclude settled blocks in one batch if useful.".to_owned())
        } else if target_band > prev_target {
            // The protected prefix alone can exceed the nominal target. A
            // second edit just to chase that target can break cache reuse again.
            let goal = target
                .saturating_sub(step)
                .max(projected.saturating_sub(selectable_tokens));
            Some(format!(
                "Working budget: ~{projected} input tokens. If useful, save progress and prune settled blocks in one batch toward ~{goal}. Preserve the cached prefix and recent evidence. Do not rewrite notes or prune again just to reach a target."
            ))
        } else {
            None
        };
        Advice {
            notice,
            window_band: prev_window.max(window_band),
            target_band: prev_target.max(target_band),
        }
    }
}

// Keep just the equality and classification facts for an omitted singleton.
// Hash JSON by Value's Eq/Hash semantics, not by its object iteration order.
#[derive(Clone, Copy)]
pub(super) struct Probe {
    signature: [u8; 32],
    check: bool,
}

pub(super) fn probe(a: &CanonicalMessage, b: &CanonicalMessage) -> Option<Probe> {
    use std::hash::{Hash, Hasher};
    let ([x], [y]) = (a.parts.as_slice(), b.parts.as_slice()) else {
        return None;
    };
    let (ContentPart::ToolCall { call }, ContentPart::ToolResult { result }) =
        (&x.payload, &y.payload)
    else {
        return None;
    };
    if a.role != MessageRole::Assistant
        || b.role != MessageRole::Tool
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
        return None;
    }
    let cmd = call.args["cmd"]
        .as_str()
        .or_else(|| call.args["command"].as_str())?;
    if cmd.contains("PROTEUS_MEMORY") {
        return None;
    }
    struct Signature(ring::digest::Context);
    impl Hasher for Signature {
        fn write(&mut self, bytes: &[u8]) {
            self.0.update(bytes);
        }
        fn finish(&self) -> u64 {
            u64::from_be_bytes(self.0.clone().finish().as_ref()[..8].try_into().unwrap())
        }
    }
    let mut signature = Signature(ring::digest::Context::new(&ring::digest::SHA256));
    (&call.name, &call.args).hash(&mut signature);
    Some(Probe {
        signature: signature.0.finish().as_ref().try_into().unwrap(),
        check: cmd.contains("PROTEUS_CONTEXT")
            && (cmd.contains("meter.json") || cmd.contains("index.jsonl")),
    })
}

#[cfg(test)]
pub(super) fn repetition(messages: &[CanonicalMessage]) -> Option<&'static str> {
    repetition_with(messages, |_| None)
}

/// Only look at singleton, settled calls in the current user turn. Three
/// consecutive probes (even as part of different compound commands) or the
/// same call three times are a cue to reconsider, not proof of a loop.
pub(super) fn repetition_with(
    messages: &[CanonicalMessage],
    indexed: impl Fn(usize) -> Option<Probe>,
) -> Option<&'static str> {
    let mut latest = None;
    let mut identical = 0;
    let mut probes = 0;
    let mut seen = 0;
    for (i, pair) in messages.windows(2).enumerate().rev().take(32) {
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
        let Some(current) = indexed(i + 1).or_else(|| probe(a, b)) else {
            break;
        };
        let first = *latest.get_or_insert(current.signature);
        if identical == seen && first == current.signature {
            identical += 1;
        }
        if probes == seen && current.check {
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
