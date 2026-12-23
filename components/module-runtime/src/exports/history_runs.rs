//! Wire-only references to runs of v1 stubs. The bound sequence contains no
//! bodies. The sender can split a run around an insertion but cannot choose
//! a source offset, skip an entry or expand the same entry twice.
use anyhow::{Result, ensure};
use proteus_contracts::{
    contracts::HISTORY_REF_KEY,
    model_standard::{CanonicalMessage as Row, MessageRole},
};

const MIN_REFS: usize = 32;
const MAX_REFS: usize = 32_768;

fn stub(row: &Row) -> bool {
    row.metadata.history_ref_digest().is_some()
        && row.parts.is_empty()
        && matches!(row.role, MessageRole::Assistant | MessageRole::Tool)
}

// One bounded slot per export. In addition to the row count, cap the
// variable-size names and call IDs retained by an idle hook process.
pub(super) fn eligible(rows: &[Row]) -> bool {
    if rows.len() < MIN_REFS {
        return false;
    }
    let mut count = 0;
    let mut remaining = 4 * 1024 * 1024usize;
    for row in rows.iter().filter(|r| r.metadata.is_history_ref()) {
        if !stub(row) {
            return false;
        }
        count += 1;
        let bytes = row.name.as_ref().map_or(0, |s| s.len())
            + row.tool_call_id.as_ref().map_or(0, |s| s.as_str().len());
        if count > MAX_REFS || bytes > remaining {
            return false;
        }
        remaining -= bytes;
    }
    count >= MIN_REFS
}

fn marker(first: &Row, count: usize) -> Row {
    let mut row = first.clone();
    row.metadata = serde_json::json!({(HISTORY_REF_KEY): {
        "run_v1": count, "first": first.metadata[HISTORY_REF_KEY]
    }})
    .into();
    row
}

pub(super) fn packed(rows: &[Row]) -> Option<Vec<Row>> {
    if !eligible(rows) {
        return None;
    }
    let refs = rows.iter().filter(|r| stub(r)).count();

    // The pinned SDK skips checkpoint_input below 16 rows. Preserve at
    // least that many by limiting how many references we collapse. Count
    // references only, so request inserts cannot change the opening split.
    const CHECKPOINT_ROWS: usize = 16;
    let mut budget = refs - CHECKPOINT_ROWS;
    let mut result = Vec::with_capacity(rows.len() - budget);
    let mut rest = rows;
    while let Some(first) = rest.first() {
        if budget == 0 {
            result.extend_from_slice(rest);
            break;
        }
        if !stub(first) {
            result.push(first.clone());
            rest = &rest[1..];
            continue;
        }
        let count = rest.iter().take(budget + 1).take_while(|r| stub(r)).count();
        budget -= count - 1;
        if count == 1 {
            result.push(first.clone());
        } else {
            result.push(marker(first, count));
        }
        rest = &rest[count..];
    }
    (result.len() + MIN_REFS / 2 <= rows.len()).then_some(result)
}

pub(super) fn has_runs(rows: &[Row]) -> bool {
    rows.iter().any(|r| {
        r.metadata.is_history_ref()
            && r.metadata.history_ref_digest().is_none()
            && r.metadata[HISTORY_REF_KEY].get("run_v1").is_some()
    })
}

pub(super) fn expanded(rows: &[Row], opening: &[Row]) -> Result<Vec<Row>> {
    let mut source = opening.iter().filter(|r| stub(r));
    let mut result = Vec::with_capacity(rows.len() + opening.len().min(MAX_REFS));
    let mut used = 0;
    for row in rows {
        if !row.metadata.is_history_ref() {
            result.push(row.clone());
            continue;
        }
        let first = source
            .next()
            .ok_or_else(|| anyhow::anyhow!("unknown history run"))?;
        if row == first {
            used += 1;
            result.push(first.clone());
            continue;
        }
        let count = row.metadata[HISTORY_REF_KEY]["run_v1"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (2..=MAX_REFS).contains(n))
            .ok_or_else(|| anyhow::anyhow!("invalid history run length"))?;
        used += count;
        ensure!(
            used <= MAX_REFS && *row == marker(first, count),
            "invalid history run anchor"
        );
        result.push(first.clone());
        for _ in 1..count {
            let next = source
                .next()
                .ok_or_else(|| anyhow::anyhow!("history run exceeds opening"))?;
            result.push(next.clone());
        }
    }
    ensure!(
        used <= MAX_REFS && source.next().is_none(),
        "incomplete history runs"
    );
    Ok(result)
}

// Optional wire feature. No new method or dependency on a newer SDK.
pub(super) const FEATURE: &str = "proteus.history_runs.v1";

impl super::BoundModule {
    pub(super) fn workflow_runs(&self) -> bool {
        [
            FEATURE,
            super::workflow_tail::FEATURE,
            proteus_contracts::standard_process_authority::WORKFLOW_HISTORY_REFS,
        ]
        .iter()
        .all(|required| self.binding.host_features.iter().any(|f| f == required))
    }

    pub(super) fn hook_runs(&self) -> bool {
        [
            FEATURE,
            super::HOOK_SHARED_CONTEXT_MESSAGES_FEATURE,
            proteus_contracts::contracts::HOOK_INDEXED_HISTORY_FEATURE,
        ]
        .iter()
        .all(|required| self.binding.host_features.iter().any(|f| f == required))
    }
}

use proteus_contracts::contracts::{ExecutionAttribution, HookEvent, HookInput};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct HookHistory(Mutex<Option<(ExecutionAttribution, Arc<[Row]>)>>);

impl HookHistory {
    pub(super) fn restore(&self, input: &mut HookInput) -> Result<bool> {
        let (rows, output) = match &mut input.event {
            HookEvent::BeforeContext { input, output, .. } if !output.changed => {
                (&mut input.messages, Some(&mut output.messages))
            }
            HookEvent::BeforeModel { request, .. } => (&mut request.messages, None),
            _ => return Ok(true),
        };
        if !has_runs(rows) {
            if eligible(rows) {
                let refs = rows.iter().filter(|r| stub(r)).cloned().collect::<Vec<_>>();
                *self.0.lock().unwrap() = Some((input.attribution, refs.into()));
            }
            return Ok(true);
        }
        let Some((_, source)) = self
            .0
            .lock()
            .unwrap()
            .clone()
            .filter(|(key, _)| *key == input.attribution)
        else {
            return Ok(false);
        };
        let full = expanded(rows, &source)?;
        if let Some(out) = output {
            ensure!(rows == out, "mismatched preparation runs");
            out.clone_from(&full);
        }
        *rows = full;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::{ContextPreparationInput, ContextPreparationOutput},
        domain::new_execution_id,
    };

    fn invocation(rows: Vec<Row>, attribution: ExecutionAttribution) -> HookInput {
        HookInput {
            event: HookEvent::BeforeContext {
                output: ContextPreparationOutput::unchanged(rows.clone()),
                input: ContextPreparationInput::new(rows, None),
                model_capabilities: None,
                target: None,
            },
            attribution,
            cwd: "/synthetic".into(),
            conversation: None,
        }
    }

    #[test]
    fn packed_opening_stays_reusable_with_large_visible_rows_and_insertions() {
        use proteus_contracts::contracts::WorkflowCheckpointPrefix;
        let mut opening: Vec<_> = (0..96)
            .map(|i| {
                let mut row = Row::new(MessageRole::Assistant, vec![]);
                row.metadata = serde_json::json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
                row
            })
            .collect();
        let mut visible = Row::text(MessageRole::User, "q".repeat(128 * 1024));
        visible.metadata = serde_json::json!({"score": -0.0}).into();
        opening.push(visible);
        let short = packed(&opening).unwrap();
        assert!(short.len() >= 16 && short.len() < 32);
        assert_eq!(expanded(&short, &opening).unwrap(), opening);
        let prefix = WorkflowCheckpointPrefix::of(&short).unwrap();
        let mut rows = opening.clone();
        rows.insert(0, Row::text(MessageRole::Developer, "context"));
        rows.push(Row::text(MessageRole::Assistant, "tail"));
        assert!(prefix.matches(&packed(&rows).unwrap()[1..]));
        rows[opening.len()].metadata["score"] = serde_json::json!(0.0);
        assert!(!prefix.matches(&packed(&rows).unwrap()[1..]));
    }

    #[test]
    fn cache_miss_before_invoke_and_replacement_never_reuse_another_turn() {
        let history = HookHistory::default();
        let a = ExecutionAttribution::detached(new_execution_id());
        let b = ExecutionAttribution::detached(new_execution_id());
        let mut opening: Vec<_> = (0..64)
            .map(|i| {
                let mut row = Row::new(MessageRole::Assistant, vec![]);
                row.metadata = serde_json::json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
                row
            })
            .collect();
        opening.insert(32, Row::text(MessageRole::User, "visible"));
        let wire = packed(&opening).unwrap();
        let mut compact = invocation(wire.clone(), a);
        assert!(!history.restore(&mut compact).unwrap());
        assert!(
            history
                .restore(&mut invocation(opening.clone(), a))
                .unwrap()
        );
        assert_eq!(history.0.lock().unwrap().as_ref().unwrap().1.len(), 64);
        assert!(!history.restore(&mut invocation(wire.clone(), b)).unwrap());
        assert!(history.restore(&mut compact).unwrap());
        let HookEvent::BeforeContext { input, output, .. } = compact.event else {
            panic!()
        };
        assert_eq!(input.messages, opening);
        assert_eq!(output.messages, opening);
        let mut mismatch = invocation(wire.clone(), a);
        if let HookEvent::BeforeContext { output, .. } = &mut mismatch.event {
            output.messages.clear();
        }
        assert!(history.restore(&mut mismatch).is_err());
        assert!(history.restore(&mut invocation(opening, b)).unwrap());
        assert!(!history.restore(&mut invocation(wire, a)).unwrap());
    }
}
