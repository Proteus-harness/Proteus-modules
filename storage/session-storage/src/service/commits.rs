use super::*;
use crate::io::{MAX_PAYLOAD_BYTES, compact_json_len};
use proteus_contracts::domain::RecordId;

fn canonicalize_entry(entry: JournalEntry) -> Result<JournalEntry> {
    let kind = entry.kind();
    let mut payload = entry.payload_value()?;
    drop(entry);
    proteus_session_semantics::redact_sensitive_values(&mut payload);
    ensure!(
        compact_json_len(&payload)? <= MAX_PAYLOAD_BYTES,
        "journal payload exceeds maximum"
    );
    JournalEntry::from_kind_and_payload(kind, payload).map_err(Into::into)
}

impl State {
    pub(super) fn commit(&mut self, commit: StorageCommit) -> Result<SessionStorageResponse> {
        let mut record = JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: commit.operation_id,
            session_seq: commit
                .expected
                .session_seq
                .checked_add(1)
                .context("journal sequence overflow")?,
            timestamp_ms: commit.timestamp_ms,
            session_id: commit.lease.session.session_id,
            execution_id: commit.attribution.execution_id,
            thread_id: commit.attribution.thread_id,
            turn_id: commit.attribution.turn_id,
            entry: commit.entry,
        };
        if let JournalEntry::HookInvoked(trace) = &record.entry {
            proteus_session_semantics::journal::hooks::validate_raw_trace(&record, trace)?;
        }
        record.entry = canonicalize_entry(record.entry)?;
        let fold = self.writer_fold(&commit.lease)?;
        let actual = fold.revision();
        if actual != commit.expected || fold.validation.contains_record_id(&record.record_id) {
            if let Some(ack) = self.commit_status(&commit.lease.session, commit.operation_id)? {
                let previous_history = match &ack.record.entry {
                    JournalEntry::HistoryMutated(m) => m.previous_revision,
                    _ => ack.revision.history_revision,
                };
                ensure!(
                    ack.record.session_seq == record.session_seq
                        && previous_history == commit.expected.history_revision,
                    "operation retry changed its original expected revision"
                );
                ensure!(
                    ack.record.entry == record.entry
                        && ack.record.timestamp_ms == commit.timestamp_ms
                        && ack.record.execution_id == commit.attribution.execution_id
                        && ack.record.thread_id == commit.attribution.thread_id
                        && ack.record.turn_id == commit.attribution.turn_id,
                    "storage operation id conflicts with earlier content"
                );
                return Ok(SessionStorageResponse::Committed { ack });
            }
            bail!(
                "storage revision conflict: expected {:?}, actual {:?}",
                commit.expected,
                actual
            );
        }
        let dir = self.writer_path(&commit.lease)?;
        let kind = self.kind;
        let writer = self.writer(&commit.lease)?;
        if let Some(head) = writer.head.as_ref()
            && !head.matches_source(&dir, kind)
        {
            writer.head = None;
        }
        // This state is private until ACK. On any failure discard it and replay
        // the durable prefix before the next operation, instead of cloning the
        // entire conversation for every non-history journal fact.
        let result = (|| {
            writer
                .fold
                .as_mut()
                .expect("writer initialized")
                .apply(record.session_id, &record)?;
            writer.backend.append(&dir, &record)
        })();
        match result {
            Ok(append) => {
                writer.head = writer.head.take().and_then(|mut head| {
                    head.advance(&dir, kind, append)?;
                    Some(head)
                });
            }
            Err(error) => {
                writer.fold = None;
                writer.head = None;
                return Err(error);
            }
        };
        let fold = writer.fold.as_ref().expect("writer initialized");
        Ok(SessionStorageResponse::Committed {
            ack: StorageCommitAck {
                operation_id: commit.operation_id,
                revision: fold.revision(),
                record,
            },
        })
    }
    pub(super) fn commit_status(
        &mut self,
        session: &SessionLocator,
        id: RecordId,
    ) -> Result<Option<StorageCommitAck>> {
        let dir = self.checked_path(session)?;
        let apply = |(fold, found): &mut (Fold, Option<StorageCommitAck>),
                     record: JournalRecord,
                     _|
         -> Result<()> {
            // Only the requested ACK needs to retain the decoded record.
            // Still validate the entire suffix before returning it.
            if record.record_id == id {
                fold.apply_validated(session.session_id, &record)?;
                *found = Some(StorageCommitAck {
                    operation_id: id,
                    revision: fold.revision(),
                    record,
                });
            } else {
                fold.apply_validated_owned(session.session_id, record)?;
            }
            Ok(())
        };
        if matches!(self.kind, BackendKind::Sqlite) {
            let (_, (_, found)) = Sqlite::replay_snapshot_owned(
                &dir,
                session.session_id,
                None,
                Default::default,
                apply,
            )?;
            return Ok(found);
        }

        let mut source = self.kind.backend().snapshot(&dir, session.session_id)?;
        let mut state = (Fold::default(), None);
        let mut line = Vec::new();
        while let Some(record) = source.next_with_scratch(&mut line)? {
            apply(&mut state, record, None)?;
        }
        Ok(state.1)
    }
}
