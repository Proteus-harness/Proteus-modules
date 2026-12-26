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

    fn marker(self) -> (CanonicalMessage, usize) {
        let cached = self.cached.map_or_else(String::new, |n| {
            let hit = f64::from(n) * 100. / f64::from(self.input);
            format!(", cached={n} ({hit:.1}%)")
        });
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

pub(super) fn annotate(
    rows: &mut Vec<CanonicalMessage>,
    original: &[CanonicalMessage],
    store: &Store,
    boundary: usize,
    current: Option<(MessageId, Reading)>,
    journal: Option<&Value>,
) -> (usize, usize, usize) {
    // Presence, even empty, is authoritative. Visible rows are an ordered
    // subsequence, so finding all original boundaries needs one cursor.
    if let Some(usage) = journal {
        let size = usage.as_object().map_or(0, |map| map.len());
        let mut source = original.iter().enumerate();
        return insert(rows, boundary, size, |id| {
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
    let (shifted, count, bytes) = insert(rows, boundary, readings.len(), |id| {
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
    mut reading_at: impl FnMut(MessageId) -> Option<Reading>,
) -> (usize, usize, usize) {
    if size == 0 {
        return (boundary, 0, 0);
    }
    let mut count = 0;
    let mut shifted = boundary;
    let mut bytes = 0;
    let mut output = Vec::with_capacity(rows.len() + size.min(MAX_STEPS).min(rows.len()));
    let mut messages = std::mem::take(rows).into_iter().enumerate().peekable();
    while let Some((i, message)) = messages.next() {
        let id = message.id;
        let result = message.role == MessageRole::Tool;
        output.push(message);
        if result
            && count < MAX_STEPS
            && !messages
                .peek()
                .is_some_and(|(_, next)| next.role == MessageRole::Tool)
            && let Some(reading) = reading_at(id)
        {
            count += 1;
            let (marker, len) = reading.marker();
            bytes += len;
            output.push(marker);
            shifted += usize::from(i < boundary);
        }
    }
    *rows = output;
    (shifted, count, bytes)
}
