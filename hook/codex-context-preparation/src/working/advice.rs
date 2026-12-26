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
    revision: Option<u64>,
    window_tokens: Option<u32>,
    target_tokens: u32,
    estimated_input_tokens: u32,
    projected_input_tokens: u32,
    estimated_growth_tokens: Option<u32>,
    soft_batch_tokens: u32,
    visible_count: usize,
    last_message_id: Option<MessageId>,
    warning_band: u32,
    target_band: u32,
}

pub(super) enum Baseline {
    Cold,
    Retry,
    Measured { input: u32, high_cache: bool },
}

pub(super) struct Advice {
    pub projected: u32,
    pub growth: Option<u32>,
    pub batch: u32,
    pub notice: Option<String>,
    pub window_band: u32,
    pub target_band: u32,
}

pub(super) fn removable_bytes(
    blocks: &[Block],
    excluded: &[String],
    plan: &excerpts::Plan,
) -> usize {
    let excluded: HashSet<_> = excluded.iter().collect();
    blocks
        .iter()
        .filter(|b| !excluded.contains(&b.id) && !plan.keep.contains(&b.range.start))
        .fold(0usize, |total, b| {
            total.saturating_add(
                b.bytes
                    .saturating_sub(plan.savings.get(&b.range.start).copied().unwrap_or(0)),
            )
        })
}

impl Previous {
    pub fn defer_review(&self, advice: &mut Advice, window: Option<u32>) {
        advice.notice = None;
        advice.target_band = if window == self.window_tokens {
            self.target_band
        } else {
            0
        };
    }

    pub fn baseline(
        &self,
        request: &CanonicalModelRequest,
        messages: &[CanonicalMessage],
        revision: u64,
        reading: Option<(MessageId, steps::Reading)>,
    ) -> Baseline {
        if self.model.as_ref() != Some(&request.model)
            || self.revision != Some(revision)
            || self.estimated_input_tokens == 0
            || self.window_tokens != request.limits.max_input_tokens
            || self.visible_count == 0
            || self.visible_count > messages.len()
            || Some(messages[self.visible_count - 1].id) != self.last_message_id
        {
            return Baseline::Cold;
        }
        let suffix = &messages[self.visible_count..];
        if suffix.is_empty() {
            return Baseline::Retry;
        }
        let Some((_, reading)) = reading else {
            return Baseline::Cold;
        };
        // A valid receipt covers the final group, not a gap of several
        // exchanges or a new user turn since the last published meter.
        let single_step = suffix[0].role == MessageRole::Assistant
            && suffix
                .iter()
                .skip_while(|m| m.role == MessageRole::Assistant)
                .all(|m| m.role == MessageRole::Tool);
        Baseline::Measured {
            input: reading.input,
            high_cache: single_step && reading.high_cache(),
        }
    }

    /// Separate high-water marks: a soft reminder must not suppress 80/85/90%
    /// safety warnings. Keep a wide working range so a prune pays for its cache miss.
    pub fn budget(
        &self,
        window: Option<u32>,
        target: u32,
        baseline: Baseline,
        approx: u32,
        selectable_tokens: u32,
    ) -> Advice {
        let step = (target / 5).max(1);
        let (projected, growth, batch) = match baseline {
            Baseline::Measured { input, high_cache } => {
                // Compare like estimates, not the provider's input with a byte
                // estimate. Cached tokens still occupy the full context window.
                let delta = approx.checked_sub(self.estimated_input_tokens);
                let slow = delta.is_some_and(|n| n > 0 && n <= step / 4);
                let projected = input.saturating_add(delta.unwrap_or(0));
                // A prefix edit can invalidate the entire cached input. At
                // high pressure require savings worth at least a quarter of
                // it, even on a fast step. Never delay a hard window alert.
                let batch = if self.target_tokens != target || !high_cache {
                    step
                } else if input >= target.saturating_mul(2) {
                    (step * 2).max(input.div_ceil(4))
                } else if slow {
                    step * 2
                } else {
                    step
                };
                (projected, delta, batch)
            }
            // No new step: neither infer another cache hit nor trigger a
            // deferred reminder simply because the receipt was consumed.
            Baseline::Retry
                if self.estimated_input_tokens == approx
                    && self.target_tokens == target
                    && self.projected_input_tokens > 0 =>
            {
                (
                    self.projected_input_tokens,
                    self.estimated_growth_tokens,
                    self.soft_batch_tokens.max(step),
                )
            }
            _ => (approx, None, step),
        };
        let safety = approx.max(projected);
        let window_band = match window {
            Some(n) if n > 0 && safety >= n - n / 5 => match u64::from(safety) * 100 / u64::from(n)
            {
                90.. => 3,
                85.. => 2,
                _ => 1,
            },
            _ => 0,
        };
        // Always store bands in base steps. A change of pace must not
        // renumber past reminders or consume a crossing that was deferred.
        let stride = batch.div_ceil(step);
        let band = if selectable_tokens >= step {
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
        let prev_target = if same_window && self.target_tokens == target && band > 0 {
            self.target_band
        } else {
            0
        };
        // A warm prefix normally buys an extra band. Do not wait for it if
        // a single edit could already reach the low end of the working range
        // (60k for a 100k target). Later reminders still need the full stride.
        let floor = projected.saturating_sub(selectable_tokens);
        let low = target.saturating_sub(step.saturating_mul(2));
        let first_with_room = prev_target == 0 && band > 0 && floor <= low;
        let due = selectable_tokens >= batch
            && (first_with_room || band.saturating_sub(prev_target) >= stride);
        let notice = if window_band > prev_window {
            let threshold = 75 + window_band * 5;
            let limit = window.expect("a warning band requires a positive window");
            let remaining = limit.saturating_sub(safety);
            Some(format!(
                "Context at least {threshold}% full (~{safety}/{limit}, ~{remaining} left; ~{selectable_tokens} selectable). Cached input still counts. Save progress and pending work; exclude settled blocks in one batch if useful."
            ))
        } else if due {
            let goal = low.max(floor);
            Some(format!(
                "Working budget: ~{projected} input, ~{selectable_tokens} selectable tokens. If work continues, review index.jsonl and prune settled blocks in one batch toward ~{goal}. Keep useful evidence and the stable prefix. Leave notes unchanged unless progress would be lost. Skip if finishing or little is settled."
            ))
        } else {
            None
        };
        Advice {
            projected,
            growth,
            batch,
            window_band: prev_window.max(window_band),
            // A safety alert already covered this band. Do not follow it
            // with a soft reminder at the same size if the cache turns cold.
            target_band: if notice.is_some() {
                prev_target.max(band)
            } else {
                prev_target
            },
            notice,
        }
    }
}

// Keep just the equality and classification facts for an omitted singleton.
// Hash JSON by Value's Eq/Hash semantics, not by its object iteration order.
#[derive(Clone, Copy, serde::Serialize, Deserialize)]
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
