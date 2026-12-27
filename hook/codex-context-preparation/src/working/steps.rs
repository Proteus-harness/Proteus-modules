//! Request-only usage markers at complete tool boundaries.
use super::*;
use proteus_contracts::contracts::MAX_MODEL_STEPS as MAX_STEPS;
use proteus_contracts::domain::MessageId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Reading {
    pub(super) input: u32,
    pub(super) cached: Option<u32>,
}

pub(super) type Readings = BTreeMap<MessageId, Reading>;

impl Reading {
    fn valid(self) -> bool {
        self.input > 0 && self.cached.is_none_or(|n| n <= self.input)
    }

    pub(super) fn high_cache(self) -> bool {
        self.cached
            .is_some_and(|n| u64::from(n) * 10 >= u64::from(self.input) * 9)
    }

    fn read(input: &Value, cached: &Value) -> Option<Self> {
        let reading = Self {
            input: u32::deserialize(input).ok()?,
            cached: Option::<u32>::deserialize(cached).ok()?,
        };
        reading.valid().then_some(reading)
    }

    // Look up just the final assistant item before the entire result drain.
    // Validate the original group, not neighbours joined by an exclusion.
    fn journal(usage: &Value, messages: &[CanonicalMessage]) -> Option<Self> {
        let owner = messages
            .iter()
            .rev()
            .find(|m| m.role != MessageRole::Tool)?;
        let mut buf = MessageId::encode_buffer();
        let key: &str = owner.id.hyphenated().encode_lower(&mut buf);
        let entry = usage
            .get(key)?
            .as_object()
            .filter(|entry| entry.len() == 2)?;
        let reading = Self::read(entry.get("input")?, entry.get("cached")?)?;
        blocks::completed_tail(messages).then_some(reading)
    }

    pub(super) fn current(
        request: &CanonicalModelRequest,
        journal: Option<&Value>,
    ) -> Option<(MessageId, Self)> {
        let id = request.messages.last()?.id;
        if let Some(usage) = journal {
            return Self::journal(usage, &request.messages).map(|r| (id, r));
        }
        let usage = request.metadata.get("previous_model_usage")?;
        if MessageId::deserialize(&usage["resultId"]).ok()? != id
            || !blocks::completed_tail(&request.messages)
        {
            return None;
        }
        Self::read(&usage["inputTokens"], &usage["cachedInputTokens"]).map(|r| (id, r))
    }

    fn marker(self, window: Option<u32>) -> (CanonicalMessage, usize) {
        let cached = self.cached.map_or_else(String::new, |n| {
            let hit = f64::from(n) * 100. / f64::from(self.input);
            format!(", cached={n} ({hit:.1}%)")
        });
        // Compare historical input with the same current limit as the header.
        // Never use the changing live projection to rewrite earlier meters.
        let input = self.input;
        let text = match window.filter(|&limit| limit > 0) {
            Some(limit) => {
                let used = f64::from(input) * 100. / f64::from(limit);
                format!("Previous input={input}/{limit} ({used:.1}%){cached}.")
            }
            None => format!("Previous input={input} tokens{cached}."),
        };
        let len = text.len();
        let marker = CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Context {
                chunk: ContextChunk::new("OCM", text),
            }],
        );
        (marker, len)
    }
}

pub(super) fn annotate(
    rows: &mut Vec<CanonicalMessage>,
    original: &[CanonicalMessage],
    store: &Store,
    boundary: usize,
    window: Option<u32>,
    current: Option<(MessageId, Reading)>,
    journal: Option<&Value>,
) -> (usize, usize, usize) {
    // Presence, even empty, is authoritative. Visible rows are an ordered
    // subsequence, so finding all original boundaries needs one cursor.
    if let Some(usage) = journal {
        let size = usage.as_object().map_or(0, |map| map.len());
        let mut source = original.iter().enumerate();
        return insert(rows, boundary, size, window, |id| {
            let (i, _) = source.find(|(_, m)| m.id == id)?;
            match original.get(i + 1) {
                None => current.map(|(_, reading)| reading),
                Some(next) if next.role == MessageRole::Tool => None,
                Some(_) => Reading::journal(usage, &original[..=i]),
            }
        });
    }

    // Legacy hosts only send the latest result. Keep the first hint on retry.
    let mut readings = store.readings();
    let old_len = readings.len();
    if let Some((id, reading)) = current {
        readings.entry(id).or_insert(reading);
    }
    let changed = readings.len() != old_len;
    let mut retained = Readings::new();
    let (shifted, count, bytes) = insert(rows, boundary, readings.len(), window, |id| {
        let reading = *readings.get(&id).filter(|r| r.valid())?;
        retained.insert(id, reading);
        Some(reading)
    });
    // Exclusion is reversible. An explicit restore should put back exactly
    // the same receipt, not just the call/result pair. Prefer visible rows,
    // then recent hidden receipts within the same cap. References preserve
    // the result ID and role; never load a body or retain a removed row.
    let limit = readings.len().min(MAX_STEPS);
    if count < limit && !store.memory.exclude.is_empty() {
        for row in original.iter().rev() {
            if row.role == MessageRole::Tool
                && let Some(reading) = readings.get(&row.id).filter(|r| r.valid())
            {
                retained.insert(row.id, *reading);
                if retained.len() == limit {
                    break;
                }
            }
        }
    }
    if changed || retained.len() != old_len {
        store.save_readings(&retained);
    }
    (shifted, count, bytes)
}

fn insert(
    rows: &mut Vec<CanonicalMessage>,
    boundary: usize,
    size: usize,
    window: Option<u32>,
    mut reading_at: impl FnMut(MessageId) -> Option<Reading>,
) -> (usize, usize, usize) {
    if size == 0 {
        return (boundary, 0, 0);
    }
    let mut placements = Vec::new();
    let mut movements = 0usize;
    let mut shifted = boundary;
    for (i, message) in rows.iter().enumerate() {
        if message.role == MessageRole::Tool
            && !rows
                .get(i + 1)
                .is_some_and(|next| next.role == MessageRole::Tool)
            && let Some(reading) = reading_at(message.id)
        {
            let at = i + 1;
            placements.push((at, reading));
            movements = movements.saturating_add(rows.len() - at);
            shifted += usize::from(i < boundary);
            if placements.len() == MAX_STEPS {
                break;
            }
        }
    }
    let count = placements.len();
    if count == 0 {
        return (boundary, 0, 0);
    }
    let mut bytes = 0;
    let mut marker = |reading: Reading| {
        let (marker, len) = reading.marker(window);
        bytes += len;
        marker
    };
    // Retain the existing history buffer for sparse placements. Bound the
    // aggregate shift cost, not just the count: dense or scattered insertions
    // should move every original row once rather than repeatedly shifting it.
    if movements <= rows.len() {
        rows.reserve_exact(count);
        for (shift, (at, reading)) in placements.into_iter().enumerate() {
            rows.insert(at + shift, marker(reading));
        }
    } else {
        let mut output = Vec::with_capacity(rows.len() + count);
        let mut original = std::mem::take(rows).into_iter();
        let mut previous = 0;
        for (at, reading) in placements {
            output.extend(original.by_ref().take(at - previous));
            output.push(marker(reading));
            previous = at;
        }
        output.extend(original);
        *rows = output;
    }
    (shifted, count, bytes)
}

#[cfg(test)]
#[path = "steps_tests.rs"]
mod tests;
