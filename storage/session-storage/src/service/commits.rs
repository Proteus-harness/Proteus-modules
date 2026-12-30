use super::*;
use crate::io::{MAX_PAYLOAD_BYTES, compact_json_len};
use proteus_contracts::{domain::RecordId, storage::journal::HistoryMutated};

fn clean_history_payload(change: &HistoryMutated) -> bool {
    // The remaining fields carry only scalar revisions and the mutation kind.
    // Reports and bindings can contain independent user JSON. Keep them on
    // the full redaction path even when every history row is clean.
    let HistoryMutated {
        previous_revision: _,
        new_revision: _,
        mutation,
        messages,
        compaction,
        tool_results,
    } = change;
    use proteus_contracts::storage::journal::HistoryMutationKind;
    match mutation {
        HistoryMutationKind::Append
        | HistoryMutationKind::Replace
        | HistoryMutationKind::Checkpoint
        | HistoryMutationKind::CheckpointSuffix { prefix_len: _ }
        | HistoryMutationKind::CheckpointRebase { prefix_len: _ } => {}
    }
    compaction.is_none()
        && tool_results.is_empty()
        // The newest row can invalidate an otherwise clean prefix. Check it
        // first so the normal fallback does not walk a long prefix twice.
        && messages.split_last().is_none_or(|(last, prefix)| {
            last.can_share_for_redaction()
                && prefix.iter().all(|message| message.can_share_for_redaction())
        })
}

fn canonicalize_entry(entry: JournalEntry, maximum: usize) -> Result<(JournalEntry, bool)> {
    // The SDK proof checks the mutable message envelope as well as its parts.
    // On proven-clean history, compact JSON length is invariant to object key
    // order. Count the typed payload directly, without copying it into a Value.
    if let JournalEntry::HistoryMutated(change) = &entry
        && clean_history_payload(change)
    {
        ensure!(
            compact_json_len(change)? <= maximum,
            "journal payload exceeds maximum"
        );
        return Ok((entry, true));
    }
    let kind = entry.kind();
    let mut payload = entry.payload_value()?;
    let changed = proteus_session_semantics::redact_sensitive_values(&mut payload);
    ensure!(
        compact_json_len(&payload)? <= maximum,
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

#[cfg(test)]
mod canonicalization_tests {
    use super::*;
    use proteus_contracts::{
        contracts::WorkflowToolResultBinding,
        domain::{HistoryCompactionReport, ToolCall, ToolContent, ToolResult},
        model_standard::{CanonicalMessage, ContentPart, MessageRole},
        storage::journal::HistoryMutationKind,
    };
    use serde_json::json;

    fn change(messages: Vec<CanonicalMessage>) -> HistoryMutated {
        HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Append,
            messages,
            compaction: None,
            tool_results: Vec::new(),
        }
    }

    #[test]
    fn clean_history_keeps_exact_compact_budget_and_original_payload() {
        let message = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("call".into(), "résumé \\ \n 🦀 \0").with_content(vec![
                    ToolContent::Json {
                        value: json!({"units":[-0.0, 1e-100, null, "\r\t\"я"]}),
                    },
                ]),
            }],
        )
        .with_metadata(json!({"before_meta":[-7, true]}));
        for mutation in [
            HistoryMutationKind::Append,
            HistoryMutationKind::Replace,
            HistoryMutationKind::CheckpointSuffix { prefix_len: 9 },
        ] {
            let mut delta = change(vec![message.clone()]);
            delta.mutation = mutation;
            assert!(clean_history_payload(&delta));
            let entry = JournalEntry::HistoryMutated(delta);
            let size = compact_json_len(&entry.payload_value().unwrap()).unwrap();
            assert_eq!(
                canonicalize_entry(entry.clone(), size).unwrap(),
                (entry.clone(), true)
            );
            assert_eq!(
                canonicalize_entry(entry, size - 1).unwrap_err().to_string(),
                "journal payload exceeds maximum",
            );
        }
    }

    #[test]
    fn nontrivial_history_envelopes_keep_the_full_redaction_boundary() {
        let row = || CanonicalMessage::text(MessageRole::User, "user");
        let mut message = change(vec![row().with_metadata(json!({
            "items":[{"sEt-CoOkIe":"fixture"}],
            "request":{"tools":[{"input_schema":{"password":"fixture"}}]},
        }))]);
        let mut binding = change(vec![row()]);
        binding
            .tool_results
            .push(WorkflowToolResultBinding::new(ToolCall::new(
                "call",
                "tool",
                json!({"items":[{"api-key":42}]}),
            )));
        let mut compaction = change(vec![row()]);
        let mut report = HistoryCompactionReport::unchanged(1, None);
        report.metadata = json!({"Authorization":{"bytes":"fixture"}});
        compaction.compaction = Some(report);
        let opaque = change(vec![CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Opaque {
                format: "fixture.thinking".into(),
                data: json!({"nested":[{"aCcEsS-tOkEn":"fixture"}]}),
            }],
        )]);
        // The mutable envelope and non-row payloads cannot borrow a clean proof.
        for delta in [message.clone(), binding, compaction, opaque] {
            assert!(!clean_history_payload(&delta));
            let entry = JournalEntry::HistoryMutated(delta);
            let mut expected = entry.payload_value().unwrap();
            assert!(proteus_session_semantics::redact_sensitive_values(
                &mut expected
            ));
            let size = compact_json_len(&expected).unwrap();
            let (accepted, unchanged) = canonicalize_entry(entry.clone(), size).unwrap();
            assert!(!unchanged);
            assert_eq!(accepted.payload_value().unwrap(), expected);
            assert!(canonicalize_entry(entry, size - 1).is_err());
        }
        // Changing only a previously dirty row's envelope requires a new check.
        message.messages[0].metadata = Default::default();
        assert!(clean_history_payload(&message));
    }

    #[cfg(unix)]
    #[test]
    fn malformed_unsupported_payload_keeps_its_serialization_error() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let delta = change(vec![CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::FileRef {
                path: OsString::from_vec(vec![0xff]).into(),
                content: None,
            }],
        )]);
        assert!(!clean_history_payload(&delta));
        let entry = JournalEntry::HistoryMutated(delta);
        let error = entry.payload_value().unwrap_err().to_string();
        assert_eq!(canonicalize_entry(entry, 0).unwrap_err().to_string(), error,); // malformed content is rejected before its byte budget, as before
    }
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
        let (entry, unchanged) = canonicalize_entry(record.entry, MAX_PAYLOAD_BYTES)?;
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
        let revision = fold.revision();
        #[cfg(all(unix, feature = "nano-standby"))]
        if matches!(
            record.entry,
            JournalEntry::ModelRequestRecorded(_) | JournalEntry::ModelRequestSummaryRecorded(_)
        ) {
            self.park_waiting_writer(&commit.lease);
        }
        Ok((
            SessionStorageResponse::Committed {
                ack: commit_ack(revision, record),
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
