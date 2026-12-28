//! Snapshot-local display records captured during the complete semantic fold.
use crate::io::Limited;
use anyhow::{Result, ensure};
use proteus_contracts::{
    contracts::{
        WorkflowToolResultBinding,
        session_storage::{
            SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES, SESSION_STORAGE_MAX_RECORD_BYTES,
            SESSION_STORAGE_PAGE_BYTE_BUDGET, StorageResumeState, StorageRevision,
        },
    },
    domain::{HistoryCompactionReport, ThreadId, TurnId},
    model_standard::CanonicalMessage,
    storage::journal::{HistoryMutationKind, JournalEntry, JournalRecord},
};
use serde::Serialize;
use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Seek, SeekFrom, Write},
};

/// A full history mutation ends a backwards tail scan; an append does not.
pub(crate) fn tail_history_is_baseline(entry: &JournalEntry) -> Option<bool> {
    let JournalEntry::HistoryMutated(change) = entry else {
        return None;
    };
    Some(change.mutation.is_full_history())
}

pub(crate) const MAX_STAGING_BYTES: u64 = 512 * 1024 * 1024;
// One (last visible sequence, next line offset) per 64 KiB or more.
// The shared staging budget bounds the complete index payload at 128 KiB.
const DISPLAY_SEEK_STRIDE: u64 = 64 * 1024;
// Keep at most one small scratch buffer per request, not per open snapshot.
const MAX_REUSABLE_LINE_CAPACITY: usize = 8 * 1024;
// Crossing the baseline limit would stage every subsequent full checkpoint
// in this turn and quickly exhaust the entire display budget.
const MAX_CHECKPOINT_BASELINE_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) struct DisplayWriter {
    writer: Limited<BufWriter<File>>,
    budget: u64,
    append_records: u64,
    last_staged_seq: u64,
    seek_points: Vec<(u64, u64)>,
    checkpoint: Option<CheckpointBaseline>,
    // These are capacity hints from bytes successfully staged, not an index
    // of record identities or trusted read sizes.
    large_lines: Vec<(u64, usize)>,
}

const LARGE_JSONL_STAGE_MIN_SOURCE_BYTES: u64 = 1024 * 1024;
const LARGE_JSONL_STAGE_BUFFER_BYTES: usize = 64 * 1024;

struct CheckpointBaseline {
    owner: (TurnId, ThreadId),
    messages: Vec<CanonicalMessage>,
    staged_bytes: u64,
}

impl CheckpointBaseline {
    fn release_spare_slots(&mut self) {
        let messages = &mut self.messages;
        if messages.capacity() > 512 && messages.len() <= messages.capacity() / 4 {
            // A much shorter checkpoint can leave thousands of dead slots.
            // Keep room for ordinary appends without shrinking on every edit.
            messages.shrink_to((messages.len() * 2).max(128));
        }
    }
}

#[derive(Serialize)]
struct CheckpointSuffix<'a> {
    previous_revision: u64,
    new_revision: u64,
    mutation: HistoryMutationKind,
    messages: &'a [CanonicalMessage],
    compaction: &'a Option<HistoryCompactionReport>,
    tool_results: &'a [WorkflowToolResultBinding],
}

impl DisplayWriter {
    pub fn new(budget: u64, jsonl_extent: Option<u64>) -> Option<Self> {
        // Only a large physical JSONL source with enough remaining budget
        // uses the larger transient buffer. Other sources keep the default.
        let batch = jsonl_extent.is_some_and(|bytes| bytes >= LARGE_JSONL_STAGE_MIN_SOURCE_BYTES)
            && budget >= LARGE_JSONL_STAGE_BUFFER_BYTES as u64;
        let file = tempfile::tempfile().ok()?;
        let writer = if batch {
            BufWriter::with_capacity(LARGE_JSONL_STAGE_BUFFER_BYTES, file)
        } else {
            BufWriter::new(file)
        };
        Some(Self {
            writer: Limited {
                out: writer,
                remaining: budget,
                exceeded: "display staging exceeds byte budget",
            },
            budget,
            append_records: 0,
            last_staged_seq: 0,
            seek_points: Vec::new(),
            checkpoint: None,
            large_lines: Vec::new(),
        })
    }

    /// The strict fold has reached the pinned end. Every physical row,
    /// including hidden facts, occupies a sequence number. Only a run of
    /// Appends (or a singleton) can be discarded by finish_projection.
    pub fn discards_terminal_history(&self, record: &JournalRecord) -> bool {
        let JournalEntry::HistoryMutated(change) = &record.entry else {
            return false;
        };
        let singleton = record.session_seq == 1 && change.new_revision == 1;
        let append_only = change.mutation == HistoryMutationKind::Append
            && record.session_seq.checked_sub(1) == Some(self.append_records);
        if !singleton && !append_only {
            return false;
        }
        // Appends never elide a checkpoint prefix. Text alone is a lower
        // bound for the last line; earlier bytes include the line endings.
        let staged = self.budget - self.writer.remaining;
        let missing = (SESSION_STORAGE_PAGE_BYTE_BUDGET as u64).saturating_sub(staged);
        missing == 0
            || crate::fold::remaining_payload_bytes(&change.messages, missing as usize) == 0
    }

    pub fn push(&mut self, record: &JournalRecord, at_end: bool) -> Result<()> {
        if let Some((owner, prefix, bytes)) = self.write_record(record, at_end)?
            && let JournalEntry::HistoryMutated(change) = &record.entry
        {
            self.keep_checkpoint(owner, (&change.messages[..]).into(), prefix, bytes);
        }
        Ok(())
    }

    /// The caller must establish an exact, contiguous SQLite index and EOF.
    /// Reserve the full record plus newline so tight budgets still fail early.
    pub fn can_discard_indexed_append(&self, record: &JournalRecord) -> bool {
        let JournalEntry::HistoryMutated(change) = &record.entry else {
            return false;
        };
        self.writer.remaining > SESSION_STORAGE_MAX_RECORD_BYTES as u64
            && record.session_seq.checked_sub(1) == Some(self.append_records)
            && change.mutation == HistoryMutationKind::Append
            && crate::fold::remaining_payload_bytes(
                &change.messages,
                SESSION_STORAGE_PAGE_BYTE_BUDGET,
            ) == 0
    }

    /// Indexed SQLite and warm JSONL scans own their display rows. Preserve
    /// the eligible checkpoint directly instead of deep-cloning its messages.
    pub fn push_owned(&mut self, record: JournalRecord, at_end: bool) -> Result<()> {
        if let Some((owner, prefix, bytes)) = self.write_record(&record, at_end)?
            && let JournalEntry::HistoryMutated(change) = record.entry
        {
            self.keep_checkpoint(owner, change.messages.into(), prefix, bytes);
        }
        Ok(())
    }

    // Reconstruct an already validated Append by borrowing its still
    // resident range. This is separate from the common display serializer.
    #[cfg(all(unix, feature = "private-conversation"))]
    pub fn push_replayed_append(
        &mut self,
        record: &JournalRecord,
        messages: &[CanonicalMessage],
        at_end: bool,
    ) -> Result<bool> {
        let JournalEntry::HistoryMutated(change) = &record.entry else {
            unreachable!("deferred display row is an Append");
        };
        debug_assert_eq!(change.mutation, HistoryMutationKind::Append);
        debug_assert_eq!(record.session_seq - 1, self.append_records);
        debug_assert!(self.checkpoint.is_none());
        let before = self.writer.remaining;
        let start = self.budget - before;
        if at_end
            && crate::fold::remaining_payload_bytes(
                messages,
                (SESSION_STORAGE_PAGE_BYTE_BUDGET as u64).saturating_sub(start) as usize,
            ) == 0
        {
            return Ok(false);
        }
        let append = CheckpointSuffix {
            previous_revision: change.previous_revision,
            new_revision: change.new_revision,
            mutation: change.mutation,
            messages,
            compaction: &change.compaction,
            tool_results: &change.tool_results,
        };
        serde_json::to_writer(
            &mut self.writer,
            &crate::codec::Record::with_payload(record, append),
        )?;

        // Same byte/seek bookkeeping as write_record for a full Append.
        let record_bytes = before - self.writer.remaining;
        ensure!(
            record_bytes <= SESSION_STORAGE_MAX_RECORD_BYTES as u64,
            "display record exceeds maximum"
        );
        self.writer.write_all(b"\n")?;
        self.last_staged_seq = record.session_seq;
        let offset = self.budget - self.writer.remaining;
        if offset - self.seek_points.last().map_or(0, |point| point.1) >= DISPLAY_SEEK_STRIDE {
            self.seek_points.push((record.session_seq, offset));
        }
        self.append_records += 1;
        if record_bytes >= DISPLAY_SEEK_STRIDE {
            self.large_lines.push((start, record_bytes as usize + 1));
        }
        Ok(true)
    }

    fn write_record(
        &mut self,
        record: &JournalRecord,
        at_end: bool,
    ) -> Result<Option<((TurnId, ThreadId), usize, u64)>> {
        let checkpoint = match &record.entry {
            JournalEntry::HistoryMutated(mutation)
                if mutation.mutation == HistoryMutationKind::Checkpoint
                    && mutation.compaction.is_none() =>
            {
                record
                    .turn_id
                    .zip(record.thread_id)
                    .map(|owner| (owner, mutation))
            }
            JournalEntry::HistoryMutated(mutation)
                if mutation.mutation == HistoryMutationKind::Replace
                    || mutation.compaction.is_some() =>
            {
                self.checkpoint = None;
                None
            }
            JournalEntry::TurnOpened(_) | JournalEntry::TurnSettled(_) => {
                self.checkpoint = None;
                None
            }
            _ => None,
        };
        let before = self.writer.remaining;
        let prefix = checkpoint
            .and_then(|(owner, mutation)| {
                self.checkpoint
                    .as_ref()
                    .filter(|baseline| baseline.owner == owner)
                    .map(|baseline| {
                        baseline
                            .messages
                            .iter()
                            .zip(&mutation.messages)
                            .take_while(|(old, new)| old == new)
                            .count()
                    })
            })
            .unwrap_or(0);
        // The current suffix still needs the preceding checkpoint for its prefix.
        // Once compared, a fixed end has no later row to compare against.
        if at_end {
            self.checkpoint = None;
        }
        if let Some((_, mutation)) = checkpoint.filter(|_| prefix > 0) {
            // Both occurrences are in the same turn. The earlier record still
            // supplies display parts and first-occurrence dates for this prefix.
            let suffix = CheckpointSuffix {
                previous_revision: mutation.previous_revision,
                new_revision: mutation.new_revision,
                mutation: mutation.mutation,
                messages: &mutation.messages[prefix..],
                compaction: &mutation.compaction,
                tool_results: &mutation.tool_results,
            };
            serde_json::to_writer(
                &mut self.writer,
                &crate::codec::Record::with_payload(record, suffix),
            )?;
        } else {
            serde_json::to_writer(&mut self.writer, record)?;
        }
        let record_bytes = before - self.writer.remaining;
        ensure!(
            record_bytes <= SESSION_STORAGE_MAX_RECORD_BYTES as u64,
            "display record exceeds maximum"
        );
        self.writer.write_all(b"\n")?;
        self.last_staged_seq = record.session_seq;
        let offset = self.budget - self.writer.remaining;
        if offset - self.seek_points.last().map_or(0, |point| point.1) >= DISPLAY_SEEK_STRIDE {
            self.seek_points.push((record.session_seq, offset));
        }
        if matches!(&record.entry, JournalEntry::HistoryMutated(m) if m.mutation == HistoryMutationKind::Append)
        {
            self.append_records += 1;
        }
        // The aggregate staging budget caps the number of these hints. Keep
        // the size of a large boundary row, not a decoded look-ahead per pin.
        if record_bytes >= DISPLAY_SEEK_STRIDE {
            self.large_lines
                .push((self.budget - before, record_bytes as usize + 1));
        }
        Ok(checkpoint
            .filter(|_| !at_end)
            .map(|(owner, _)| (owner, prefix, record_bytes)))
    }

    fn keep_checkpoint(
        &mut self,
        owner: (TurnId, ThreadId),
        messages: std::borrow::Cow<'_, [CanonicalMessage]>,
        prefix: usize,
        record_bytes: u64,
    ) {
        if prefix == 0 {
            self.checkpoint = None;
            if record_bytes <= MAX_CHECKPOINT_BASELINE_BYTES {
                self.checkpoint = Some(CheckpointBaseline {
                    owner,
                    messages: messages.into_owned().into_boxed_slice().into_vec(),
                    staged_bytes: record_bytes,
                });
            }
        } else if let Some(baseline) = &mut self.checkpoint {
            if prefix == messages.len() {
                // Only existing messages survived. The new record's envelope
                // adds no retained message bytes, even if it carries tool results.
                baseline.messages.truncate(prefix);
                baseline.release_spare_slots();
                return;
            }
            // Overcount discarded tails and envelopes to bound retained payload
            // without serializing the common prefix a second time.
            let staged_bytes = baseline.staged_bytes + record_bytes;
            if staged_bytes <= MAX_CHECKPOINT_BASELINE_BYTES {
                baseline.messages.truncate(prefix);
                let capacity = baseline.messages.capacity();
                if capacity >= 1024 && messages.len() > capacity {
                    // A long baseline with a small appended suffix does not
                    // need a second history's worth of empty slots. Leave
                    // amortized room for more checkpoints in this turn.
                    let slack = (capacity / 16).clamp(256, 4096);
                    let target = messages.len().max(capacity + slack);
                    baseline.messages.reserve_exact(target - prefix);
                }
                match messages {
                    std::borrow::Cow::Borrowed(rows) => {
                        baseline.messages.extend_from_slice(&rows[prefix..])
                    }
                    std::borrow::Cow::Owned(rows) => {
                        baseline.messages.extend(rows.into_iter().skip(prefix))
                    }
                }
                baseline.release_spare_slots();
                baseline.staged_bytes = staged_bytes;
            } else {
                self.checkpoint = None;
            }
        }
    }

    /// The strict reader has reached EOF. No later row can reference this
    /// baseline, but the staged file itself still has to be finalized normally.
    pub fn finish_checkpoint_comparisons(&mut self) {
        self.checkpoint = None;
    }

    pub fn finish_projection(self, revision: StorageRevision) -> Option<DisplayRecords> {
        let bytes = self.budget - self.writer.remaining;
        // The strict fold numbers every physical record, including those omitted
        // from display. Equality therefore proves every record is a staged Append.
        let canonical_has_same_payload = self.append_records == revision.session_seq
            || (revision.session_seq == 1 && revision.history_revision == 1);
        if canonical_has_same_payload && bytes >= SESSION_STORAGE_PAGE_BYTE_BUDGET as u64 {
            // This private stage is being discarded, not published. Do not
            // write its remaining buffer just to close the temporary file.
            drop(self.writer.out.into_parts());
            return None;
        }
        let file = self.writer.out.into_inner().ok()?;
        // This private stage is complete. Small snapshots need no more read
        // buffer than their entire contents; retain normal buffering for larger ones.
        let reader = if bytes < 8 * 1024 {
            BufReader::with_capacity((bytes as usize).max(1), file)
        } else {
            BufReader::new(file)
        };
        Some(DisplayRecords {
            reader,
            bytes,
            after: None,
            pending: None,
            seek_points: self.seek_points.into_boxed_slice(),
            offset: 0,
            recent_seeks: [(0, 0); 2],
            large_lines: (!self.large_lines.is_empty()).then(|| {
                Box::new(LargeStageLines {
                    lengths: self.large_lines,
                    next: 0,
                })
            }),
            last_staged_seq: self.last_staged_seq,
        })
    }
}

#[cfg(test)]
#[test]
fn unchanged_checkpoint_can_stay_at_the_baseline_limit() {
    use proteus_contracts::{domain::*, model_standard::MessageRole};

    let owner = (new_turn_id(), new_thread_id());
    let messages = [CanonicalMessage::text(MessageRole::User, "same")];
    let mut writer = DisplayWriter::new(4096, None).unwrap();
    writer.keep_checkpoint(
        owner,
        (&messages[..]).into(),
        0,
        MAX_CHECKPOINT_BASELINE_BYTES,
    );
    writer.keep_checkpoint(owner, (&messages[..]).into(), 1, 1);
    let baseline = writer.checkpoint.as_ref().unwrap();
    assert_eq!(baseline.staged_bytes, MAX_CHECKPOINT_BASELINE_BYTES);
    assert_eq!(baseline.messages, messages);
}

#[cfg(test)]
#[test]
fn large_checkpoints_stage_the_shared_history_only_once() {
    use proteus_contracts::{
        domain::*,
        model_standard::MessageRole,
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };

    let mut writer = DisplayWriter::new(10 * 1024 * 1024, None).unwrap();
    let mut record = JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        session_id: new_session_id(),
        record_id: new_record_id(),
        session_seq: 1,
        timestamp_ms: 1,
        execution_id: Some(new_execution_id()),
        thread_id: Some(new_thread_id()),
        turn_id: Some(new_turn_id()),
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Checkpoint,
            messages: vec![CanonicalMessage::text(
                MessageRole::User,
                "x".repeat(9 * 1024 * 1024),
            )],
            compaction: None,
            tool_results: vec![],
        }),
    };
    writer.push(&record, false).unwrap();
    record.session_seq = 2;
    record.record_id = new_record_id();
    let JournalEntry::HistoryMutated(change) = &mut record.entry else {
        unreachable!()
    };
    change.previous_revision = 1;
    change.new_revision = 2;
    change
        .messages
        .push(CanonicalMessage::text(MessageRole::Assistant, "new"));
    let before = writer.writer.remaining;
    writer.push_owned(record, true).unwrap();
    assert!((1..1024).contains(&(before - writer.writer.remaining)));
}

#[cfg(test)]
#[test]
fn display_checkpoint_staging_keeps_changed_messages_and_resets_at_barriers() {
    use proteus_contracts::{
        domain::{
            ToolCall, new_execution_id, new_record_id, new_session_id, new_thread_id, new_turn_id,
        },
        model_standard::MessageRole,
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };

    let mut writer = DisplayWriter::new(192 * 1024, None).unwrap();
    let session_id = new_session_id();
    let thread = new_thread_id();
    let turn = new_turn_id();
    let unchanged = CanonicalMessage::text(MessageRole::User, "x".repeat(64 * 1024));
    let original = CanonicalMessage::text(MessageRole::User, "original");
    let replacement = CanonicalMessage::text(MessageRole::User, "replacement");
    let mut expected = Vec::new();
    let at_end = std::cell::Cell::new(false);
    let mut stage = |mutation, messages, compaction, turn_id, thread_id, prefix| {
        let session_seq = expected.len() as u64 + 1;
        let mut record = JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            session_id,
            record_id: new_record_id(),
            session_seq,
            timestamp_ms: session_seq as i64,
            execution_id: Some(new_execution_id()),
            thread_id: Some(thread_id),
            turn_id: Some(turn_id),
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: session_seq - 1,
                new_revision: session_seq,
                mutation,
                messages,
                compaction,
                tool_results: (mutation == HistoryMutationKind::Checkpoint)
                    .then(|| {
                        WorkflowToolResultBinding::new(ToolCall::new(
                            "call",
                            "tool",
                            serde_json::json!({}),
                        ))
                    })
                    .into_iter()
                    .collect(),
            }),
        };
        writer.push(&record, at_end.get()).unwrap();
        if let JournalEntry::HistoryMutated(mutation) = &mut record.entry {
            mutation.messages.drain(..prefix);
        }
        expected.push(record);
    };

    use HistoryMutationKind::{Append, Checkpoint, Replace};
    let history = || vec![unchanged.clone(), original.clone()];
    stage(Checkpoint, history(), None, turn, thread, 0);
    for _ in 0..12 {
        stage(Checkpoint, history(), None, turn, thread, 2);
    }
    // A changed message terminates the exact common prefix.
    stage(
        Checkpoint,
        vec![unchanged, replacement.clone()],
        None,
        turn,
        thread,
        1,
    );
    stage(Append, vec![replacement.clone()], None, turn, thread, 0);

    let small = || vec![replacement.clone()];
    stage(Checkpoint, small(), None, turn, thread, 0);
    stage(Replace, small(), None, turn, thread, 0);
    stage(Checkpoint, small(), None, turn, thread, 0);
    stage(
        Checkpoint,
        small(),
        Some(HistoryCompactionReport::unchanged(1, None)),
        turn,
        thread,
        0,
    );
    stage(Checkpoint, small(), None, turn, thread, 0);
    let other_turn = new_turn_id();
    stage(Checkpoint, small(), None, other_turn, thread, 0);
    let other_thread = new_thread_id();
    stage(Checkpoint, small(), None, other_turn, other_thread, 0);
    at_end.set(true);
    let mut last = small();
    last.push(CanonicalMessage::text(MessageRole::User, "terminal suffix"));
    stage(Checkpoint, last, None, other_turn, other_thread, 1);
    assert!(writer.checkpoint.is_none());

    let n = expected.len() as u64;
    let mut display = writer
        .finish_projection(StorageRevision {
            session_seq: n,
            history_revision: n,
        })
        .unwrap();
    display.reader.rewind().unwrap();
    let mut scratch = Vec::new();
    for record in expected {
        assert_eq!(
            display.next(&mut scratch, &|| false).unwrap().unwrap().0,
            record
        );
    }
    assert!(display.next(&mut scratch, &|| false).unwrap().is_none());
}

#[cfg(test)]
#[test]
fn finished_small_stages_bound_their_reader_without_losing_bytes() {
    use std::io::Read;

    let default = BufReader::new(tempfile::tempfile().unwrap()).capacity();
    for size in [0, 1, 317, 8191, 8192, 12_345] {
        let expected = vec![b'x'; size];
        let mut writer = DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap();
        writer.writer.write_all(&expected).unwrap();
        let mut stage = writer
            .finish_projection(StorageRevision::default())
            .unwrap();
        assert_eq!(stage.bytes, size as u64);
        let capacity = if size < 8192 { size.max(1) } else { default };
        assert_eq!(stage.reader.capacity(), capacity);
        stage.reader.rewind().unwrap();
        let mut actual = Vec::new();
        stage.reader.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, expected);
    }
}

#[cfg(test)]
#[test]
fn display_writer_batches_large_jsonl_and_keeps_small_default() {
    let default = BufWriter::new(tempfile::tempfile().unwrap()).capacity();
    let source = LARGE_JSONL_STAGE_MIN_SOURCE_BYTES;
    let batch_budget = LARGE_JSONL_STAGE_BUFFER_BYTES as u64;
    for (extent, budget, expected) in [
        (None, MAX_STAGING_BYTES, default),
        (Some(source - 1), MAX_STAGING_BYTES, default),
        (Some(source), batch_budget - 1, default),
        (Some(source), batch_budget, LARGE_JSONL_STAGE_BUFFER_BYTES),
        (
            Some(source + 1),
            MAX_STAGING_BYTES,
            LARGE_JSONL_STAGE_BUFFER_BYTES,
        ),
        (Some(0), 0, default),
    ] {
        let writer = DisplayWriter::new(budget, extent).unwrap();
        assert_eq!(
            writer.writer.out.capacity(),
            expected,
            "{extent:?}/{budget}"
        );
        assert_eq!(writer.writer.remaining, budget);
    }
}

#[cfg(test)]
#[test]
fn display_writer_keeps_stage_bytes_budget_and_failed_flush_fallback() {
    use proteus_contracts::{
        domain::*,
        model_standard::{CanonicalMessage, MessageRole},
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };
    let record = JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        session_id: new_session_id(),
        record_id: new_record_id(),
        session_seq: 1,
        timestamp_ms: 1,
        execution_id: None,
        thread_id: Some(new_thread_id()),
        turn_id: None,
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Append,
            messages: vec![CanonicalMessage::text(
                MessageRole::User,
                "x".repeat(24 * 1024),
            )],
            compaction: None,
            tool_results: vec![],
        }),
    };
    let revision = StorageRevision {
        session_seq: 1,
        history_revision: 1,
    };
    let mut expected_line = serde_json::to_vec(&record).unwrap();
    expected_line.push(b'\n');
    for mut writer in [
        DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap(),
        DisplayWriter::new(MAX_STAGING_BYTES, Some(LARGE_JSONL_STAGE_MIN_SOURCE_BYTES)).unwrap(),
    ] {
        writer.push(&record, false).unwrap();
        let mut stage = writer.finish_projection(revision).unwrap();
        stage.reader.rewind().unwrap();
        let mut bytes = Vec::new();
        stage.reader.read_until(b'\n', &mut bytes).unwrap();
        assert!(
            bytes == expected_line,
            "stage bytes or final rewind changed"
        );
        assert_eq!(stage.bytes, expected_line.len() as u64);
        assert!(stage.reader.fill_buf().unwrap().is_empty());
    }
    let budget = LARGE_JSONL_STAGE_BUFFER_BYTES as u64;
    for mut writer in [
        DisplayWriter::new(budget, None).unwrap(),
        DisplayWriter::new(budget, Some(LARGE_JSONL_STAGE_MIN_SOURCE_BYTES)).unwrap(),
    ] {
        for _ in 0..budget / expected_line.len() as u64 {
            writer.push(&record, false).unwrap();
        }
        assert!(writer.push(&record, false).is_err());
    }

    // Controlled local I/O failure on an ordinary file opened read-only.
    // An earlier error from push or a later error from finish_projection are both a
    // private staging failure, never a published display snapshot.
    let file = tempfile::NamedTempFile::new().unwrap();
    let cap = DisplayWriter::new(MAX_STAGING_BYTES, None)
        .unwrap()
        .writer
        .out
        .capacity();
    for capacity in [cap, LARGE_JSONL_STAGE_BUFFER_BYTES] {
        let mut failing = DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap();
        failing.writer.out = BufWriter::with_capacity(capacity, File::open(file.path()).unwrap());
        let projection = failing
            .push(&record, false)
            .ok()
            .and_then(|()| failing.finish_projection(revision));
        assert!(projection.is_none());
    }
}

#[cfg(test)]
#[test]
fn projection_finish_checks_exact_byte_boundary_and_does_not_flush_discard() {
    let limit = SESSION_STORAGE_PAGE_BYTE_BUDGET;
    for (bytes, appends, seq, rev, discarded) in [
        (limit - 1, 2, 2, 2, false),
        (limit, 2, 2, 2, true),
        (limit + 1, 2, 2, 2, true),
        (limit, 0, 1, 1, true),
        (limit, 0, 1, 0, false),
        (limit, 2, 3, 2, false),
    ] {
        let mut writer = DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap();
        writer.append_records = appends;
        let file = writer.writer.out.get_ref().try_clone().unwrap();
        writer.writer.write_all(&vec![b'x'; bytes - 1]).unwrap();
        writer.writer.write_all(b"x").unwrap();
        assert_eq!(file.metadata().unwrap().len(), (bytes - 1) as u64);
        let stage = writer.finish_projection(StorageRevision {
            session_seq: seq,
            history_revision: rev,
        });
        assert_eq!(
            stage.as_ref().map(|s| s.bytes),
            (!discarded).then_some(bytes as u64)
        );
        assert_eq!(
            file.metadata().unwrap().len(),
            (bytes - usize::from(discarded)) as u64
        );
    }
}

#[cfg(test)]
thread_local! {
    static LARGE_HINT_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct LargeStageLines {
    lengths: Vec<(u64, usize)>,
    next: usize,
}

impl LargeStageLines {
    fn seek(&mut self, offset: u64) {
        self.next = self.lengths.partition_point(|&(start, _)| start < offset);
    }

    fn next_start(&self) -> Option<(u64, usize)> {
        let hint = self.lengths.get(self.next).copied()?;
        #[cfg(test)]
        LARGE_HINT_PROBES.with(|count| count.set(count.get() + 1));
        Some(hint)
    }

    fn advance(&mut self, offset: u64) {
        // Normal playback consumes at most one indexed row at a time.
        while self.next_start().is_some_and(|(start, _)| start < offset) {
            self.next += 1;
        }
    }
}

// This wrapper only covers a record that crosses the stage buffer. Keep
// BufRead's EOF and Interrupted behavior while allowing Stop before refills.
struct CheckedStageRead<'a> {
    reader: &'a mut BufReader<File>,
    cancelled: &'a dyn Fn() -> bool,
}

impl io::Read for CheckedStageRead<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let count = available.len().min(bytes.len());
        bytes[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for CheckedStageRead<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if (self.cancelled)() {
            return Err(io::Error::other("storage read canceled"));
        }
        self.reader.fill_buf()
    }

    fn consume(&mut self, bytes: usize) {
        self.reader.consume(bytes);
    }
}

pub(crate) struct DisplayRecords {
    reader: BufReader<File>,
    pub(crate) bytes: u64,
    after: Option<u64>,
    pending: Option<(JournalRecord, usize)>,
    seek_points: Box<[(u64, u64)]>,
    offset: u64,
    // Two recently decoded boundaries suffice when moving back and forth
    // around a page. They belong only to this immutable display stage.
    recent_seeks: [(u64, u64); 2],
    last_staged_seq: u64,
    large_lines: Option<Box<LargeStageLines>>,
}

impl DisplayRecords {
    fn advance(&mut self, bytes: usize) {
        self.offset = self.offset.saturating_add(bytes as u64);
        if let Some(lines) = &mut self.large_lines {
            lines.advance(self.offset);
        }
    }

    // Offsets come from this immutable private stage, never the canonical journal.
    fn large_line_at_cursor(&self) -> Option<(u64, usize)> {
        let lines = self.large_lines.as_ref()?;
        lines
            .next_start()
            .filter(|&(start, _)| start == self.offset)
    }

    fn next(
        &mut self,
        line: &mut Vec<u8>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<(JournalRecord, usize)>> {
        fn decode(line: &[u8]) -> Result<(JournalRecord, usize)> {
            ensure!(line.ends_with(b"\n"), "incomplete display staging record");
            let bytes = line.len() - 1;
            Ok((serde_json::from_slice(line)?, bytes))
        }

        line.clear();
        // Complete records already in the private stage buffer need no copy.
        let scanned = match self.reader.fill_buf() {
            Ok([]) => return Ok(None),
            Ok(buffered) => {
                if let Some(end) = memchr::memchr(b'\n', buffered) {
                    let count = end + 1;
                    let result = decode(&buffered[..count]);
                    self.reader.consume(count);
                    self.advance(count);
                    return result.map(Some);
                }
                buffered.len()
            }
            // Keep the existing read_until retry behavior for interruptions.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => 0,
            Err(error) => return Err(error.into()),
        };
        if let Some((start, bytes)) = self.large_line_at_cursor() {
            // Skip the hint if allocation fails or the staged file is now
            // shorter. Neither condition changes the ordinary read/error path.
            if self.reader.get_ref().metadata().is_ok_and(|meta| {
                start
                    .checked_add(bytes as u64)
                    .is_some_and(|end| end <= meta.len())
            }) {
                let _ = line.try_reserve_exact(bytes);
            }
        } else if self.last_staged_seq == 1 && self.bytes <= SESSION_STORAGE_PAGE_BYTE_BUDGET as u64
        {
            // Sequence numbers start at one. This stage contains just one row,
            // so its total size already includes the delimiter we are about to read.
            let _ = line.try_reserve_exact(self.bytes as usize);
        }
        // The prefix is still buffered (the size hint only inspected metadata).
        // Copy it once and search for the delimiter only in the remaining bytes.
        line.extend_from_slice(&self.reader.buffer()[..scanned]);
        self.reader.consume(scanned);
        let read = scanned
            + CheckedStageRead {
                reader: &mut self.reader,
                cancelled,
            }
            .read_until(b'\n', line)?;
        self.advance(read);
        if read == 0 {
            return Ok(None);
        }
        ensure!(!cancelled(), "storage read canceled");
        let decoded = decode(line)?;
        if line.capacity() > MAX_REUSABLE_LINE_CAPACITY {
            // Large rows still release their temporary bytes before page assembly.
            *line = Vec::new();
        }
        Ok(Some(decoded))
    }

    pub fn page(
        &mut self,
        final_seq: u64,
        after: u64,
        limit: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<JournalRecord>, Option<u64>)> {
        ensure!(
            after <= final_seq,
            "display cursor is past the snapshot prefix"
        );
        // The immutable stage already knows its last visible row. An empty
        // tail probe must not decode skipped rows or disturb another cursor.
        if after >= self.last_staged_seq {
            ensure!(!cancelled(), "storage read canceled");
            return Ok((Vec::new(), None));
        }
        // Keep the sequential fast path, including its pending lookahead.
        // On a jump skip only complete rows from this immutable private stage.
        // Invalidate the cursor before any fallible seek or read.
        let previous = self.after.take();
        let mut observed = None;
        if previous != Some(after) {
            let end = self.seek_points.partition_point(|&(seq, _)| seq <= after);
            let mut candidate = self.seek_points[..end].last().copied().unwrap_or_default();
            for point in self.recent_seeks {
                if point.0 > candidate.0 && point.0 <= after {
                    candidate = point;
                }
            }
            let (anchor, offset) = candidate;
            if previous.is_none_or(|seq| after < seq || anchor > seq) {
                self.reader.seek(SeekFrom::Start(offset))?;
                self.offset = offset;
                self.pending = None;
                observed = Some(candidate);
                if let Some(lines) = &mut self.large_lines {
                    lines.seek(offset);
                }
            }
        }
        let mut records = Vec::new();
        let mut line = Vec::new();
        let mut bytes = 0;
        let mut finished = false;
        while records.len() < limit as usize {
            ensure!(!cancelled(), "storage read canceled");
            // A measured large row cannot fit. Leave it on the stage instead
            // of keeping it alive while the caller is idle. Length includes LF.
            if !records.is_empty()
                && self.pending.is_none()
                && let Some((_, len)) = self.large_line_at_cursor()
                && bytes + len - 1 > SESSION_STORAGE_PAGE_BYTE_BUDGET
            {
                break;
            }
            let next = match self.pending.take() {
                Some(record) => Some(record),
                None => self.next(&mut line, cancelled)?,
            };
            let Some((record, record_bytes)) = next else {
                finished = true;
                break;
            };
            if record.session_seq <= after {
                observed = Some((record.session_seq, self.offset));
                continue;
            }
            if !records.is_empty() && bytes + record_bytes > SESSION_STORAGE_PAGE_BYTE_BUDGET {
                self.pending = Some((record, record_bytes));
                break;
            }
            bytes += record_bytes;
            records.push(record);
        }
        ensure!(!cancelled(), "storage read canceled");
        if let Some(point) = observed
            && point.0 != 0
            && point != self.recent_seeks[0]
        {
            self.recent_seeks = [point, self.recent_seeks[0]];
        }
        let last = records.last().map_or(after, |record| record.session_seq);
        self.after = Some(last);
        // Trailing canonical records need not be visible. A full final
        // display page should not send its caller back for an empty page.
        let next_after_seq =
            (!finished && last < final_seq.min(self.last_staged_seq)).then_some(last);
        Ok((records, next_after_seq))
    }
}

pub(crate) fn state_fits(state: &StorageResumeState) -> bool {
    let out = crate::io::limited_writer(
        io::sink(),
        SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES,
        "display state exceeds byte budget",
    );
    serde_json::to_writer(out, state).is_ok()
}

#[cfg(test)]
fn stage_with_hidden_rows(rows: u64, text_bytes: usize) -> DisplayRecords {
    use proteus_contracts::{
        domain::*,
        model_standard::MessageRole,
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };

    let mut writer = DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap();
    let id = new_session_id();
    for n in 1..=rows {
        let record = JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_id: id,
            session_seq: 2 * n,
            timestamp_ms: 23,
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: n - 1,
                new_revision: n,
                mutation: HistoryMutationKind::Append,
                messages: vec![CanonicalMessage::text(
                    MessageRole::User,
                    "x".repeat(text_bytes),
                )],
                compaction: None,
                tool_results: vec![],
            }),
        };
        writer.push(&record, false).unwrap();
    }
    writer
        .finish_projection(StorageRevision {
            session_seq: 2 * rows + 1,
            history_revision: rows,
        })
        .unwrap()
}

#[cfg(test)]
#[test]
fn large_display_boundary_waits_on_the_stage_instead_of_pinning_a_decoded_row() {
    let mut stage = stage_with_hidden_rows(3, SESSION_STORAGE_PAGE_BYTE_BUDGET / 2);
    for (after, expected) in [(0, 2), (2, 4), (4, 6), (0, 2)] {
        let (page, _) = stage.page(7, after, 3, &|| false).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].session_seq, expected);
        assert!(stage.pending.is_none());
    }
}

#[cfg(test)]
#[test]
fn sparse_display_seeks_respect_hidden_rows_and_page_boundaries() {
    let mut stage = stage_with_hidden_rows(100, 4096);
    assert!(stage.seek_points.len() >= 5);
    assert!(stage.seek_points.len() as u64 <= stage.bytes / DISPLAY_SEEK_STRIDE);
    let anchor = stage.seek_points[3].0;
    for after in [anchor, anchor + 6, 3, anchor - 1, 191, 200, 201, 0] {
        let (page, next) = stage.page(201, after, 3, &|| false).unwrap();
        let expected: Vec<_> = (1..=100)
            .map(|n| 2 * n)
            .filter(|&seq| seq > after)
            .take(3)
            .collect();
        assert_eq!(
            page.iter().map(|row| row.session_seq).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(next, expected.last().copied().filter(|&seq| seq < 200));
    }
}

#[cfg(test)]
#[test]
fn display_revisits_reuse_two_successful_boundaries_and_ignore_cancelled_seeks() {
    let mut stage = stage_with_hidden_rows(150, 400);
    let a = 105;
    let b = 73;
    for after in [a, b, a, b] {
        let (page, next) = stage.page(301, after, 3, &|| false).unwrap();
        let expected = [after + 1, after + 3, after + 5];
        assert_eq!(
            page.iter().map(|row| row.session_seq).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(next, expected.last().copied());
    }
    let points = stage.recent_seeks;
    assert_eq!([points[0].0, points[1].0], [b - 1, a - 1]);
    assert!(stage.page(301, 18, 23, &|| true).is_err());
    assert_eq!(stage.recent_seeks, points);
    let (retry, _) = stage.page(301, a, 3, &|| false).unwrap();
    assert_eq!(retry[0].session_seq, a + 1);
}

#[cfg(test)]
#[test]
#[ignore = "manual comparison of deep page seeks on the same 50k-row stage"]
fn measure_sparse_display_seeks() {
    let mut stage = stage_with_hidden_rows(50_000, 128);
    let mut index = Box::default();
    eprintln!(
        "stage_bytes={} index_bytes={}",
        stage.bytes,
        std::mem::size_of_val(&*stage.seek_points)
    );
    for _ in 0..4 {
        for indexed in [true, false] {
            assert_eq!(
                stage.page(100_001, 0, 1, &|| false).unwrap().0[0].session_seq,
                2
            );
            let start = std::time::Instant::now();
            let (page, next) = stage.page(100_001, 99_872, 64, &|| false).unwrap();
            let elapsed = start.elapsed();
            assert_eq!(page.len(), 64);
            assert_eq!(page[0].session_seq, 99_874);
            assert_eq!(page.last().unwrap().session_seq, 100_000);
            assert_eq!(next, None);
            eprintln!("indexed={indexed} time={elapsed:?}");
            std::mem::swap(&mut index, &mut stage.seek_points);
        }
    }
}

#[cfg(test)]
#[test]
fn display_line_scratch_reuses_small_capacity_but_releases_a_large_row() {
    use proteus_contracts::{
        domain::*,
        model_standard::{CanonicalMessage, MessageRole},
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };

    let id = new_session_id();
    let mut writer = DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap();
    for (index, size) in [100, 200, 64 * 1024, 300].into_iter().enumerate() {
        writer
            .push(
                &JournalRecord {
                    schema_version: JOURNAL_SCHEMA_VERSION,
                    record_id: new_record_id(),
                    session_id: id,
                    session_seq: index as u64 + 1,
                    timestamp_ms: 23,
                    execution_id: None,
                    thread_id: Some(new_thread_id()),
                    turn_id: None,
                    entry: JournalEntry::HistoryMutated(HistoryMutated {
                        previous_revision: index as u64,
                        new_revision: index as u64 + 1,
                        mutation: HistoryMutationKind::Append,
                        messages: vec![CanonicalMessage::text(MessageRole::User, "x".repeat(size))],
                        compaction: None,
                        tool_results: vec![],
                    }),
                },
                false,
            )
            .unwrap();
    }
    let mut reader = writer
        .finish_projection(StorageRevision {
            session_seq: 4,
            history_revision: 4,
        })
        .unwrap();
    reader.reader.rewind().unwrap();
    let mut scratch = Vec::new();
    for expected in 1..=2 {
        let (record, bytes) = reader.next(&mut scratch, &|| false).unwrap().unwrap();
        assert_eq!(record.session_seq, expected);
        assert_eq!(bytes, serde_json::to_vec(&record).unwrap().len());
        assert_eq!(scratch.capacity(), 0, "complete buffered row needs no copy");
    }
    // Force each row across a read boundary to exercise the unchanged fallback.
    reader.reader = BufReader::with_capacity(64, reader.reader.into_inner());
    reader.reader.rewind().unwrap();
    // This test moves the reader manually, outside page()'s seek path. Reset
    // the byte cursor as well so row one cannot inherit row three's capacity.
    reader.offset = 0;
    if let Some(lines) = &mut reader.large_lines {
        lines.seek(0);
    }
    let mut small_capacity = None;
    for expected in 1..=4 {
        let (record, bytes) = reader.next(&mut scratch, &|| false).unwrap().unwrap();
        assert_eq!(record.session_seq, expected);
        assert_eq!(bytes, serde_json::to_vec(&record).unwrap().len());
        if expected == 3 {
            assert_eq!(scratch.capacity(), 0, "do not retain a large scratch");
        } else {
            assert_eq!(scratch.len(), bytes + 1);
            assert!(scratch.capacity() <= MAX_REUSABLE_LINE_CAPACITY);
            if expected == 1 {
                // Ensure the second test row already fits the same allocation.
                scratch.reserve(1024);
                small_capacity = Some((scratch.as_ptr(), scratch.capacity()));
            }
            if expected == 2 {
                assert_eq!(Some((scratch.as_ptr(), scratch.capacity())), small_capacity);
            }
        }
    }
    assert!(reader.next(&mut scratch, &|| false).unwrap().is_none());
}

#[cfg(test)]
#[test]
fn short_checkpoint_keeps_the_prefix_without_retaining_obsolete_message_slots() {
    use proteus_contracts::{domain::*, model_standard::MessageRole};

    let owner = (new_turn_id(), new_thread_id());
    let message = CanonicalMessage::text(MessageRole::User, "checkpoint row");
    let mut writer = DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap();
    for replace_suffix in [false, true] {
        let messages = vec![message.clone(); 32_768];
        writer.keep_checkpoint(owner, messages.into(), 0, 12 * 1024 * 1024);
        assert_eq!(
            writer.checkpoint.as_ref().unwrap().messages.capacity(),
            32_768
        );
        let mut short = vec![message.clone(); 64];
        if replace_suffix {
            short.push(CanonicalMessage::text(MessageRole::User, "replacement"));
        }
        writer.keep_checkpoint(owner, (&short[..]).into(), 64, 512);
        let baseline = writer.checkpoint.as_ref().unwrap();
        assert_eq!(baseline.messages, short);
        assert_eq!(baseline.owner, owner);
        eprintln!(
            "message slots: 32768 -> {} ({} bytes per slot)",
            baseline.messages.capacity(),
            std::mem::size_of::<CanonicalMessage>()
        );
        assert!(baseline.messages.capacity() <= 256);

        // A nearby checkpoint keeps that headroom, not a shrink on every append.
        let capacity = baseline.messages.capacity();
        let prefix = short.len();
        short.push(CanonicalMessage::text(MessageRole::User, "next"));
        writer.keep_checkpoint(owner, short.clone().into(), prefix, 512);
        let baseline = writer.checkpoint.as_ref().unwrap();
        assert_eq!(baseline.messages, short);
        assert_eq!(baseline.messages.capacity(), capacity);
    }
}

#[test]
fn large_shared_display_checkpoint_does_not_double_for_an_append() {
    use proteus_contracts::{domain::*, model_standard::MessageRole};

    let owner = (new_turn_id(), new_thread_id());
    let row = CanonicalMessage::text(MessageRole::User, "baseline");
    for owned in [false, true] {
        let mut rows = vec![row.clone(); 32_768];
        let mut writer = DisplayWriter::new(MAX_STAGING_BYTES, None).unwrap();
        writer.keep_checkpoint(owner, (&rows[..]).into(), 0, 8 * 1024 * 1024);
        let mut target = 0;
        for n in 0..65 {
            let prefix = rows.len();
            rows.push(CanonicalMessage::text(
                MessageRole::Assistant,
                format!("new row {n} 🦀"),
            ));
            let input = if owned {
                std::borrow::Cow::Owned(rows.clone())
            } else {
                std::borrow::Cow::Borrowed(&rows[..])
            };
            writer.keep_checkpoint(owner, input, prefix, 512);
            let baseline = writer.checkpoint.as_ref().unwrap();
            assert_eq!(baseline.messages, rows);
            assert_eq!(baseline.staged_bytes, 8 * 1024 * 1024 + (n + 1) * 512);
            if n == 0 {
                target = baseline.messages.capacity();
                assert!((rows.len()..=32_768 + 4096).contains(&target));
            } else {
                assert_eq!(baseline.messages.capacity(), target);
            }
        }
    }
}

#[test]
fn known_empty_display_tail_does_not_move_an_existing_reader() {
    // The visible stage has rows 2, 4, 6, but its journal ends at 7.
    // These small rows create no sparse seek points.
    let mut stage = stage_with_hidden_rows(3, 32);
    assert!(stage.seek_points.is_empty());
    assert_eq!(stage.page(7, 0, 1, &|| false).unwrap().1, Some(2));
    let position = stage.reader.stream_position().unwrap();
    for after in [6, 7] {
        assert_eq!(stage.page(7, after, 8, &|| false).unwrap(), (vec![], None));
        assert_eq!(stage.reader.stream_position().unwrap(), position);
        assert_eq!(stage.after, Some(2));
    }
    let (rows, next) = stage.page(7, 2, 1, &|| false).unwrap();
    assert_eq!(rows[0].session_seq, 4);
    assert_eq!(next, Some(4));
}

#[cfg(test)]
#[test]
fn dense_short_rows_do_not_binary_search_sparse_large_display_hints() {
    const GROUPS: u64 = 512;
    const SMALL: usize = 128;
    const LARGE: usize = 64 * 1024;
    const COUNT: u64 = 16;
    const STRIDE: u64 = LARGE as u64 + SMALL as u64 * COUNT;
    let lengths = (0..GROUPS)
        .map(|group| (group * STRIDE + SMALL as u64 * COUNT, LARGE))
        .collect();
    let mut stage = DisplayRecords {
        reader: BufReader::new(tempfile::tempfile().unwrap()),
        bytes: GROUPS * STRIDE,
        after: None,
        pending: None,
        seek_points: Box::new([]),
        offset: 0,
        recent_seeks: [(0, 0); 2],
        large_lines: Some(Box::new(LargeStageLines { lengths, next: 0 })),
        last_staged_seq: GROUPS * (COUNT + 1),
    };
    LARGE_HINT_PROBES.with(|count| count.set(0));
    for group in 0..GROUPS {
        for _ in 0..COUNT {
            assert_eq!(stage.large_line_at_cursor(), None);
            stage.advance(SMALL);
        }
        assert_eq!(
            stage.large_line_at_cursor(),
            Some((group * STRIDE + SMALL as u64 * COUNT, LARGE))
        );
        stage.advance(LARGE);
    }
    let probes = LARGE_HINT_PROBES.with(std::cell::Cell::get);
    eprintln!("hint comparisons for sequential stage rows: {probes}");
    assert!(probes <= 2 * GROUPS as usize * (COUNT + 1) as usize + GROUPS as usize);
    assert_eq!(stage.large_line_at_cursor(), None);
    for group in [19, 1, 511, 0] {
        let offset = group * STRIDE + SMALL as u64 * COUNT;
        stage.offset = offset - SMALL as u64;
        stage.large_lines.as_mut().unwrap().seek(stage.offset);
        assert_eq!(stage.large_line_at_cursor(), None);
        stage.advance(SMALL);
        assert_eq!(stage.large_line_at_cursor(), Some((offset, LARGE)));
    }
}
