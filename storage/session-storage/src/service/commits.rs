use super::*;
use crate::io::{MAX_PAYLOAD_BYTES, compact_json_len};
use proteus_contracts::domain::RecordId;
use proteus_contracts::storage::journal::{HistoryMutated, HistoryMutationKind};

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
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(root) = &self.writer(&commit.lease)?.conversation_root {
            objects::bind_image_paths(root, &mut record.entry)?;
        }
        let fold = self.writer_fold(&commit.lease)?;
        let actual = fold.revision();
        if actual != commit.expected || fold.validation.contains_record_id(&record.record_id) {
            if let Some((before, ack)) =
                self.inspect_commit(&commit.lease.session, commit.operation_id, &|| false)?
            {
                ensure!(
                    before == commit.expected,
                    "operation retry changed its original expected revision"
                );
                #[cfg(all(unix, feature = "private-conversation"))]
                if ack.record.entry != record.entry
                    && self.writer(&commit.lease)?.conversation_root.is_none()
                {
                    let dir = self.writer_path(&commit.lease)?;
                    objects::legacy_retry_paths(&dir, &mut record.entry)?;
                }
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
            let fold = writer.fold.as_mut().expect("writer initialized");
            fold.apply(record.session_id, &record)?;
            writer.backend.append_validated(&dir, &record, fold)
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
    pub(super) fn inspect_commit(
        &self,
        session: &SessionLocator,
        id: RecordId,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<(StorageRevision, StorageCommitAck)>> {
        let dir = self.checked_path(session)?;
        let apply = |fold: &mut Fold,
                     found: &mut Option<(StorageRevision, StorageCommitAck)>,
                     record: JournalReadRecord|
         -> Result<()> {
            ensure!(!cancelled(), "storage read canceled");
            // Only the requested ACK needs to retain the decoded record.
            // Still validate the entire suffix before returning it.
            if record.record_id == id {
                let before = fold.revision();
                fold.apply_validated_replayed_ref(session.session_id, &record)?;
                *found = Some((
                    before,
                    StorageCommitAck {
                        operation_id: id,
                        revision: fold.revision(),
                        record: record.into_record(),
                    },
                ));
            } else {
                fold.apply_validated_replayed(session.session_id, record)?;
            }
            Ok(())
        };
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(&dir)? {
            let mut found = None;
            conversation::replay_fold(&owner, session.session_id, cancelled, |fold, record| {
                apply(fold, &mut found, record.into())
            })?;
            self.checked_path(session)?;
            return Ok(found);
        }
        let (fold, mut found, recover_history) = match self.kind {
            BackendKind::Sqlite => {
                Sqlite::replay_commit(
                    &dir,
                    session.session_id,
                    |(fold, found, recover): &mut (Fold, _, bool), record, at_end| {
                        if at_end
                            && record.record_id == id
                            && let JournalEntry::HistoryMutated(row) = &record.entry
                            && (row.mutation == HistoryMutationKind::Replace
                                || (row.mutation == HistoryMutationKind::Append
                                    && fold.validation.history().is_empty()))
                            && row.compaction.is_none()
                            && row.tool_results.is_empty()
                            && crate::snapshot::history_text_at_least(
                                &row.messages,
                                SESSION_STORAGE_PAGE_BYTE_BUDGET,
                            )
                        {
                            ensure!(!cancelled(), "storage read canceled");
                            // The validated history at EOF is exactly this row for
                            // Replace or Append to an empty conversation. Earlier
                            // rows may be non-history facts or a clear.
                            let envelope = JournalRecord {
                                entry: JournalEntry::HistoryMutated(HistoryMutated {
                                    messages: Vec::new(),
                                    compaction: None,
                                    tool_results: Vec::new(),
                                    ..*row
                                }),
                                ..record
                            };
                            let before = fold.revision();
                            fold.apply_validated_owned(session.session_id, record)?;
                            *recover = true;
                            *found = Some((
                                before,
                                StorageCommitAck {
                                    operation_id: id,
                                    revision: fold.revision(),
                                    record: envelope,
                                },
                            ));
                            Ok(())
                        } else {
                            apply(fold, found, record.into())
                        }
                    },
                )?
            }
            BackendKind::Jsonl => {
                self.kind
                    .replay_with_boundary(
                        &dir,
                        session.session_id,
                        None,
                        |(fold, found, _), record, _| apply(fold, found, record),
                    )?
                    .1
            }
        };
        ensure!(!cancelled(), "storage read canceled");
        // Empty Replace is legal, even before a nonempty suffix. Only
        // recover explicitly staged messages from a successful pinned fold.
        if recover_history
            && let Some((_, ack)) = &mut found
            && let JournalEntry::HistoryMutated(row) = &mut ack.record.entry
        {
            row.messages = fold.validation.into_history();
        }
        Ok(found)
    }
}
