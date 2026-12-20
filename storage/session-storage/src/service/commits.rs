use super::*;
use crate::io::{MAX_PAYLOAD_BYTES, compact_json_len};
use proteus_contracts::domain::RecordId;

fn canonicalize_entry(entry: JournalEntry) -> Result<(JournalEntry, bool)> {
    let kind = entry.kind();
    let mut payload = entry.payload_value()?;
    let changed = proteus_session_semantics::redact_sensitive_values(&mut payload);
    ensure!(
        compact_json_len(&payload)? <= MAX_PAYLOAD_BYTES,
        "journal payload exceeds maximum"
    );
    if !changed
        && matches!(
            entry,
            JournalEntry::HistoryMutated(_)
                | JournalEntry::ModelRequestRecorded(_)
                | JournalEntry::HookInvoked(_)
        )
    {
        return Ok((entry, true));
    }
    Ok((JournalEntry::from_kind_and_payload(kind, payload)?, false))
}

// Acknowledgements for fresh and replayed commits both name the accepted row.
fn commit_ack(revision: StorageRevision, record: JournalRecord) -> StorageCommitAck {
    StorageCommitAck {
        operation_id: record.record_id,
        revision,
        record,
    }
}

impl StorageService {
    /// Encode after releasing the writer lock. The compact response can drop
    /// the original large entry before returning freed pages to the allocator.
    pub fn with_commit_reply<T>(
        &self,
        request: SessionStorageRequest,
        encode: impl FnOnce(SessionStorageResponse, bool) -> Result<T>,
    ) -> Result<T> {
        let _release = ReleaseEvicted;
        let (response, unchanged) = self.execute_commit(request)?;
        encode(response, unchanged)
    }

    /// True only when the fresh durable row owns the submitted entry without
    /// any transformation. A replay must compare its original bytes separately.
    pub fn commit_with_identity(
        &self,
        request: SessionStorageRequest,
    ) -> Result<(SessionStorageResponse, bool)> {
        let _release = ReleaseEvicted;
        self.execute_commit(request)
    }

    fn execute_commit(
        &self,
        request: SessionStorageRequest,
    ) -> Result<(SessionStorageResponse, bool)> {
        request.validate()?;
        let SessionStorageRequest::Commit { commit } = request else {
            bail!("expected a storage commit")
        };
        self.lock_state()?.commit(commit)
    }
}

impl State {
    pub(super) fn commit(
        &mut self,
        commit: StorageCommit,
    ) -> Result<(SessionStorageResponse, bool)> {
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
        let (entry, unchanged) = canonicalize_entry(record.entry)?;
        record.entry = entry;
        // This call owns the State borrow through append. Validate the lease
        // once, but still recheck the on-disk locator after a possible recovery.
        let session = &commit.lease.session;
        let writer = leased_writer(&mut self.writers, &commit.lease)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        let unchanged = if let WriterSource::Conversation(source) = &writer.backend {
            !attachments::bind_image_paths(source.root(), &mut record.entry)? && unchanged
        } else {
            unchanged
        };
        let fold = writer.recovered_fold(session, self.kind, &mut self.suspended)?;
        let actual = fold.revision();
        if actual != commit.expected || fold.validation.contains_record_id(&record.record_id) {
            #[cfg(all(unix, feature = "private-conversation"))]
            let legacy = matches!(writer.backend, WriterSource::Journal { .. });
            if let Some((before, ack)) =
                self.inspect_commit(session, commit.operation_id, &|| false)?
            {
                ensure!(
                    before == commit.expected,
                    "operation retry changed its original expected revision"
                );
                #[cfg(all(unix, feature = "private-conversation"))]
                if legacy && ack.record.entry != record.entry {
                    attachments::legacy_retry_paths(&checked_path(session)?, &mut record.entry)?;
                }
                ensure!(
                    ack.record.entry == record.entry
                        && ack.record.timestamp_ms == commit.timestamp_ms
                        && ack.record.execution_id == commit.attribution.execution_id
                        && ack.record.thread_id == commit.attribution.thread_id
                        && ack.record.turn_id == commit.attribution.turn_id,
                    "storage operation id conflicts with earlier content"
                );
                return Ok((SessionStorageResponse::Committed { ack }, false));
            }
            bail!(
                "storage revision conflict: expected {:?}, actual {:?}",
                commit.expected,
                actual
            );
        }
        let dir = checked_path(session)?;
        let fold = writer.fold.as_mut().expect("writer initialized");
        if let Err(error) = writer.backend.commit(&dir, self.kind, &record, fold) {
            // Replay the durable prefix before the next operation.
            writer.fold = None;
            return Err(error);
        }
        fold.evict_history();
        Ok((
            SessionStorageResponse::Committed {
                ack: commit_ack(fold.revision(), record),
            },
            unchanged,
        ))
    }
    pub(super) fn inspect_commit(
        &self,
        session: &SessionLocator,
        id: RecordId,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<(StorageRevision, StorageCommitAck)>> {
        let dir = checked_path(session)?;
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
                *found = Some((before, commit_ack(fold.revision(), record.into_record())));
            } else {
                fold.apply_validated_owned(session.session_id, record)?;
            }
            Ok(())
        };
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(&dir)? {
            let mut found = None;
            conversation::replay_fold(&owner, session.session_id, cancelled, |fold, record| {
                apply(fold, &mut found, record.into())
            })?;
            checked_path(session)?;
            return Ok(found);
        }
        let (fold, mut found, recover_history) = match self.kind {
            BackendKind::Sqlite => Sqlite::replay_commit(
                &dir,
                session.session_id,
                |(fold, found, recover): &mut (Fold, _, bool), record, at_end| {
                    if at_end
                        && record.record_id == id
                        && let Some((envelope, 0)) = fold.terminal_history_envelope(&record, false)
                    {
                        ensure!(!cancelled(), "storage read canceled");
                        let before = fold.revision();
                        fold.apply_validated_owned(session.session_id, record)?;
                        *recover = true;
                        *found = Some((before, commit_ack(fold.revision(), envelope)));
                        Ok(())
                    } else {
                        apply(fold, found, record.into())
                    }
                },
            )?,
            BackendKind::Jsonl => {
                let (_, (fold, found)) = Jsonl::replay_snapshot_with(
                    &dir,
                    session.session_id,
                    None,
                    |_| (Fold::default(), None),
                    |(fold, found), record, _, _| apply(fold, found, record),
                )?;
                (fold, found, false)
            }
        };
        ensure!(!cancelled(), "storage read canceled");
        // Empty Replace is legal, even before a nonempty suffix. Only
        // recover explicitly staged messages from a successful pinned fold.
        if recover_history && let Some((_, ack)) = &mut found {
            fold.restore_terminal_history(&mut ack.record, 0);
        }
        Ok(found)
    }
}

impl WriterSource {
    fn commit(
        &mut self,
        dir: &Path,
        kind: BackendKind,
        record: &JournalRecord,
        fold: &mut Fold,
    ) -> Result<()> {
        match self {
            #[cfg(all(unix, feature = "private-conversation"))]
            Self::Conversation(source) => {
                fold.apply(record.session_id, record)?;
                source.append(record, fold)
            }
            Self::Journal { journal, head } => {
                // Keep a head only if it covered the old source and the append succeeds.
                let previous = head.take().filter(|head| head.matches_source(dir, kind));
                fold.apply(record.session_id, record)?;
                let append = journal.append(dir, record, Some(fold))?;
                *head = previous.and_then(|mut head| {
                    head.advance(dir, kind, append)?;
                    Some(head)
                });
                Ok(())
            }
        }
    }
}
