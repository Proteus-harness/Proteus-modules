use crate::{backend::RecordSnapshot, codec::ExternalWitness};
use anyhow::{Result, ensure};
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_MAX_RECORD_BYTES, SESSION_STORAGE_PAGE_BYTE_BUDGET, StorageConversation,
    StorageHistoryPoint, StorageRecordPage, StorageResumeState, StorageRevision, StorageSnapshot,
};
use proteus_contracts::domain::SessionId;
use proteus_contracts::model_standard::{CanonicalMessage, ContentPart};
use proteus_contracts::storage::journal::{
    HistoryMutationKind, JournalEntry, JournalReadRecord, JournalRecord,
};
use proteus_session_semantics::{JournalValidationState, ModelContextProjection, UsageProjection};
use std::borrow::Cow;

// Raw UTF-8 bytes provide a lower bound, not an estimate of the full JSON:
// escaping can only add bytes, and non-text fields are not counted here.
pub(crate) fn history_text_at_least(messages: &[CanonicalMessage], min_bytes: usize) -> bool {
    let mut remaining = min_bytes;
    for part in messages.iter().flat_map(|message| &message.parts) {
        if let ContentPart::Text { text } = &part.payload {
            remaining = remaining.saturating_sub(text.len());
            if remaining == 0 {
                break;
            }
        }
    }
    remaining == 0
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Fold {
    pub validation: JournalValidationState,
    pub model_context: ModelContextProjection,
    pub usage: UsageProjection,
    pub session_seq: u64,
}
struct Terminal {
    record: JournalRecord,
    moved_history_start: Option<usize>,
    external: Option<ExternalWitness>,
}

impl Fold {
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

    pub fn apply(&mut self, id: SessionId, record: &JournalRecord) -> Result<()> {
        self.apply_projected::<true, true>(id, record)
    }

    pub fn apply_replayed(&mut self, id: SessionId, record: JournalReadRecord) -> Result<()> {
        self.apply_owned_projected::<true, true>(id, record, |_| {})
    }

    /// Validate an already-decoded row without copying its owned messages.
    pub fn apply_validated_owned(&mut self, id: SessionId, record: JournalRecord) -> Result<()> {
        self.apply_validated_replayed(id, record.into())
    }

    pub fn apply_validated_replayed(
        &mut self,
        id: SessionId,
        record: JournalReadRecord,
    ) -> Result<()> {
        self.apply_owned_projected::<false, false>(id, record, |_| {})
    }

    pub fn apply_validated_replayed_ref(
        &mut self,
        id: SessionId,
        record: &JournalReadRecord,
    ) -> Result<()> {
        let mut next = self.next_sequence()?;
        self.validation.apply_decoded_ref(id, record, &mut next)?;
        self.session_seq = record.session_seq;
        Ok(())
    }

    fn apply_projected<const MODEL_CONTEXT: bool, const USAGE: bool>(
        &mut self,
        id: SessionId,
        record: &JournalRecord,
    ) -> Result<()> {
        let mut next = self.next_sequence()?;
        self.validation.apply_sequenced(id, record, &mut next)?;
        if MODEL_CONTEXT {
            self.model_context.apply(record);
        }
        if USAGE {
            self.usage.apply(record);
        }
        self.session_seq = record.session_seq;
        Ok(())
    }
    fn apply_owned_projected<const MODEL_CONTEXT: bool, const USAGE: bool>(
        &mut self,
        id: SessionId,
        record: JournalReadRecord,
        observe: impl FnOnce(&JournalRecord),
    ) -> Result<()> {
        let mut next = self.next_sequence()?;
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

    /// Borrow a returned terminal row; other decoded rows can transfer ownership.
    fn apply_read<const MODEL_CONTEXT: bool, const USAGE: bool>(
        &mut self,
        id: SessionId,
        record: Cow<'_, JournalRecord>,
    ) -> Result<()> {
        let Cow::Owned(record) = record else {
            return self.apply_projected::<MODEL_CONTEXT, USAGE>(id, &record);
        };
        self.apply_owned_projected::<MODEL_CONTEXT, USAGE>(id, record.into(), |_| {})
    }

    pub fn revision(&self) -> StorageRevision {
        StorageRevision {
            session_seq: self.session_seq,
            history_revision: self.validation.history_revision(),
        }
    }
    /// Stage the validated record before moving its owned messages.
    pub fn apply_display_read(
        &mut self,
        id: SessionId,
        record: JournalReadRecord,
        observe: impl FnOnce(&JournalRecord),
    ) -> Result<()> {
        self.apply_owned_projected::<true, true>(id, record, observe)
    }

    pub fn conversation(&self) -> StorageConversation {
        StorageConversation {
            messages: self.validation.history().to_vec(),
            revision: self.revision(),
            model_context: self.model_context.snapshot(),
        }
    }
    pub fn resume(&self, id: SessionId) -> StorageResumeState {
        StorageResumeState {
            conversation: self.conversation(),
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

enum PendingPageRecord {
    Buffered {
        record: JournalRecord,
        encoded_bytes: Option<usize>,
    },
    OnSource {
        encoded_bytes: usize,
    },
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
        let mut validate = |record: JournalRecord| -> Result<()> {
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
        };
        // Validate only the requested prefix semantically, but decode the
        // whole pinned source and check its fingerprint as before.
        if self.identity.revision.session_seq <= 1
            || !self
                .source
                .try_visit_rows(None, &mut |record, _| validate(record))?
        {
            let mut line = Vec::new();
            while let Some(record) = self.source.next_with_scratch(&mut line)? {
                validate(record)?;
            }
        }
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
    ) -> Result<Option<Vec<proteus_contracts::contracts::ModelContextObservation>>> {
        let mut context = Some(ModelContextProjection::current_only());
        let mut observations = None;
        self.fold_snapshot(false, |state, id, record| {
            let mut next = state.next_sequence()?;
            let sequence = record.session_seq;
            let mut observe = |record: &JournalRecord| {
                if let JournalEntry::TurnOpened(_) = &record.entry
                    && let Some(admitted) = record.turn_id
                {
                    // Validation rejects repeated turn IDs. Once the target
                    // opens, only a later admission can invalidate the answer;
                    // no later fact belongs in its prior context.
                    observations = if admitted == turn_id {
                        context.take().map(ModelContextProjection::into_snapshot)
                    } else {
                        None
                    };
                }
                if let Some(context) = &mut context {
                    context.apply(record);
                }
            };
            // The temporary validator can keep owned history messages
            // instead of copying them from the decoded journal record.
            match record {
                Cow::Owned(record) => state
                    .validation
                    .apply_sequenced_for_read(id, record, &mut next, observe)?,
                Cow::Borrowed(record) => {
                    state.validation.apply_sequenced(id, record, &mut next)?;
                    observe(record);
                }
            }
            state.session_seq = sequence;
            Ok(())
        })?;
        Ok(observations)
    }

    /// Usage has no dependency on the separate model-context projection.
    /// Both paths still validate the same complete fixed canonical prefix.
    pub fn fold_usage(&mut self, cancelled: &dyn Fn() -> bool) -> Result<UsageProjection> {
        self.fold_snapshot_until(false, Fold::apply_read::<false, true>, cancelled)
            .map(|(fold, _)| fold.usage)
    }

    fn fold_canonical_read(&mut self, capture: bool) -> Result<Option<Terminal>> {
        let (fold, mut terminal) = self.fold_snapshot(capture, Fold::apply_read::<false, false>)?;
        // Return only the final mutation, never the preceding conversation.
        // No row can be exposed until the complete pinned fold has succeeded.
        if let Some(Terminal {
            record,
            moved_history_start: Some(start),
            ..
        }) = &mut terminal
            && let JournalEntry::HistoryMutated(row) = &mut record.entry
        {
            let mut messages = fold.validation.into_history();
            row.messages = if *start == 0 {
                messages
            } else {
                messages.split_off(*start)
            };
        }
        Ok(terminal)
    }

    fn fold_snapshot(
        &mut self,
        capture: bool,
        apply: impl FnMut(&mut Fold, SessionId, Cow<'_, JournalRecord>) -> Result<()>,
    ) -> Result<(Fold, Option<Terminal>)> {
        self.fold_snapshot_until(capture, apply, &|| false)
    }

    fn fold_snapshot_until(
        &mut self,
        capture: bool,
        mut apply: impl FnMut(&mut Fold, SessionId, Cow<'_, JournalRecord>) -> Result<()>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Fold, Option<Terminal>)> {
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
        let mut terminal = None;
        let mut line = Vec::new();
        let singleton = capture && self.identity.revision.session_seq == 1;
        let id = self.identity.session.session_id;
        let boundary = self.identity.revision.session_seq;
        let mut visit = |record: JournalRecord, external| -> Result<()> {
            ensure!(!cancelled(), "storage read canceled");
            if capture && record.session_seq == boundary {
                let mut moved_history_start = None;
                let record = if let JournalEntry::HistoryMutated(row) = &record.entry
                    && matches!(
                        row.mutation,
                        HistoryMutationKind::Append | HistoryMutationKind::Replace
                    )
                    && row.compaction.is_none()
                    && row.tool_results.is_empty()
                    && history_text_at_least(&row.messages, SESSION_STORAGE_PAGE_BYTE_BUDGET)
                {
                    use proteus_contracts::storage::journal::HistoryMutated;
                    // The owned validator appends the original messages intact
                    // or replaces the whole history. Keep just the boundary.
                    moved_history_start = Some(if row.mutation == HistoryMutationKind::Append {
                        state.validation.history().len()
                    } else {
                        0
                    });
                    let envelope = JournalRecord {
                        entry: JournalEntry::HistoryMutated(HistoryMutated {
                            messages: Vec::new(),
                            compaction: None,
                            tool_results: Vec::new(),
                            ..*row
                        }),
                        ..record
                    };
                    apply(&mut state, id, Cow::Owned(record))?;
                    envelope
                } else {
                    apply(&mut state, id, Cow::Borrowed(&record))?;
                    record
                };
                terminal = Some(Terminal {
                    record,
                    moved_history_start,
                    external,
                });
            } else {
                apply(&mut state, id, Cow::Owned(record))?;
            }
            Ok(())
        };
        if boundary <= 1
            || !self
                .source
                .try_visit_rows(None, &mut |record, _| visit(record, None))?
        {
            loop {
                let mut external = None;
                let next = if singleton {
                    self.source
                        .next_capturing_external(&mut line, &mut external)?
                } else {
                    self.source.next_with_scratch(&mut line)?
                };
                let Some(record) = next else { break };
                visit(record, external)?;
            }
        }
        drop(line);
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
        Ok((state, terminal))
    }
    pub fn page(
        &mut self,
        after: u64,
        limit: u32,
        sole_snapshot: bool,
    ) -> Result<(Vec<JournalRecord>, Option<u64>)> {
        ensure!(
            after <= self.identity.revision.session_seq,
            "record cursor is past the snapshot prefix"
        );
        // A warm snapshot is only a cheap provisional descriptor. Validate its
        // complete fixed prefix once before exposing any canonical records.
        let before = self.source.source_version()?;
        let mut terminal = None;
        if !self.verified || before != self.verified_version {
            let capture =
                limit > 0 && self.identity.revision.session_seq.checked_sub(1) == Some(after);
            // Canonical pages need full verification, not the derived views.
            terminal = self.fold_canonical_read(capture)?;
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
        let mut reuse = None;
        if terminal.is_some() && before == page_version && self.source.confirm_verified_data()? {
            self.pending = terminal.map(|terminal| PendingPageRecord::Buffered {
                record: terminal.record,
                encoded_bytes: None,
            });
        } else if !continuing {
            if terminal.is_some() && before != page_version {
                self.source.verify_fixed_prefix()?;
            }
            // Without a reusable witness we must decode the row again. Drop its
            // previous owner before rewinding, not at the end of the page.
            if let Some(Terminal {
                record,
                external: Some(external),
                ..
            }) = terminal.take()
                && before == page_version
            {
                reuse = Some((external, record));
            }
            self.pending = None;
            self.source.reset_for_page(after)?;
        }
        let mut records = Vec::new();
        let mut bytes = 0_usize;
        let mut line = Vec::new();
        while records.len() < limit as usize {
            let cursor = (!sole_snapshot && !records.is_empty()).then(|| self.source.page_cursor());
            let (record, known_bytes) = match self.pending.take() {
                Some(PendingPageRecord::Buffered {
                    record,
                    encoded_bytes,
                }) => (record, encoded_bytes),
                Some(PendingPageRecord::OnSource { encoded_bytes }) => {
                    let record = self
                        .source
                        .next_with_scratch(&mut line)?
                        .ok_or_else(|| anyhow::anyhow!("missing deferred journal record"))?;
                    (record, Some(encoded_bytes))
                }
                None => {
                    let next = match reuse.take() {
                        Some((external, record)) => self
                            .source
                            .next_reauthenticating_external(external, record)?,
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
                self.pending = Some(if sole_snapshot || record_bytes <= SHARED_BOUNDARY_BYTES {
                    PendingPageRecord::Buffered {
                        record,
                        encoded_bytes: Some(record_bytes),
                    }
                } else {
                    self.source
                        .restore_page_cursor(cursor.expect("nonempty page has a cursor"))?;
                    PendingPageRecord::OnSource {
                        encoded_bytes: record_bytes,
                    }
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
        let last = records.last().map_or(after, |record| record.session_seq);
        self.served_record_bytes = self.served_record_bytes.saturating_add(bytes);
        self.page_after = Some(last);
        let next_after_seq = (last < self.identity.revision.session_seq).then_some(last);
        Ok((records, next_after_seq))
    }
    pub(crate) fn record_page(
        &self,
        snapshot: StorageSnapshot,
        records: Vec<JournalRecord>,
        next_after_seq: Option<u64>,
    ) -> StorageRecordPage {
        // The service already checked this live handle exactly. Do not keep
        // spare capacity carried by an in-process caller in the response.
        let compact = [
            &snapshot.snapshot_id,
            &snapshot.session.key,
            &snapshot.content_sha256,
        ]
        .into_iter()
        .all(|text| text.capacity() == text.len());
        StorageRecordPage {
            snapshot: if compact {
                snapshot
            } else {
                self.identity.clone()
            },
            records,
            next_after_seq,
        }
    }
    pub fn display_page(
        &mut self,
        after: u64,
        limit: u32,
    ) -> Result<(Vec<JournalRecord>, Option<u64>)> {
        let version = self.source.source_version()?;
        if version != self.verified_version {
            self.recheck_version(version, self.verified)?;
        }
        let page = self
            .display
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("snapshot has no display projection"))?
            .page(self.identity.revision.session_seq, after, limit)?;
        let observed = self.source.source_version()?;
        if observed != self.verified_version {
            self.recheck_version(observed, self.verified)?;
        }
        Ok(page)
    }
    pub fn conversation_at(&mut self, point: StorageHistoryPoint) -> Result<StorageConversation> {
        if point == StorageHistoryPoint::Current {
            // The pinned conversation response needs model context, not usage.
            let state = self
                .fold_snapshot(false, Fold::apply_read::<true, false>)?
                .0;
            return Ok(StorageConversation {
                revision: state.revision(),
                model_context: state.model_context.into_snapshot(),
                messages: state.validation.into_history(),
            });
        }
        // Below saturation, changing messages must advance the history revision.
        // A request for the final revision still needs metadata from its first
        // matching record, but can take the messages after the full fold.
        let move_final_history = matches!(
            point,
            StorageHistoryPoint::Revision { history_revision }
                if history_revision != 0
                    && history_revision != u64::MAX
                    && history_revision == self.identity.revision.history_revision
        );
        let mut selected = matches!(
            point,
            StorageHistoryPoint::Revision {
                history_revision: 0
            }
        )
        .then(|| Fold::default().conversation());
        // A new turn clears capture; only a checkpoint can install it again.
        // After selection a checkpoint already forces the prefix copy below.
        let mut opened_after_cut = false;
        let mut prefix_len: Option<usize> = None;
        // Revision zero already has its empty answer. A reset can discard it
        // but cannot return to it; validated revisions never decrease.
        let mut context_finalized = selected.is_some();
        let (state, _) = self.fold_snapshot(false, |state, id, record| {
            if let JournalEntry::HistoryMutated(mutation) = &record.entry {
                let compacted = mutation
                    .compaction
                    .as_ref()
                    .is_some_and(|report| report.changed);
                if mutation.mutation == HistoryMutationKind::Replace && !compacted {
                    // A deliberate reset must not resurrect the discarded branch.
                    selected = None;
                    prefix_len = None;
                }
                if let StorageHistoryPoint::BeforeReplacement { part_id } = point {
                    if compacted
                        && mutation
                            .messages
                            .iter()
                            .any(|m| m.parts.iter().any(|p| p.part_id == part_id))
                        && !state
                            .validation
                            .history()
                            .iter()
                            .any(|m| m.parts.iter().any(|p| p.part_id == part_id))
                    {
                        selected = Some(state.conversation());
                    }
                }
            }
            if let Some(len) = prefix_len
                && !move_final_history
                && match &record.entry {
                    JournalEntry::HistoryMutated(m) => m.mutation != HistoryMutationKind::Append,
                    JournalEntry::TurnOpened(_) => {
                        opened_after_cut = true;
                        false
                    }
                    // Both can insert a captured result into the old prefix.
                    JournalEntry::ToolResultRecorded(_) | JournalEntry::TurnSettled(_) => {
                        !opened_after_cut
                    }
                    JournalEntry::HookInvoked(_)
                    | JournalEntry::ContextRequestRecorded(_)
                    | JournalEntry::ContextResponseRecorded(_)
                    | JournalEntry::ModelRequestRecorded(_)
                    | JournalEntry::ModelMessageRecorded(_)
                    | JournalEntry::ModelResponseRecorded(_)
                    | JournalEntry::ToolCallRecorded(_)
                    | JournalEntry::ToolEffectRecorded(_)
                    | JournalEntry::SubagentSessionBoundRecorded(_) => false,
                }
                && let Some(selected) = &mut selected
            {
                selected.messages = state.validation.history()[..len].to_vec();
                prefix_len = None;
            }
            if context_finalized {
                // Still validate every row and apply the prefix/reset rules above.
                return state.apply_read::<false, false>(id, record);
            }
            state.apply_read::<true, false>(id, record)?;
            if let StorageHistoryPoint::Revision { history_revision } = point
                && selected.is_none()
                && state.validation.history_revision() == history_revision
            {
                opened_after_cut = false;
                prefix_len = Some(state.validation.history().len());
                selected = Some(StorageConversation {
                    revision: state.revision(),
                    model_context: if history_revision == u64::MAX {
                        // At saturation a reset can select the same number again.
                        state.model_context.snapshot()
                    } else {
                        context_finalized = true;
                        std::mem::take(&mut state.model_context).into_snapshot()
                    },
                    messages: Vec::new(),
                });
            }
            Ok(())
        })?;
        // Finish the immutable prefix verification before exposing a prior state.
        if let (Some(len), Some(selected)) = (prefix_len, &mut selected) {
            let mut messages = state.validation.into_history();
            if len < messages.len() {
                messages.truncate(len);
                messages.shrink_to_fit();
            }
            selected.messages = messages;
        }
        selected.ok_or_else(|| {
            anyhow::anyhow!(
                "requested history revision/replacement is unavailable after the latest reset"
            )
        })
    }
}
