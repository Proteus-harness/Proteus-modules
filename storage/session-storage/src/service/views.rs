use super::catalog::{
    PrefixCache,
    durable::{load_facts_with_cancellation, matches_source_and_blobs},
};
use super::*;
use crate::display::DisplayRecords;
use proteus_contracts::contracts::session_storage::{
    StorageConversation, StorageHistoryPoint, StorageResumeState,
};
use proteus_contracts::{
    contracts::{UsageSummary, UsageSummaryQuery},
    domain::SessionUsageSnapshot,
};

pub(super) type PreparedDisplay = (SnapshotState, StorageResumeState);

impl SnapshotState {
    pub(super) fn project(
        mut self,
        state: StorageResumeState,
        rows: DisplayRecords,
    ) -> PreparedDisplay {
        self.display = Some(rows);
        (self, state)
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    fn resident_conversation_fold<'a>(
        &self,
        writers: &'a HashMap<SessionLocator, Writer>,
        admission: Option<&'a conversation::Admission>,
    ) -> Result<Option<&'a Fold>> {
        let snapshot = &self.identity;
        let fold = writers
            .get(&snapshot.session)
            .and_then(|writer| writer.conversation_fold(snapshot))
            .or_else(|| admission.and_then(|saved| saved.matching_fold(snapshot)));
        if fold.is_some() && self.is_verified_unchanged()? {
            return Ok(fold);
        }
        Ok(None)
    }
}

/// Keep a replay witness; only a requested zero cut can be synthesized.
pub(super) fn finish_replay_boundary(
    observed: Option<(StorageRevision, String)>,
    cut: Option<u64>,
) -> Option<(StorageRevision, String)> {
    observed.or_else(|| {
        (cut == Some(0)).then(|| (StorageRevision::default(), crate::io::sha256_hex(b"")))
    })
}

/// Issue a new read handle for the caller's already chosen journal prefix.
pub(super) fn fresh_snapshot(
    session: SessionLocator,
    revision: StorageRevision,
    fingerprint: &str,
) -> StorageSnapshot {
    reserve_snapshot(revision, fingerprint)(session)
}

// Allocate the handle at capture time. The final Conversation check still
// runs after issuance but before exposing the handle or moving its locator.
fn reserve_snapshot(
    revision: StorageRevision,
    fingerprint: &str,
) -> impl FnOnce(SessionLocator) -> StorageSnapshot + use<> {
    let snapshot_id = Uuid::new_v4().to_string();
    let content_sha256 = fingerprint.to_owned();
    move |session| StorageSnapshot {
        session,
        snapshot_id,
        revision,
        content_sha256,
    }
}

impl State {
    // The flag describes temporary history already freed during capture.
    // It has no bearing on how long the pinned reader stays alive.
    pub(super) fn prepare_snapshot(
        &mut self,
        input: locator::Input,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(SnapshotState, bool)> {
        ensure!(!cancelled(), "storage read canceled");
        let dir = &input.checked()?.path;
        let session = input.session();
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(dir)? {
            let id = session.session_id;
            let mut observed = None;
            let mut previous_boundary = None;
            // A hibernated oversized writer has no complete JSON checkpoint.
            // Restore its verified in-process pin before trying a cold replay.
            if self
                .suspended
                .as_ref()
                .is_some_and(|s| s.paged_for(session))
                && let Some(writer) = self.writers.get_mut(session)
                && writer.fold.is_none()
            {
                writer.recovered_fold(session, self.kind, &mut self.suspended)?;
            }
            // A standby still owns the live pinned stage. Snapshot and
            // display/usage polling must not rehydrate the entire history.
            let live_revision = self
                .writers
                .get(session)
                .and_then(|w| w.fold.as_ref())
                .map(Fold::revision);
            #[cfg(feature = "nano-standby")]
            let live_revision =
                live_revision.or_else(|| self.parked(session).map(crate::fold::Parked::revision));
            let (source, revision, large) = if let Some(writer) = self.writers.get_mut(session)
                && let Some(live_revision) = live_revision
                && let WriterSource::Conversation(source) = &mut writer.backend
            {
                let pinned = source.snapshot(id)?;
                if source.verified_owner(&owner) {
                    observed = cache::SourceFiles::observe(&owner);
                    previous_boundary = source.remember_snapshot(pinned.fingerprint());
                }
                (pinned, live_revision, false)
            } else {
                observed = cache::SourceFiles::observe(&owner);
                if let Some(snapshot) = self
                    .admission
                    .as_ref()
                    .and_then(|saved| saved.snapshot(&owner))
                {
                    let revision = snapshot.revision();
                    (
                        Box::new(snapshot) as Box<dyn crate::backend::RecordSnapshot>,
                        revision,
                        false,
                    )
                } else if let Some((mut snapshot, mut saved)) =
                    conversation::load_checkpoint(&owner)
                {
                    let revision = snapshot.revision();
                    saved.page_history(&mut snapshot);
                    self.admission = Some(saved);
                    (
                        Box::new(snapshot) as Box<dyn crate::backend::RecordSnapshot>,
                        revision,
                        false,
                    )
                } else {
                    let slot = (!self.writers.contains_key(session)).then_some(&mut self.admission);
                    conversation::validated_snapshot(
                        &owner,
                        id,
                        slot,
                        observed.as_ref(),
                        cancelled,
                    )?
                }
            };
            let issue = reserve_snapshot(revision, source.fingerprint());
            input.checked()?;
            let identity = issue(input.into_session());
            self.cache_source = observed.and_then(|files| files.verified(&identity, &owner));
            return Ok((
                SnapshotState::new(identity, source, true, previous_boundary)?,
                large,
            ));
        }
        let stamps = catalog::source_stamp(dir, self.kind)?;
        let cached = self
            .prefixes
            .get(session)
            .filter(|cache| cache.valid_at(dir, &stamps, cancelled));
        let descriptor = self.describe_input(&input)?;
        let kind = self.kind;
        let session_id = session.session_id;
        let warm = |cached: &PrefixCache| -> Result<_> {
            let source = kind.snapshot_warm(dir, session_id, &cached.hint)?;
            catalog::check_snapshot_source(dir, kind, &cached.stamps, source.as_ref())?;
            Ok((source, cached.revision))
        };
        // Publish before warming, even if opening the pinned source later fails.
        let remember_and_warm = |state: &mut Self, summary, prefix: PrefixCache| {
            state.remember_catalog_head(std::borrow::Cow::Owned(summary), prefix.clone());
            warm(&prefix)
        };
        let mut verified = false;
        let mut previous_boundary = None;
        let (mut source, revision) = if let Some(cached) = cached {
            warm(cached)?
        } else if let Some(writer) = self.writers.get(session)
            && let (Some(fold), Some(head)) = (&writer.fold, writer.journal_head())
            && *head.stamps == stamps
            && catalog::durable::matches_blob_stamps(dir, &head.blobs) == Some(true)
        {
            let prefix = PrefixCache::from_observation(
                Arc::new(stamps),
                fold.revision(),
                head.prefix_hint(),
                Some(&head.blobs),
            );
            let summary = catalog::SessionListFacts::from_writer(fold).with_descriptor(descriptor);
            catalog::durable::save(kind, dir, &summary, &prefix, &head.blobs);
            verified = true;
            remember_and_warm(self, summary, prefix)?
        } else if let Some((facts, prefix)) =
            load_facts_with_cancellation(kind, dir, &descriptor.session, &stamps, cancelled)
        {
            remember_and_warm(self, facts.with_descriptor(descriptor), prefix)?
        } else if matches!(kind, BackendKind::Sqlite)
            && let Some(indexed) = Sqlite::indexed_snapshot(dir, session_id)?
        {
            verified = true;
            indexed
        } else {
            let blobs = catalog::durable::blob_stamps(dir);
            let cut = self
                .prefixes
                .get(session)
                .map(|cache| cache.revision.session_seq);
            let (source, (state, boundary)) = kind.replay_projected::<(Fold, Option<_>), false>(
                dir,
                session_id,
                cut,
                |_| Default::default(),
                |(state, boundary), record, hash, _| {
                    ensure!(!cancelled(), "storage read canceled");
                    state.apply_validated_owned(session_id, record)?;
                    if let Some(hash) = hash {
                        *boundary = Some((state.revision(), hash));
                    }
                    Ok(())
                },
            )?;
            previous_boundary = finish_replay_boundary(boundary, cut);
            let revision = state.revision();
            // The canonical reader is already pinned. Only the bounded preview
            // and count are needed while rechecking and publishing its catalog.
            let catalog = blobs.map(|blobs| {
                let summary =
                    catalog::SessionListFacts::from_writer(&state).with_descriptor(descriptor);
                (blobs, summary)
            });
            drop(state);
            if let Some((blobs, summary)) = catalog
                && catalog::durable::matches_blob_stamps(dir, &blobs) == Some(true)
                && catalog::source_matches(dir, self.kind, &stamps)?
            {
                let prefix = PrefixCache::replayed(stamps, revision, source.as_ref(), &blobs);
                self.save_catalog_head(dir, summary, prefix, &blobs);
            }
            verified = true;
            (source, revision)
        };
        let identity = fresh_snapshot(input.into_session(), revision, source.fingerprint());
        source.reset()?;
        Ok((
            SnapshotState::new(identity, source, verified, previous_boundary)?,
            false,
        ))
    }
    // Both readers issue the handle only when admitting the snapshot.
    pub(super) fn publish_snapshot(&mut self, prepared: SnapshotState) -> StorageSnapshot {
        let snapshot = prepared.identity.clone();
        let id = snapshot.snapshot_id.as_str().into();
        self.snapshots.insert(id, prepared);
        if self.snapshots.len() > MAX_SNAPSHOTS {
            self.snapshots.pop_front();
        }
        snapshot
    }

    pub(super) fn capture_current_conversation(
        &mut self,
        snapshot: StorageSnapshot,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(
        StorageConversation,
        (
            Arc<Vec<CanonicalMessage>>,
            Arc<crate::fold::history_digest::Prefix>,
        ),
    )> {
        let source = checked_snapshot(&mut self.snapshots, &snapshot)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(fold) =
            source.resident_conversation_fold(&self.writers, self.admission.as_deref())?
        {
            return Ok((
                fold.conversation_with_messages(Vec::new()),
                (fold.validation.history_snapshot(), fold.digest.pin()),
            ));
        }
        // A newly admitted turn may have displaced the resident fold. Use
        // only the pinned snapshot, never the current writer's newer history.
        let mut conversation = source.conversation_at(StorageHistoryPoint::Current, cancelled)?;
        let rows = std::mem::take(&mut conversation.messages);
        Ok((conversation, (Arc::new(rows), Arc::default())))
    }

    pub(super) fn read_conversation(
        &mut self,
        snapshot: StorageSnapshot,
        point: StorageHistoryPoint,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StorageConversation> {
        let source = checked_snapshot(&mut self.snapshots, &snapshot)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        if point == StorageHistoryPoint::Current
            && let Some(fold) =
                source.resident_conversation_fold(&self.writers, self.admission.as_deref())?
        {
            return Ok(fold.conversation());
        }
        source.conversation_at(point, cancelled)
    }

    pub(super) fn read_model_context_before_turn(
        &mut self,
        snapshot: StorageSnapshot,
        turn_id: proteus_contracts::domain::TurnId,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<proteus_contracts::contracts::ModelContextObservation>> {
        // Validate the caller's exact live handle before considering resident
        // state. A writer can be newer than an older pinned snapshot.
        let source = checked_snapshot(&mut self.snapshots, &snapshot)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(fold) =
            source.resident_conversation_fold(&self.writers, self.admission.as_deref())?
        {
            return fold
                .model_context
                .before_turn(turn_id)
                .context("model context requested outside the latest admitted turn");
        }
        if source.is_verified_unchanged()?
            && let Some(writer) = self.writers.get(&snapshot.session)
            && let Some((fold, _)) = writer.fold_at(snapshot.revision, &snapshot.content_sha256)
        {
            fold.model_context.before_turn(turn_id)
        } else {
            source.model_context_before_turn(turn_id, cancelled)?
        }
        .context("model context requested outside the latest admitted turn")
    }

    pub(super) fn read_usage(
        &mut self,
        snapshot: StorageSnapshot,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionUsageSnapshot> {
        self.with_usage(&snapshot, cancelled, |source| match source {
            UsageRead::Pinned(rows) => rows.into_owned(),
            UsageRead::Resident(fold) => fold.snapshot(snapshot.session.session_id),
        })
    }

    // Both views share the same immutable snapshot and blob checks. Never
    // materialize a second ledger merely to iterate over its rows.
    fn with_usage<T>(
        &mut self,
        snapshot: &StorageSnapshot,
        cancelled: &dyn Fn() -> bool,
        project: impl FnOnce(UsageRead<'_>) -> T,
    ) -> Result<T> {
        #[cfg(all(unix, feature = "nano-standby"))]
        let parked = self
            .suspended
            .as_ref()
            .and_then(|s| s.parked_for(&snapshot.session));
        let source = checked_snapshot(&mut self.snapshots, snapshot)?;
        #[cfg(all(unix, feature = "nano-standby"))]
        if let Some(parked) = parked
            && parked.revision() == snapshot.revision
            && let Some(writer) = self.writers.get(&snapshot.session)
            && let WriterSource::Conversation(backend) = &writer.backend
            && backend.matches_tip(snapshot)
            && source.is_verified_unchanged()?
        {
            ensure!(!cancelled(), "storage read canceled");
            return Ok(project(UsageRead::Resident(parked.usage())));
        }
        if let Some(usage) = source.source.projected_usage()? {
            ensure!(!cancelled(), "storage read canceled");
            return Ok(project(UsageRead::Pinned(usage)));
        }
        let id = snapshot.session.session_id;
        // A usage poll holds the service lock. Replaying every checkpoint
        // here prevents streaming commits from reaching the writer.
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(fold) =
            source.resident_conversation_fold(&self.writers, self.admission.as_deref())?
        {
            ensure!(!cancelled(), "storage read canceled");
            return Ok(project(UsageRead::Resident(&fold.usage)));
        }
        if source.source_is_unchanged()?
            && matches!(self.kind, BackendKind::Jsonl)
            && let Some(writer) = self.writers.get(&snapshot.session)
            && let Some((fold, head)) = writer.fold_at(snapshot.revision, &snapshot.content_sha256)
        {
            // The writer has already validated this exact prefix. A warm
            // snapshot's own descriptor is only a hint, and an external blob
            // can change without touching the journal.
            let dir = checked_path(&snapshot.session)?;
            if matches_source_and_blobs(&dir, self.kind, &head.stamps, &head.blobs).unwrap_or(false)
            {
                ensure!(!cancelled(), "storage read canceled");
                return Ok(project(UsageRead::Resident(&fold.usage)));
            }
        }
        Ok(project(UsageRead::Pinned(std::borrow::Cow::Owned(
            source.fold_usage(cancelled)?.into_snapshot(id),
        ))))
    }
}

enum UsageRead<'a> {
    Pinned(std::borrow::Cow<'a, SessionUsageSnapshot>),
    Resident(&'a proteus_session_semantics::UsageProjection),
}

impl StorageService {
    pub fn usage_summary(
        &self,
        snapshot: &StorageSnapshot,
        query: &UsageSummaryQuery,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<UsageSummary> {
        let _release = ReleaseEvicted;
        query.validate()?;
        let totals =
            lock_for_read(&self.state, cancelled)?.with_usage(snapshot, cancelled, |source| {
                match source {
                    UsageRead::Pinned(usage) => query.summarize(&usage.requests),
                    UsageRead::Resident(fold) => query.summarize(fold.requests()),
                }
            })?;
        ensure!(!cancelled(), "storage read canceled");
        Ok(totals)
    }
}

impl Writer {
    #[cfg(all(unix, feature = "private-conversation"))]
    fn conversation_fold(&self, snapshot: &StorageSnapshot) -> Option<&Fold> {
        let fold = self.fold.as_ref()?;
        let WriterSource::Conversation(source) = &self.backend else {
            return None;
        };
        (fold.revision() == snapshot.revision && source.matches_tip(snapshot)).then_some(fold)
    }

    // A matching prefix does not by itself establish that the source or its blobs are current.
    fn fold_at(
        &self,
        revision: StorageRevision,
        fingerprint: &str,
    ) -> Option<(&Fold, &catalog::WriterHead)> {
        let fold = self.fold.as_ref()?;
        let head = self.journal_head()?;
        (fold.revision() == revision && head.matches_fingerprint(fingerprint))
            .then_some((fold, head))
    }
}

pub(super) fn checked_snapshot<'a>(
    snapshots: &'a mut Snapshots,
    snapshot: &StorageSnapshot,
) -> Result<&'a mut SnapshotState> {
    let source = snapshots
        .get_mut(snapshot.snapshot_id.as_str())
        .context("snapshot handle expired or unknown")?;
    ensure!(
        source.identity == *snapshot,
        "snapshot identity/revision/fingerprint mismatch"
    );
    Ok(source)
}
