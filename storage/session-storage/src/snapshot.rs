use crate::{backend::RecordSnapshot, codec::ExternalWitness, fold::Fold};
use anyhow::{Result, ensure};
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_MAX_RECORD_BYTES, SESSION_STORAGE_PAGE_BYTE_BUDGET, StorageConversation,
    StorageHistoryPoint, StorageRevision, StorageSnapshot,
};
use proteus_contracts::domain::SessionId;
use proteus_contracts::model_standard::CanonicalMessage;
use proteus_contracts::storage::journal::{HistoryMutationKind, JournalEntry, JournalRecord};
use proteus_session_semantics::{JournalValidationState, ModelContextProjection, UsageProjection};
use std::sync::Arc;

struct Terminal {
    record: JournalRecord,
    external: Option<ExternalWitness>,
}

pub(crate) struct SnapshotState {
    pub identity: StorageSnapshot,
    pub source: Box<dyn RecordSnapshot>,
    // At most one historical boundary, derived inside the same validation
    // pass as identity. No caller-supplied descriptor or Fold is retained.
    previous_boundary: Option<(StorageRevision, String)>,
    // One successful historical comparison, not proof of full semantic replay.
    compared_boundary: Option<(StorageRevision, String)>,
    verified: bool,
    verified_version: Option<crate::backend::SourceVersion>,
    page_after: Option<u64>,
    pending: Option<PendingPageRecord>,
    pub(crate) display: Option<crate::display::DisplayRecords>,
    served_record_bytes: usize,
}
// A lone sequential reader reuses its look-ahead without another disk read.
// Once other snapshots are open, cap the encoded size retained by each
// additional reader. At most one previously lone reader can still own a large row.
const SHARED_BOUNDARY_BYTES: usize = 64 * 1024;

// Only a measured lookahead can cross page boundaries. Shared readers
// retain the size but may leave the actual row pinned on the source.
struct PendingPageRecord {
    record: Option<JournalRecord>,
    encoded_bytes: usize,
}

impl SnapshotState {
    pub fn new(
        identity: StorageSnapshot,
        source: Box<dyn RecordSnapshot>,
        verified: bool,
        previous_boundary: Option<(StorageRevision, String)>,
    ) -> Result<Self> {
        let verified_version = source.source_version()?;
        Ok(Self {
            identity,
            source,
            verified,
            previous_boundary,
            compared_boundary: None,
            verified_version,
            page_after: None,
            pending: None,
            display: None,
            served_record_bytes: 0,
        })
    }
    /// Reusing a resident semantic projection is safe only for a fully verified
    /// exact prefix. A cheap warm descriptor alone is never sufficient.
    pub fn is_verified_unchanged(&self) -> Result<bool> {
        Ok(self.verified && self.source_is_unchanged()?)
    }

    pub fn source_is_unchanged(&self) -> Result<bool> {
        Ok(self.source.source_version()? == self.verified_version)
    }
    fn recheck_version(
        &mut self,
        observed: Option<crate::backend::SourceVersion>,
        fully_verified: bool,
    ) -> Result<()> {
        self.verified = false;
        self.source.verify_fixed_prefix()?;
        let stable = self.source.source_version()? == observed;
        self.verified_version = observed;
        self.verified = fully_verified && stable;
        Ok(())
    }
    pub(crate) fn released_large_payload(&self) -> bool {
        self.served_record_bytes >= SESSION_STORAGE_PAGE_BYTE_BUDGET
            || self
                .display
                .as_ref()
                .is_some_and(|d| d.bytes >= SESSION_STORAGE_PAGE_BYTE_BUDGET as u64)
    }

    fn reset_page_cursor(&mut self) {
        self.page_after = None;
        self.pending = None;
    }
    pub fn matches_prefix(&mut self, prefix: &StorageSnapshot) -> Result<bool> {
        self.reset_page_cursor();
        if prefix.session != self.identity.session
            || prefix.revision.session_seq > self.identity.revision.session_seq
        {
            return Ok(false);
        }
        if self.verified {
            let known = if prefix.revision.session_seq == self.identity.revision.session_seq {
                Some((&self.identity.revision, &self.identity.content_sha256))
            } else {
                self.previous_boundary
                    .as_ref()
                    .filter(|(revision, _)| revision.session_seq == prefix.revision.session_seq)
                    .map(|(revision, hash)| (revision, hash))
            };
            if let Some((revision, hash)) = known
                && self.source.confirm_verified_data()?
            {
                return Ok(*revision == prefix.revision && *hash == prefix.content_sha256);
            }
        }
        if self
            .compared_boundary
            .as_ref()
            .is_some_and(|(revision, hash)| {
                *revision == prefix.revision && *hash == prefix.content_sha256
            })
            && matches!(self.source.confirm_verified_data(), Ok(true))
        {
            return Ok(true);
        }
        // If reauthentication could not prove equality, keep the original
        // replay (including its precise corruption and I/O errors).
        if self.verified
            && let Some(matches) = self.source.verified_prefix_matches(prefix)?
        {
            if matches {
                self.compared_boundary = Some((prefix.revision, prefix.content_sha256.clone()));
            }
            return Ok(matches);
        }
        let Some(hash) = self
            .source
            .prefix_fingerprint(prefix.revision.session_seq)?
        else {
            return Ok(false);
        };
        if hash != prefix.content_sha256 {
            return Ok(false);
        }
        self.source.reset()?;
        let mut state = Fold::default();
        let mut completed = None;
        let id = self.identity.session.session_id;
        let end = self.identity.revision.session_seq;
        // Validate only the requested prefix semantically, but decode the
        // whole pinned source and check its fingerprint as before.
        self.visit_rows(false, |record, _| {
            if record.session_seq <= prefix.revision.session_seq {
                state.apply_validated_owned(id, record)?;
                if state.session_seq == prefix.revision.session_seq && state.session_seq < end {
                    // The suffix still needs to be decoded and authenticated, but not
                    // projected. Keep session_seq to reject a later out-of-order row.
                    completed = Some(state.revision());
                    state.validation = JournalValidationState::default();
                }
            }
            Ok(())
        })?;
        let revision = completed.unwrap_or_else(|| state.revision());
        let matches = revision == prefix.revision;
        if matches && revision.session_seq < self.identity.revision.session_seq {
            self.compared_boundary = Some((revision, hash));
        }
        Ok(matches)
    }
    pub(crate) fn model_context_before_turn(
        &mut self,
        turn_id: proteus_contracts::domain::TurnId,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Vec<proteus_contracts::contracts::ModelContextObservation>>> {
        let mut reached = false;
        let mut observations = None;
        self.fold_rows(false, cancelled, |state, id, record, _| {
            let opening = match &record.entry {
                JournalEntry::TurnOpened(_) => record.turn_id,
                _ => None,
            };
            if !reached && opening != Some(turn_id) {
                return state.apply_context(id, record);
            }
            // Validate the entire suffix without projecting it. A later
            // opening invalidates the answer; duplicate turn IDs are rejected.
            state.apply_validated_owned(id, record)?;
            if let Some(turn) = opening {
                reached = true;
                observations = (turn == turn_id)
                    .then(|| std::mem::take(&mut state.model_context).into_snapshot());
            }
            Ok(())
        })?;
        Ok(observations)
    }

    /// Usage has no dependency on the separate model-context projection.
    /// Both paths still validate the same complete fixed canonical prefix.
    pub fn fold_usage(&mut self, cancelled: &dyn Fn() -> bool) -> Result<UsageProjection> {
        self.fold_rows(false, cancelled, |state, id, record, _| {
            state.apply_owned_projected::<false, true>(id, record.into(), |_| {})
        })
        .map(|fold| fold.usage)
    }

    fn fold_canonical_read(
        &mut self,
        capture: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Terminal>> {
        let boundary = self.identity.revision.session_seq;
        let mut terminal = None;
        let fold = self.fold_rows(capture, cancelled, |state, id, record, external| {
            if !capture || record.session_seq != boundary {
                return state.apply_validated_owned(id, record);
            }
            // Only this page can return a row after validation. Borrow that
            // row unless the final history can be recovered from the fold.
            let (record, moved_history_start) =
                if let Some((envelope, start)) = state.terminal_history_envelope(&record, true) {
                    state.apply_validated_owned(id, record)?;
                    (envelope, Some(start))
                } else {
                    state.apply_projected::<false, false>(id, &record)?;
                    (record, None)
                };
            terminal = Some((Terminal { record, external }, moved_history_start));
            Ok(())
        })?;
        // Return only the final mutation, never the preceding conversation.
        // No row can be exposed until the complete pinned fold has succeeded.
        let Some((mut terminal, start)) = terminal else {
            return Ok(None);
        };
        if let Some(start) = start {
            fold.restore_terminal_history(&mut terminal.record, start);
        }
        Ok(Some(terminal))
    }

    // Always drain the pinned source. Only a singleton canonical page
    // captures an external witness for the caller's second read.
    fn visit_rows(
        &mut self,
        capture: bool,
        mut visit: impl FnMut(JournalRecord, Option<ExternalWitness>) -> Result<()>,
    ) -> Result<()> {
        let end = self.identity.revision.session_seq;
        let source = self.source.as_mut();
        if end > 1 && source.try_visit_rows(None, &mut |record, _| visit(record, None))? {
            return Ok(());
        }
        let mut line = Vec::new();
        loop {
            let mut external = None;
            let next = if capture && end == 1 {
                source.next_capturing_external(&mut line, &mut external)?
            } else {
                source.next_with_scratch(&mut line)?
            };
            let Some(record) = next else { return Ok(()) };
            visit(record, external)?;
        }
    }

    fn fold_rows(
        &mut self,
        capture: bool,
        cancelled: &dyn Fn() -> bool,
        mut apply: impl FnMut(
            &mut Fold,
            SessionId,
            JournalRecord,
            Option<ExternalWitness>,
        ) -> Result<()>,
    ) -> Result<Fold> {
        ensure!(!cancelled(), "storage read canceled");
        self.reset_page_cursor();
        self.verified = false;
        let version = self.source.source_version()?;
        self.source.reset()?;
        // A temporary read only exports the current projection at a selected
        // boundary. Before-turn reads take their own targeted observation.
        let mut state = Fold {
            model_context: ModelContextProjection::current_only(),
            ..Fold::default()
        };
        let id = self.identity.session.session_id;
        self.visit_rows(capture, |record, external| {
            ensure!(!cancelled(), "storage read canceled");
            apply(&mut state, id, record, external)
        })?;
        ensure!(!cancelled(), "storage read canceled");
        ensure!(
            state.revision() == self.identity.revision,
            "snapshot revision changed"
        );
        let observed = self.source.source_version()?;
        // Bind the reusable fold to the version we actually checked. An
        // append during rechecking does not invalidate this pinned result,
        // but the newer version must not inherit its verification.
        if observed == version {
            self.verified_version = observed;
            self.verified = true;
        } else {
            self.recheck_version(observed, true)?;
        }
        Ok(state)
    }
    pub fn page(
        &mut self,
        after: u64,
        limit: u32,
        sole_snapshot: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<JournalRecord>, Option<u64>)> {
        ensure!(!cancelled(), "storage read canceled");
        ensure!(
            after <= self.identity.revision.session_seq,
            "record cursor is past the snapshot prefix"
        );
        // A warm snapshot is only a cheap provisional descriptor. Validate its
        // complete fixed prefix once before exposing any canonical records.
        let before = self.source.source_version()?;
        if after == self.identity.revision.session_seq
            && self.verified
            && before == self.verified_version
            && self.source.confirm_verified_data()?
        {
            // A confirmed pinned tip cannot have a newer row. In particular,
            // do not rewind an inline JSONL journal just to discard its
            // entire prefix or disturb another in-progress page cursor.
            let observed = self.source.source_version()?;
            if observed != before {
                self.recheck_version(observed, true)?;
            }
            ensure!(!cancelled(), "storage read canceled");
            return Ok((Vec::new(), None));
        }
        let mut terminal = None;
        if !self.verified || before != self.verified_version {
            let capture =
                limit > 0 && self.identity.revision.session_seq.checked_sub(1) == Some(after);
            // Canonical pages need full verification, not the derived views.
            terminal = self.fold_canonical_read(capture, cancelled)?;
        }
        // Failed pages leave no reusable cursor. Cover repositioning as well
        // as streaming with the same source-version check.
        let continuing = self.page_after.take() == Some(after);
        let page_version = self.source.source_version()?;
        // For an exact terminal page, the complete fold already decoded the
        // one result and left the reader at EOF. Only hand it to the existing
        // page checks after the backend confirms the pinned data (by a
        // read transaction or by authenticating the complete prefix).
        // External JSONL still goes through the second physical read below.
        if let Some(row) = &mut terminal
            && before == page_version
            && self.source.confirm_verified_data()?
        {
            row.external = None;
        } else if !continuing {
            if terminal.is_some() && before != page_version {
                self.source.verify_fixed_prefix()?;
            }
            // Drop the unconfirmed row before rewinding, unless its external
            // witness can reauthenticate it during the second physical read.
            terminal = terminal.filter(|row| row.external.is_some() && before == page_version);
            self.pending = None;
            self.source.reset_for_page(after)?;
        } else {
            // A continuing cursor consumes only its own measured lookahead.
            terminal = None;
        }
        let mut records = Vec::new();
        let mut bytes = 0_usize;
        let mut line = Vec::new();
        while records.len() < limit as usize {
            ensure!(!cancelled(), "storage read canceled");
            let cursor = (!sole_snapshot && !records.is_empty()).then(|| self.source.page_cursor());
            let (mut record, known_bytes) = match self.pending.take() {
                Some(pending) => {
                    let record = match pending.record {
                        Some(record) => record,
                        None => self
                            .source
                            .next_with_scratch(&mut line)?
                            .ok_or_else(|| anyhow::anyhow!("missing deferred journal record"))?,
                    };
                    (record, Some(pending.encoded_bytes))
                }
                None => {
                    let next = match terminal.take() {
                        Some(Terminal {
                            record,
                            external: Some(external),
                        }) => self
                            .source
                            .next_reauthenticating_external(external, record)?,
                        Some(row) => Some(row.record),
                        None => self.source.next_with_scratch(&mut line)?,
                    };
                    let Some(record) = next else { break };
                    (record, None)
                }
            };
            if record.session_seq <= after {
                continue;
            }
            let record_bytes = match known_bytes {
                Some(bytes) => bytes,
                None => crate::io::compact_json_len(&record)?,
            };
            ensure!(
                record_bytes <= SESSION_STORAGE_MAX_RECORD_BYTES,
                "canonical record exceeds maximum"
            );
            if !records.is_empty() && bytes + record_bytes > SESSION_STORAGE_PAGE_BYTE_BUDGET {
                let record = if sole_snapshot || record_bytes <= SHARED_BOUNDARY_BYTES {
                    if record_bytes >= SESSION_STORAGE_PAGE_BYTE_BUDGET {
                        crate::service::page_lookahead(&mut record);
                    }
                    Some(record)
                } else {
                    self.source
                        .restore_page_cursor(cursor.expect("nonempty page has a cursor"))?;
                    None
                };
                self.pending = Some(PendingPageRecord {
                    record,
                    encoded_bytes: record_bytes,
                });
                break;
            }
            bytes += record_bytes;
            records.push(record);
        }
        let observed = self.source.source_version()?;
        if observed != page_version {
            self.recheck_version(observed, self.verified)?;
        }
        ensure!(!cancelled(), "storage read canceled");
        let last = records.last().map_or(after, |record| record.session_seq);
        self.served_record_bytes = self.served_record_bytes.saturating_add(bytes);
        self.page_after = Some(last);
        let next_after_seq = (last < self.identity.revision.session_seq).then_some(last);
        Ok((records, next_after_seq))
    }
    pub fn display_page(
        &mut self,
        after: u64,
        limit: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<JournalRecord>, Option<u64>)> {
        ensure!(!cancelled(), "storage read canceled");
        let version = self.source.source_version()?;
        if version != self.verified_version {
            self.recheck_version(version, self.verified)?;
        }
        let page = self
            .display
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("snapshot has no display projection"))?
            .page(self.identity.revision.session_seq, after, limit, cancelled)?;
        let observed = self.source.source_version()?;
        if observed != self.verified_version {
            self.recheck_version(observed, self.verified)?;
        }
        ensure!(!cancelled(), "storage read canceled");
        Ok(page)
    }
    pub fn conversation_at(
        &mut self,
        point: StorageHistoryPoint,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StorageConversation> {
        if point == StorageHistoryPoint::Current {
            // The pinned conversation response needs model context, not usage.
            let state = self.fold_rows(false, cancelled, |state, id, record, _| {
                state.apply_context(id, record)
            })?;
            return Ok(StorageConversation {
                revision: state.revision(),
                model_context: state.model_context.into_snapshot(),
                messages: state.validation.into_history(),
            });
        }
        // Replacing or resetting the answer also discards its pending capture.
        struct PendingPrefix {
            len: usize,
            opened_after_cut: bool,
            take_final_history: bool,
        }
        let last_revision = self.identity.revision.history_revision;
        let mut selected = matches!(
            point,
            StorageHistoryPoint::Revision {
                history_revision: 0
            }
        )
        .then(|| (Fold::default().conversation(), None::<PendingPrefix>));
        // Revision zero already has its empty answer. A reset can discard it
        // but cannot return to it; validated revisions never decrease.
        let mut context_finalized = selected.is_some();
        let state = self.fold_rows(false, cancelled, |state, id, record, _| {
            let mut retiring = None;
            let replaces_history = matches!(
                &record.entry,
                JournalEntry::HistoryMutated(m) if m.mutation.is_full_history()
            );
            if let JournalEntry::HistoryMutated(mutation) = &record.entry {
                let compacted = mutation
                    .compaction
                    .as_ref()
                    .is_some_and(|report| report.changed);
                if mutation.mutation == HistoryMutationKind::Replace && !compacted {
                    // A deliberate reset must not resurrect the discarded branch.
                    selected = None;
                }
                if let StorageHistoryPoint::BeforeReplacement { part_id } = point {
                    let contains = |messages: &[CanonicalMessage]| {
                        messages.iter().any(|message| {
                            let mut found = false;
                            message
                                .parts
                                .for_each_binding(|id, _, _| found |= id == part_id);
                            found
                        })
                    };
                    if compacted
                        && contains(&mutation.messages)
                        && !contains(state.validation.history())
                    {
                        let before = if replaces_history {
                            retiring = Some((
                                state.validation.history_snapshot(),
                                state.validation.history().len(),
                            ));
                            state.conversation_with_messages(Vec::new())
                        } else {
                            state.conversation()
                        };
                        selected = Some((before, None));
                    }
                }
            }
            if let Some((answer, pending)) = &mut selected
                && let Some(prefix) = pending
                && !prefix.take_final_history
                && match &record.entry {
                    JournalEntry::HistoryMutated(_) => replaces_history,
                    JournalEntry::TurnOpened(_) => {
                        prefix.opened_after_cut = true;
                        false
                    }
                    // Both can insert a captured result into the old prefix.
                    JournalEntry::ToolResultRecorded(_) | JournalEntry::TurnSettled(_) => {
                        !prefix.opened_after_cut
                    }
                    JournalEntry::HookInvoked(_)
                    | JournalEntry::ContextRequestRecorded(_)
                    | JournalEntry::ContextResponseRecorded(_)
                    | JournalEntry::ModelRequestRecorded(_)
                    | JournalEntry::ModelRequestSummaryRecorded(_)
                    | JournalEntry::ModelMessageRecorded(_)
                    | JournalEntry::ModelResponseRecorded(_)
                    | JournalEntry::ToolCallRecorded(_)
                    | JournalEntry::ToolEffectRecorded(_)
                    | JournalEntry::SubagentSessionBoundRecorded(_) => false,
                }
            {
                if replaces_history {
                    retiring = Some((state.validation.history_snapshot(), prefix.len));
                } else {
                    answer.messages = state.validation.history()[..prefix.len].to_vec();
                }
                *pending = None;
            }
            if context_finalized {
                // Still validate every row and apply the prefix/reset rules above.
                state.apply_validated_owned(id, record)?;
            } else {
                state.apply_context(id, record)?;
            }
            if let Some((rows, len)) = retiring {
                // A successful full replacement installs a different vector.
                // Take the retired allocation now, before another journal row
                // arrives. A historical prefix must not pin its later suffix.
                selected
                    .as_mut()
                    .expect("retired history was selected")
                    .0
                    .messages = take_retired_history(rows, len);
            }
            if context_finalized {
                return Ok(());
            }
            if let StorageHistoryPoint::Revision { history_revision } = point
                && selected.is_none()
                && state.validation.history_revision() == history_revision
            {
                let prefix = PendingPrefix {
                    len: state.validation.history().len(),
                    opened_after_cut: false,
                    // Below saturation, any later message change advances the revision.
                    take_final_history: history_revision != 0
                        && history_revision != u64::MAX
                        && history_revision == last_revision,
                };
                let answer = StorageConversation {
                    revision: state.revision(),
                    model_context: if history_revision == u64::MAX {
                        // At saturation a reset can select the same number again.
                        state.model_context.snapshot()
                    } else {
                        context_finalized = true;
                        std::mem::take(&mut state.model_context).into_snapshot()
                    },
                    messages: Vec::new(),
                };
                selected = Some((answer, Some(prefix)));
            }
            Ok(())
        })?;
        // Finish the immutable prefix verification before exposing a prior state.
        let Some((mut answer, pending)) = selected else {
            anyhow::bail!(
                "requested history revision/replacement is unavailable after the latest reset"
            );
        };
        if let Some(prefix) = pending {
            let mut messages = state.validation.into_history();
            if prefix.len < messages.len() {
                messages.truncate(prefix.len);
                messages.shrink_to_fit();
            }
            answer.messages = messages;
        }
        Ok(answer)
    }
}

fn take_retired_history(rows: Arc<Vec<CanonicalMessage>>, len: usize) -> Vec<CanonicalMessage> {
    match Arc::try_unwrap(rows) {
        Ok(mut owned) => {
            assert!(
                len <= owned.len(),
                "selected revision exceeds retired history"
            );
            owned.truncate(len);
            owned.shrink_to_fit();
            owned
        }
        Err(shared) => shared[..len].to_vec(),
    }
}
