//! Append-only usage receipts at complete tool boundaries, not in the
//! instructions, tool payloads, durable conversation, or working memory.
use super::*;
use proteus_contracts::domain::MessageId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Reading {
    pub(super) input: u32,
    cached: Option<u32>,
}

pub(super) type Readings = BTreeMap<MessageId, Reading>;
const MAX_STEPS: usize = 16_384;

impl Reading {
    fn valid(self) -> bool {
        self.input > 0 && self.cached.is_none_or(|n| n <= self.input)
    }

    pub(super) fn high_cache(self) -> bool {
        self.cached
            .is_some_and(|n| u64::from(n) * 10 >= u64::from(self.input) * 9)
    }

    pub(super) fn current(request: &CanonicalModelRequest) -> Option<(MessageId, Self)> {
        let usage = request.metadata.get("previous_model_usage")?;
        let id = request.messages.last()?.id;
        if MessageId::deserialize(&usage["resultId"]).ok()? != id
            || !blocks::completed_tail(&request.messages)
        {
            return None;
        }
        let reading = Self {
            input: u32::deserialize(&usage["inputTokens"]).ok()?,
            cached: Option::<u32>::deserialize(&usage["cachedInputTokens"]).ok()?,
        };
        reading.valid().then_some((id, reading))
    }

    fn marker(self) -> (CanonicalMessage, usize) {
        let cached = self
            .cached
            .map_or_else(String::new, |n| format!(", cached={n}"));
        let text = format!("Previous input={} tokens{cached}.", self.input);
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

/// The latest result is deliberately not selectable yet. Re-apply stored
/// numbers by the result's identity, never by position, command, or call ID.
/// A retry must reproduce the same prefix even if its usage hint differs.
pub(super) fn annotate(
    rows: &mut Vec<CanonicalMessage>,
    original: &[CanonicalMessage],
    store: &Store,
    boundary: usize,
    current: Option<(MessageId, Reading)>,
) -> (usize, usize, usize) {
    let mut readings = store.readings();
    let old_len = readings.len();
    if let Some((id, reading)) = current {
        readings.entry(id).or_insert(reading);
    }
    if readings.is_empty() {
        return (boundary, 0, 0);
    }
    let changed = readings.len() != old_len;
    let mut visible = Readings::new();
    let mut shifted = boundary;
    let mut bytes = 0;
    let mut output = Vec::with_capacity(rows.len() + readings.len().min(rows.len()));
    let mut messages = std::mem::take(rows).into_iter().enumerate().peekable();
    while let Some((i, message)) = messages.next() {
        let id = message.id;
        let result = message.role == MessageRole::Tool;
        output.push(message);
        if result
            && visible.len() < MAX_STEPS
            && !messages
                .peek()
                .is_some_and(|(_, next)| next.role == MessageRole::Tool)
            && let Some(reading) = readings.get(&id).filter(|r| r.valid())
        {
            visible.insert(id, *reading);
            let (marker, len) = reading.marker();
            bytes += len;
            output.push(marker);
            shifted += usize::from(i < boundary);
        }
    }
    *rows = output;
    let count = visible.len();
    let mut retained = visible;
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
