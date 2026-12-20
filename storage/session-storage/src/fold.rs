//! Journal validation and projections, independent of storage and paging.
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

// Raw UTF-8 bytes provide a lower bound, not an estimate of the full JSON:
// escaping can only add bytes, and non-text fields are not counted here.
pub(crate) fn history_text_at_least(messages: &[CanonicalMessage], min_bytes: usize) -> bool {
    remaining_text_bytes(messages, min_bytes) == 0
}

pub(crate) fn remaining_text_bytes(messages: &[CanonicalMessage], mut remaining: usize) -> usize {
    for part in messages.iter().flat_map(|message| &message.parts) {
        if let ContentPart::Text { text } = &part.payload {
            remaining = remaining.saturating_sub(text.len());
            if remaining == 0 {
                break;
            }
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
    pub model_context: ModelContextProjection,
    pub usage: UsageProjection,
    pub session_seq: u64,
}

pub(crate) mod history_digest;
pub(crate) use history_digest::HistoryDigest;

impl Fold {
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
            || !history_text_at_least(&row.messages, SESSION_STORAGE_PAGE_BYTE_BUDGET)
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
            let mut messages = self.validation.into_history();
            row.messages = if start == 0 {
                messages
            } else {
                messages.split_off(start)
            };
        }
    }

    // The current compact JSON has at least 124 bytes per message (UUID,
    // shortest role, null phase, empty parts/name/call ID, one-byte metadata)
    // and 117 more per Text part (UUID, User, Trace, empty string). UTF-8
    // escaping only adds bytes. Ignore all other parts and fold fields.
    // This bound selects a writer only; the serializer still decides what fits.
    pub(crate) fn history_json_exceeds_limit(&self, limit: usize) -> bool {
        const MESSAGE_MIN: usize = 124;
        const TEXT_PART_MIN: usize = 117;
        let history = self.validation.history();
        let mut size = history.len().saturating_mul(MESSAGE_MIN);
        for part in history.iter().flat_map(|message| &message.parts) {
            if let ContentPart::Text { text } = &part.payload {
                size = size
                    .saturating_add(TEXT_PART_MIN)
                    .saturating_add(text.len());
                if size > limit {
                    return true;
                }
            }
        }
        size > limit
    }

    // SQLite stores a bare fold. Conversation prepends an owner and a
    // digest, but applies its size limit to the same JSON payload alone.
    pub(crate) fn checkpoint_json(
        &self,
        mut bytes: Vec<u8>,
        limit: usize,
    ) -> Result<Option<Vec<u8>>> {
        // The estimate only selects the writer. Let Serde confirm a refusal
        // so a future shorter encoding can still store its actual bytes.
        if self.history_json_exceeds_limit(limit)
            && !self.write_checkpoint(std::io::sink(), limit)?
        {
            return Ok(None);
        }
        let maximum = bytes.len().saturating_add(limit);
        let out = CheckpointBuffer {
            bytes: &mut bytes,
            maximum,
        };
        Ok(self.write_checkpoint(out, limit)?.then_some(bytes))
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
        self.digest = HistoryDigest::default();
        self.validation.apply_decoded_ref(id, record, &mut next)?;
        self.session_seq = record.session_seq;
        Ok(())
    }

    pub(crate) fn apply_projected<const MODEL_CONTEXT: bool, const USAGE: bool>(
        &mut self,
        id: SessionId,
        record: &JournalRecord,
    ) -> Result<()> {
        let mut next = self.next_sequence()?;
        let revision = self.validation.history_revision();
        self.validation.apply_sequenced(id, record, &mut next)?;
        // Captured results can be inserted in the middle even without a
        // HistoryMutated record. Only certified extensions preserve all rows.
        if self.validation.history_revision() != revision
            && !matches!(&record.entry, JournalEntry::HistoryMutated(m) if matches!(
                m.mutation, HistoryMutationKind::Append | HistoryMutationKind::CheckpointSuffix { .. }
            ))
        {
            self.digest = HistoryDigest::default();
        }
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
        self.digest = HistoryDigest::default();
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
