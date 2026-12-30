//! Journal validation, projections and process-local history residency.
use anyhow::Result;
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_PAGE_BYTE_BUDGET, StorageConversation, StorageResumeState, StorageRevision,
};
use proteus_contracts::domain::SessionId;
use proteus_contracts::model_standard::{CanonicalMessage, ContentPart};
use proteus_contracts::storage::journal::{
    HistoryMutationKind, JournalEntry, JournalReadRecord, JournalRecord,
};
use proteus_session_semantics::{JournalValidationState, ModelContextProjection, UsageProjection};

pub(crate) fn remaining_payload_bytes(
    messages: &[CanonicalMessage],
    mut remaining: usize,
) -> usize {
    for row in messages {
        remaining -= residency::payload_bytes_up_to(row, remaining);
        if remaining == 0 {
            break;
        }
    }
    remaining
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Fold {
    pub validation: JournalValidationState,
    // Runtime hint only. A replayed checkpoint always starts without a receipt.
    #[serde(skip)]
    pub(crate) digest: HistoryDigest,
    #[serde(skip)]
    pub(crate) residency: residency::Residency,
    // The old disposable projection predates response-to-step links. Do not
    // accept a missing index as an empty one: either generation must replay
    // the canonical journal once when crossing this checkpoint boundary.
    #[serde(rename = "model_context_v2")]
    pub model_context: ModelContextProjection,
    pub usage: UsageProjection,
    pub session_seq: u64,
}

pub(crate) mod history_digest;
#[cfg(all(unix, feature = "nano-standby"))]
mod park;
mod residency;
pub(crate) use history_digest::HistoryDigest;
#[cfg(all(unix, feature = "nano-standby"))]
pub(crate) use park::Parked;

impl Fold {
    fn history_change(record: &JournalRecord) -> Option<HistoryMutationKind> {
        match &record.entry {
            JournalEntry::HistoryMutated(change) => Some(change.mutation),
            _ => None,
        }
    }

    fn after_history_change(
        &mut self,
        previous: usize,
        mutation: Option<HistoryMutationKind>,
        replay: bool,
    ) {
        let current = self.validation.history().len();
        // Even without a HistoryMutated record a capture can insert results
        // before other pending calls. The explicit prefix survives insertion.
        let prefix = match mutation {
            Some(HistoryMutationKind::Append | HistoryMutationKind::CheckpointSuffix { .. }) => {
                previous
            }
            Some(HistoryMutationKind::CheckpointRebase { prefix_len }) => prefix_len,
            Some(HistoryMutationKind::Replace | HistoryMutationKind::Checkpoint) => 0,
            None if current == previous => return,
            None => self.validation.explicit_history_prefix_len(),
        };
        self.residency.retain_prefix(prefix);
        if prefix < previous {
            self.digest.retain_prefix(prefix);
        }
        // A legacy full checkpoint may replace the whole history on the next
        // row. Defer paging it until an incremental mutation or publication.
        if replay && !mutation.is_some_and(HistoryMutationKind::is_full_history) {
            self.page_replay();
        }
    }

    /// The owned validator retains plain terminal mutations intact. Snapshot
    /// pages can recover an appended suffix; an ACK requires the whole history.
    pub(crate) fn terminal_history_envelope(
        &self,
        record: &JournalRecord,
        allow_suffix: bool,
    ) -> Option<(JournalRecord, usize)> {
        use proteus_contracts::storage::journal::HistoryMutated;
        let JournalEntry::HistoryMutated(row) = &record.entry else {
            return None;
        };
        let start = match row.mutation {
            HistoryMutationKind::Replace => 0,
            HistoryMutationKind::Append if allow_suffix || self.validation.history().is_empty() => {
                self.validation.history().len()
            }
            _ => return None,
        };
        if row.compaction.is_some()
            || !row.tool_results.is_empty()
            || remaining_payload_bytes(&row.messages, SESSION_STORAGE_PAGE_BYTE_BUDGET) != 0
        {
            return None;
        }
        let envelope = JournalRecord {
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                messages: Vec::new(),
                compaction: None,
                tool_results: Vec::new(),
                ..*row
            }),
            ..*record
        };
        Some((envelope, start))
    }

    /// Move the admitted terminal mutation out only after validating its pinned fold.
    pub(crate) fn restore_terminal_history(self, record: &mut JournalRecord, start: usize) {
        if let JournalEntry::HistoryMutated(row) = &mut record.entry {
            row.messages = terminal_suffix(self.validation.into_history(), start);
        }
    }

    // SQLite stores a bare fold. Conversation prepends an owner and a
    // digest, but applies its size limit to the same JSON payload alone.
    pub(crate) fn checkpoint_json(
        &self,
        mut bytes: Vec<u8>,
        limit: usize,
    ) -> Result<Option<Vec<u8>>> {
        let payload = self.payload_bytes_up_to(limit);
        if payload == limit {
            return Ok(None);
        }
        // Reuse the admission count, including the unpaged tail. Growing from
        // the first string can copy the entire checkpoint for a final field.
        // Allow a little room for JSON and projections without a sizing pass
        // over cold pages. The limited writer still checks the actual bytes.
        if payload >= SESSION_STORAGE_PAGE_BYTE_BUDGET / 2 {
            bytes.reserve_exact(payload.saturating_add(payload / 16).min(limit));
        }
        let maximum = bytes.len().saturating_add(limit);
        let out = CheckpointBuffer {
            bytes: &mut bytes,
            maximum,
        };
        let fits = self.write_checkpoint(out, limit)?;
        // This temporary buffer is consumed by the backend before the
        // request exits, including when a late field exceeded the budget.
        if bytes.len() >= SESSION_STORAGE_PAGE_BYTE_BUDGET {
            crate::service::note_eviction(bytes.len());
        }
        Ok(fits.then_some(bytes))
    }

    fn write_checkpoint(&self, out: impl std::io::Write, limit: usize) -> Result<bool> {
        let out =
            crate::io::limited_writer(out, limit, "writer checkpoint exceeds its byte budget");
        match serde_json::to_writer(out, self) {
            Ok(()) => Ok(true),
            Err(error) if error.is_io() => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn apply(&mut self, id: SessionId, record: &JournalRecord) -> Result<()> {
        self.apply_projected::<true, true>(id, record)
    }

    /// Observe the validated row before its owned messages move into the fold.
    pub fn apply_replayed(
        &mut self,
        id: SessionId,
        record: JournalReadRecord,
        observe: impl FnOnce(&JournalRecord),
    ) -> Result<()> {
        self.apply_owned_projected::<true, true>(id, record, observe)
    }

    /// Validate a plain row or a row with origins without copying messages.
    pub fn apply_validated_owned(
        &mut self,
        id: SessionId,
        record: impl Into<JournalReadRecord>,
    ) -> Result<()> {
        self.apply_owned_projected::<false, false>(id, record.into(), |_| {})
    }

    pub fn apply_validated_replayed_ref(
        &mut self,
        id: SessionId,
        record: &JournalReadRecord,
    ) -> Result<()> {
        let mut next = self.next_sequence()?;
        let previous = self.validation.history().len();
        self.validation.apply_decoded_ref(id, record, &mut next)?;
        self.after_history_change(previous, Self::history_change(record), true);
        self.session_seq = record.session_seq;
        Ok(())
    }

    pub(crate) fn apply_projected<const MODEL_CONTEXT: bool, const USAGE: bool>(
        &mut self,
        id: SessionId,
        record: &JournalRecord,
    ) -> Result<()> {
        let mut next = self.next_sequence()?;
        let previous = self.validation.history().len();
        self.validation.apply_sequenced(id, record, &mut next)?;
        self.after_history_change(previous, Self::history_change(record), false);
        if MODEL_CONTEXT {
            self.model_context.apply(record);
        }
        if USAGE {
            self.usage.apply(record);
        }
        self.session_seq = record.session_seq;
        Ok(())
    }
    pub(crate) fn apply_owned_projected<const MODEL_CONTEXT: bool, const USAGE: bool>(
        &mut self,
        id: SessionId,
        record: JournalReadRecord,
        observe: impl FnOnce(&JournalRecord),
    ) -> Result<()> {
        let mut next = self.next_sequence()?;
        let previous = self.validation.history().len();
        let mutation = Self::history_change(&record);
        let sequence = record.session_seq;
        // Observe the validated row before its history messages move into the fold.
        self.validation
            .apply_decoded_for_read(id, record, &mut next, |record| {
                if MODEL_CONTEXT {
                    self.model_context.apply(record);
                }
                if USAGE {
                    self.usage.apply(record);
                }
                observe(record);
            })?;
        self.after_history_change(previous, mutation, true);
        self.session_seq = sequence;
        Ok(())
    }

    fn next_sequence(&self) -> Result<u64> {
        self.session_seq
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("journal sequence overflow"))
    }

    pub(crate) fn apply_context(&mut self, id: SessionId, record: JournalRecord) -> Result<()> {
        self.apply_owned_projected::<true, false>(id, record.into(), |_| {})
    }

    pub fn revision(&self) -> StorageRevision {
        StorageRevision {
            session_seq: self.session_seq,
            history_revision: self.validation.history_revision(),
        }
    }
    pub fn conversation(&self) -> StorageConversation {
        self.conversation_with_messages(self.validation.history().to_vec())
    }

    pub(crate) fn conversation_with_messages(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> StorageConversation {
        StorageConversation {
            messages,
            revision: self.revision(),
            model_context: self.model_context.snapshot(),
        }
    }

    pub fn resume_with_messages(
        &self,
        id: SessionId,
        messages: Vec<CanonicalMessage>,
    ) -> StorageResumeState {
        StorageResumeState {
            conversation: self.conversation_with_messages(messages),
            usage: self.usage.snapshot(id),
            last_history_turn: self.validation.last_history_turn(),
            interrupted_turns: self.validation.interrupted_turns(),
        }
    }
    pub fn into_resume(self, id: SessionId) -> StorageResumeState {
        let revision = self.revision();
        let last_history_turn = self.validation.last_history_turn();
        let interrupted_turns = self.validation.interrupted_turns();
        StorageResumeState {
            conversation: StorageConversation {
                messages: self.validation.into_history(),
                revision,
                model_context: self.model_context.into_snapshot(),
            },
            usage: self.usage.into_snapshot(id),
            last_history_turn,
            interrupted_turns,
        }
    }
}

// A large string can leave a non-power-of-two capacity just below the
// limit. A closing quote must not double it. The outer limited_writer
// has checked the whole incoming chunk against the remaining payload.
struct CheckpointBuffer<'a> {
    bytes: &'a mut Vec<u8>,
    maximum: usize,
}

impl std::io::Write for CheckpointBuffer<'_> {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        let capacity = self.bytes.capacity();
        if chunk.len() > capacity - self.bytes.len() && capacity > self.maximum / 2 {
            self.bytes.reserve_exact(self.maximum - self.bytes.len());
        }
        self.bytes.write(chunk)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.bytes.flush()
    }
}

#[cfg(test)]
#[test]
fn pre_step_checkpoints_are_cache_misses_not_empty_usage_indexes() {
    let mut value = serde_json::to_value(Fold::default()).unwrap();
    let restored: Fold = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        restored.model_context.steps_for(&[]),
        Some(Default::default())
    );
    let object = value.as_object_mut().unwrap();
    let previous = object.remove("model_context_v2").unwrap();
    object.insert("model_context".into(), previous);
    assert!(serde_json::from_value::<Fold>(value).is_err());
}

#[cfg(test)]
#[test]
fn checkpoint_limit_excludes_header_and_avoids_doubling_the_buffer() {
    let fold = Fold::default();
    let json = serde_json::to_vec(&fold).unwrap();
    for prefix in [0, 160] {
        let header = vec![42; prefix];
        let limit = json.len();
        let encoded = fold
            .checkpoint_json(header.clone(), limit)
            .unwrap()
            .unwrap();
        assert_eq!(&encoded[..prefix], header);
        assert_eq!(&encoded[prefix..], json);
        assert!(encoded.capacity() <= prefix + limit);
        assert!(fold.checkpoint_json(header, limit - 1).unwrap().is_none());
    }
}

#[cfg(test)]
#[test]
fn large_checkpoint_sizes_from_both_paged_rows_and_the_unmeasured_tail() {
    use proteus_contracts::{
        domain::{new_record_id, new_session_id, new_thread_id},
        model_standard::MessageRole,
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };
    let id = new_session_id();
    let thread_id = Some(new_thread_id());
    let append = |previous_revision, messages| JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record_id: new_record_id(),
        session_seq: previous_revision + 1,
        timestamp_ms: 17,
        session_id: id,
        execution_id: None,
        thread_id,
        turn_id: None,
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision,
            new_revision: previous_revision + 1,
            mutation: HistoryMutationKind::Append,
            messages,
            compaction: None,
            tool_results: vec![],
        }),
    };
    let row = || CanonicalMessage::text(MessageRole::Assistant, "x".repeat(256 * 1024));
    let mut fold = Fold::default();
    fold.apply(id, &append(0, (0..12).map(|_| row()).collect()))
        .unwrap();
    fold.evict_history();
    assert!(fold.validation.history()[0].parts.is_cold());
    fold.apply(id, &append(1, vec![row()])).unwrap();

    let header = vec![42; 160];
    let json = serde_json::to_vec(&fold).unwrap();
    let encoded = fold
        .checkpoint_json(header.clone(), 4 * SESSION_STORAGE_PAGE_BYTE_BUDGET)
        .unwrap()
        .unwrap();
    assert_eq!(&encoded[..header.len()], header);
    assert_eq!(&encoded[header.len()..], json);
    assert!(encoded.capacity() <= encoded.len() + encoded.len() / 16);
    assert!(fold.validation.history()[0].parts.is_cold());
    assert!(
        fold.checkpoint_json(header, json.len() - 1)
            .unwrap()
            .is_none()
    );
}

#[cfg(test)]
#[test]
fn replay_observer_only_receives_validated_rows_before_payload_moves() {
    use crate::tests::text;
    use proteus_contracts::{
        domain::{new_record_id, new_session_id, new_thread_id},
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };
    let id = new_session_id();
    let message = text("record available before moving its message");
    let record = JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record_id: new_record_id(),
        session_seq: 1,
        timestamp_ms: 17,
        session_id: id,
        execution_id: None,
        thread_id: Some(new_thread_id()),
        turn_id: None,
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Append,
            messages: vec![message.clone()],
            compaction: None,
            tool_results: vec![],
        }),
    };
    let mut fold = Fold::default();
    let mut calls = 0;
    fold.apply_replayed(id, record.clone().into(), |observed| {
        assert_eq!(observed, &record);
        calls += 1;
    })
    .unwrap();
    let history_before = fold.revision();
    let repeated = fold.apply_replayed(id, record.into(), |_| calls += 1);
    assert!(repeated.is_err());
    assert_eq!(calls, 1);
    assert_eq!(fold.revision(), history_before);
    assert_eq!(fold.validation.history(), &[message]);
}

fn terminal_suffix(mut messages: Vec<CanonicalMessage>, start: usize) -> Vec<CanonicalMessage> {
    if start == 0 {
        return messages;
    }
    let suffix = messages.len().saturating_sub(start);
    if start <= suffix && messages.capacity() <= suffix.saturating_mul(2) {
        // The page owns most of this allocation. Drop the earlier rows and
        // move the suffix in place instead of briefly allocating it twice.
        messages.drain(..start);
        messages
    } else {
        // A small suffix must not keep the old fold's large allocation alive.
        messages.split_off(start)
    }
}

#[cfg(test)]
#[test]
fn large_terminal_append_reuses_the_fold_vector_without_retaining_a_large_prefix() {
    use proteus_contracts::model_standard::MessageRole;

    let rows = || {
        (0..16_384)
            .map(|i| CanonicalMessage::text(MessageRole::Assistant, &format!("row {i}")))
            .collect::<Vec<_>>()
    };
    let messages = rows();
    let address = messages.as_ptr();
    let expected_first = messages[4096].id;
    let expected_last = messages.last().unwrap().id;
    let moved = terminal_suffix(messages, 4096);
    assert_eq!(moved.len(), 12_288);
    assert_eq!(moved[0].id, expected_first);
    assert_eq!(moved.last().unwrap().id, expected_last);
    let reused = moved.as_ptr() == address;
    eprintln!("large terminal suffix reused fold vector: {reused}");
    assert!(reused);

    let messages = rows();
    let expected_first = messages[16_380].id;
    let short = terminal_suffix(messages, 16_380);
    assert_eq!(short.len(), 4);
    assert_eq!(short[0].id, expected_first);
    assert!(
        short.capacity() <= 16,
        "tiny suffix must not retain the fold allocation"
    );
}
