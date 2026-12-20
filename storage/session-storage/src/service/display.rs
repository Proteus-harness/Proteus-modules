//! Capture display state in the same strict pass that validates its source.
use super::{catalog::durable::matches_source_and_blobs, *};
#[cfg(all(unix, feature = "private-conversation"))]
use crate::backend::RecordSnapshot;
use crate::display::{DisplayWriter, MAX_STAGING_BYTES, state_fits};
use proteus_contracts::contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES;

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<()> {
    ensure!(!cancelled(), "display snapshot capture canceled");
    Ok(())
}

// A refused stage disables the projection, never validation of the remaining rows.
fn stage_display(display: &mut Option<DisplayWriter>, record: &JournalRecord, at_end: bool) {
    if record.entry.kind().is_display_record()
        && let Some(writer) = display
        && ((at_end && writer.discards_terminal_history(record))
            || writer.push(record, at_end).is_err())
    {
        *display = None;
    }
}

struct PreparingWriter<'a>(&'a Mutex<State>);

impl Drop for PreparingWriter<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.lock() {
            state.preparing_writer = None;
        }
    }
}

impl State {
    fn publish_display(
        &mut self,
        prepared: Option<views::PreparedDisplay>,
    ) -> Result<SessionStorageResponse> {
        let projection = prepared.map(|(snapshot, state)| StorageDisplaySnapshot {
            snapshot: self.publish_snapshot(snapshot),
            state,
        });
        Ok(SessionStorageResponse::DisplaySnapshot { projection })
    }
}

impl StorageService {
    pub(super) fn open_display_snapshot(
        &self,
        session: SessionLocator,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        // Only one capture can use the remaining staging budget at a time.
        // While it runs, resident display stages can only be released or evicted.
        let _scan = lock_for_read(&self.display_scan, cancelled)?;
        let (descriptor, cut, budget, prepare_writer) = {
            let mut state = lock_for_read(&self.state, cancelled)?;
            let descriptor = state.describe(&session)?;
            // A large live Conversation will use canonical pages. Do not
            // replay and stage its entire journal just to refuse the display
            // envelope. An external change still requires the strict pass.
            #[cfg(all(unix, feature = "private-conversation"))]
            if let Some(writer) = state.writers.get(&session)
                && let Some(fold) = &writer.fold
                && let WriterSource::Conversation(source) = &writer.backend
                && fold.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES)
                && let Some(dir) = descriptor.local_path.as_deref()
                && let Some(owner) = conversation::owner(dir)?
                && source.verified_owner(&owner)
            {
                check_cancelled(cancelled)?;
                return state.publish_display(None);
            }
            #[cfg(all(unix, feature = "private-conversation"))]
            if let Some(saved) = &state.admission
                && let Some(dir) = descriptor.local_path.as_deref()
                && let Some(owner) = conversation::owner(dir)?
                && saved.oversized_display(&owner)
            {
                check_cancelled(cancelled)?;
                return state.publish_display(None);
            }
            let cut = state
                .prefixes
                .get(&session)
                .map(|cache| cache.revision.session_seq);
            let staged: u64 = state
                .snapshots
                .values()
                .filter_map(|snapshot| snapshot.display.as_ref())
                .map(|display| display.bytes)
                .sum();
            let prepare_writer =
                matches!(self.kind, BackendKind::Jsonl) && state.needs_suspended_writer(&session);
            // A writer with its own SQLite recovery boundary does not need the
            // display projection to reconstruct execution state.
            #[cfg(all(unix, feature = "private-conversation"))]
            let prepare_writer = prepare_writer
                && !descriptor
                    .local_path
                    .as_deref()
                    .and_then(|dir| conversation::owner(dir).ok().flatten())
                    .and_then(|owner| conversation::open_tail(&owner).ok())
                    .is_some_and(|tail| tail.has_working_state());
            if prepare_writer {
                state.preparing_writer = Some(session.clone());
            }
            (
                descriptor,
                cut,
                MAX_STAGING_BYTES.saturating_sub(staged),
                prepare_writer,
            )
        };
        let _clear_preparation = prepare_writer.then(|| PreparingWriter(&self.state));
        let dir = descriptor
            .local_path
            .clone()
            .context("missing local session path")?;
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(&dir)? {
            return self.open_conversation_display(
                session,
                &owner,
                budget,
                prepare_writer,
                cancelled,
            );
        }
        if matches!(self.kind, BackendKind::Sqlite)
            && let Some((source, state, display)) =
                Sqlite::indexed_display(&dir, session.session_id, budget, cancelled)?
        {
            if state_fits(&state) {
                let identity = views::fresh_snapshot(
                    session.clone(),
                    state.conversation.revision,
                    source.fingerprint(),
                );
                let snapshot = SnapshotState::new(identity, source, true, None)?;
                let prepared = snapshot.project(state, display);
                let mut service = lock_for_read(&self.state, cancelled)?;
                checked_path(&session)?;
                return service.publish_display(Some(prepared));
            }
        }
        let stamps = catalog::source_stamp(&dir, self.kind)?;
        if matches!(self.kind, BackendKind::Jsonl)
            && let Some((prepared, prefix)) =
                display_checkpoint::project(&dir, &session, &stamps, budget, cancelled)
        {
            let mut state = lock_for_read(&self.state, cancelled)?;
            checked_path(&session)?;
            if prefix.valid_at(&dir, &stamps, cancelled)
                && catalog::source_matches(&dir, self.kind, &stamps)?
            {
                return state.publish_display(Some(prepared));
            }
        }
        let blobs = catalog::durable::blob_stamps(&dir);
        check_cancelled(cancelled)?;
        let initialize = |writer| {
            let state = Fold {
                model_context: if prepare_writer {
                    Default::default()
                } else {
                    proteus_session_semantics::ModelContextProjection::current_only()
                },
                ..Fold::default()
            };
            (state, None, writer)
        };
        let apply =
            |(state, previous_boundary, display): &mut (Fold, Option<_>, Option<DisplayWriter>),
             record: JournalReadRecord,
             boundary,
             at_end: bool|
             -> Result<()> {
                check_cancelled(cancelled)?;
                state.apply_replayed(session.session_id, record, |record| {
                    stage_display(display, record, at_end)
                })?;
                if let Some(hash) = boundary {
                    *previous_boundary = Some((state.revision(), hash));
                }
                Ok(())
            };
        let (source, (state, previous_boundary, mut display)) = match self.kind {
            BackendKind::Jsonl if !cfg!(unix) => {
                let mut source = self.kind.backend().snapshot(&dir, session.session_id)?;
                let version = source.source_version()?;
                let writer = DisplayWriter::new(budget, Some(source.extent()));
                let mut staged = initialize(writer);
                if !source.try_visit_rows(cut, &mut |record, hash| {
                    apply(&mut staged, record.into(), hash, false)
                })? {
                    staged = crate::backend::replay_records_with(
                        source.as_mut(),
                        cut,
                        staged,
                        &|fold, record, hash, _| apply(fold, record, hash, false),
                    )?;
                }
                if source.source_version()? != version {
                    source.verify_fixed_prefix()?;
                }
                (source, staged)
            }
            _ => self.kind.replay_projected::<_, true>(
                &dir,
                session.session_id,
                cut,
                |extent| initialize(DisplayWriter::new(budget, extent)),
                apply,
            )?,
        };
        check_cancelled(cancelled)?;
        if let Some(writer) = &mut display {
            writer.finish_checkpoint_comparisons();
        }
        let previous_boundary = views::finish_replay_boundary(previous_boundary, cut);
        let identity =
            views::fresh_snapshot(session.clone(), state.revision(), source.fingerprint());
        let head = blobs.map(|blobs| {
            let prefix =
                catalog::PrefixCache::replayed(stamps, identity.revision, source.as_ref(), &blobs);
            let summary =
                catalog::SessionListFacts::from_writer(&state).with_descriptor(descriptor);
            (prefix, summary, blobs)
        });
        let suspended = if prepare_writer && head.is_some() {
            suspended::StagedFold::capture(&dir, &state).map(|fold| (fold, source.read_hash()))
        } else {
            None
        };
        let prepared = (|| -> Result<_> {
            let Some(display) =
                display.and_then(|writer| writer.finish_projection(identity.revision))
            else {
                return Ok(None);
            };
            if state.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES) {
                return Ok(None);
            }
            let state = state.into_resume(session.session_id);
            if !state_fits(&state) {
                return Ok(None);
            }
            let snapshot = SnapshotState::new(identity, source, true, previous_boundary)?;
            Ok(Some(snapshot.project(state, display)))
        })()?;

        let mut state = lock_for_read(&self.state, cancelled)?;
        // Deletion may retire this locator while the fixed-prefix replay runs.
        checked_path(&session)?;
        if let Some((prefix, summary, blobs)) = head
            && matches_source_and_blobs(&dir, self.kind, &prefix.stamps, &blobs)?
        {
            state.save_catalog_head(&dir, summary, prefix.clone(), &blobs);
            if matches!(self.kind, BackendKind::Jsonl)
                && let Some((_, resume)) = &prepared
            {
                display_checkpoint::save(&dir, &session, &prefix, resume);
            }
            if let Some((fold, hash)) = suspended {
                let verified = catalog::WriterHead {
                    stamps: Box::new((*prefix.stamps).clone()),
                    blobs,
                    extent: prefix.hint.extent,
                    hash,
                };
                state.offer_suspended_writer(fold.bind(session.clone(), Box::new(verified)));
            }
        }
        check_cancelled(cancelled)?;
        state.publish_display(prepared)
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    fn open_conversation_display(
        &self,
        session: SessionLocator,
        owner: &control::ConversationOwner,
        budget: u64,
        prepare_writer: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        let id = session.session_id;
        let mut display = DisplayWriter::new(budget, None);
        let observed = cache::SourceFiles::observe(owner);
        let (mut source, mut fold) =
            conversation::replay(owner, id, cancelled, |fold, record, head| {
                // A display-only fold is consumed by into_resume. As with
                // JSONL, skip copying all observations at each TurnOpened.
                // Writer admission must still support before-turn reads.
                if record.session_seq == 1 && !prepare_writer {
                    fold.model_context =
                        proteus_session_semantics::ModelContextProjection::current_only();
                }
                fold.apply_replayed(id, record.into(), |record| {
                    stage_display(&mut display, record, record.session_seq == head.session_seq)
                })
            })?;
        let revision = fold.revision();
        // An oversized replay can move into the admission slot instead of
        // producing a display state. Decide before handing off that fold.
        if fold.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES) {
            display = None;
        }
        // A display can exceed its staging budget while the verified working
        // state still fits. Preserve admission independently of display paging.
        let admission = prepare_writer
            .then(|| source.stage_writer(owner, &mut fold, observed.as_ref()))
            .flatten();
        let prepared = display
            .and_then(|writer| writer.finish_projection(revision))
            .and_then(move |display| {
                let state = fold.into_resume(id);
                if !state_fits(&state) {
                    return None;
                }
                // Display paging now uses its own stage. Both SQLite read
                // transactions stay pinned for canonical reads.
                if display.bytes >= SESSION_STORAGE_PAGE_BYTE_BUDGET as u64 {
                    source.release_scan_caches();
                }
                Some((source, state, display))
            });
        // Only the completed replay has a verified tail. The provisional
        // page cannot create a writer checkpoint. Keep disk I/O outside the lock.
        if revision.session_seq >= 128
            && let Some(saved) = &admission
            && observed.is_some()
            && observed == cache::SourceFiles::observe(owner)
        {
            check_cancelled(cancelled)?;
            checked_path(&session)?;
            saved.seed_checkpoint();
        }
        let mut service = lock_for_read(&self.state, cancelled)?;
        checked_path(&session)?;
        if admission.is_some() {
            service.admission = admission;
        }
        let Some((source, state, display)) = prepared else {
            return service.publish_display(None);
        };
        let identity = views::fresh_snapshot(session, revision, source.fingerprint());
        service.cache_source = observed.and_then(|files| files.verified(&identity, owner));
        let snapshot = SnapshotState::new(identity, Box::new(source), true, None)?;
        service.publish_display(Some(snapshot.project(state, display)))
    }
}
