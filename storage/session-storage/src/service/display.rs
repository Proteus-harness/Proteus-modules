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

// Only short, wide, all-mutation imports are candidates. Store each Append
// envelope and its range in the strict fold, never a second copy of the rows.
#[cfg(all(unix, feature = "private-conversation"))]
struct DeferredAppend {
    envelope: JournalRecord,
    start: usize,
    end: usize,
}

#[cfg(all(unix, feature = "private-conversation"))]
impl DeferredAppend {
    fn candidate_head(sequence: u64, history_revision: u64) -> bool {
        (2..=16).contains(&sequence) && sequence == history_revision
    }

    fn candidate_tail(
        base: StorageRevision,
        tail: &record_store::sqlite_conversation::CanonicalSnapshot,
    ) -> Option<StorageRevision> {
        use proteus_contracts::contracts::session_storage::SESSION_STORAGE_PAGE_BYTE_BUDGET;
        let head = tail.head();
        // The length hint covers the live tail, not the sealed donor. Never
        // use it for an existing prefix or close to the paging threshold.
        (base.session_seq == 0
            && Self::candidate_head(head.session_seq, head.history_revision)
            && matches!(
                tail.tail_bytes_at_least(2 * SESSION_STORAGE_PAGE_BYTE_BUDGET, 16),
                Ok(true)
            )
            && matches!(
                tail.tail_bytes_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES, 16),
                Ok(false)
            ))
        .then_some(StorageRevision {
            session_seq: head.session_seq,
            history_revision: head.history_revision,
        })
    }

    fn capture(fold: &Fold, record: &JournalRecord, head: StorageRevision) -> Option<Self> {
        use proteus_contracts::contracts::session_storage::SESSION_STORAGE_PAGE_BYTE_BUDGET;
        use proteus_contracts::storage::journal::{HistoryMutated, HistoryMutationKind};
        if !Self::candidate_head(head.session_seq, head.history_revision) {
            return None;
        }
        let JournalEntry::HistoryMutated(change) = &record.entry else {
            return None;
        };
        if change.mutation != HistoryMutationKind::Append
            || change.compaction.is_some()
            || !change.tool_results.is_empty()
        {
            return None;
        }

        // Do not defer tiny imports, and flush before the fold could spill a
        // pending range to disk. A late replacement then costs no extra reads.
        let remaining = SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES
            - fold.payload_bytes_up_to(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES);
        let left = crate::fold::remaining_payload_bytes(&change.messages, remaining);
        if left == 0
            || (record.session_seq == 1 && remaining - left < SESSION_STORAGE_PAGE_BYTE_BUDGET / 2)
        {
            return None;
        }
        let start = fold.validation.history().len();
        Some(Self {
            envelope: JournalRecord {
                entry: JournalEntry::HistoryMutated(HistoryMutated {
                    messages: Vec::new(),
                    compaction: None,
                    tool_results: Vec::new(),
                    ..*change
                }),
                ..*record
            },
            start,
            end: start.checked_add(change.messages.len())?,
        })
    }

    fn flush(
        pending: &mut Vec<Self>,
        history: &[CanonicalMessage],
        display: &mut Option<DisplayWriter>,
        at_end: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let count = pending.len();
        for (i, row) in pending.drain(..).enumerate() {
            ensure!(!cancelled(), "Conversation read canceled");
            if let Some(writer) = display
                && !matches!(
                    writer.push_replayed_append(
                        &row.envelope,
                        &history[row.start..row.end],
                        at_end && i + 1 == count,
                    ),
                    Ok(true)
                )
            {
                *display = None;
            }
        }
        Ok(())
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
        #[cfg(all(unix, feature = "private-conversation"))]
        let probe_working;
        let (descriptor, cut, budget, prepare_writer, _defer_appends) = {
            let mut state = lock_for_read(&self.state, cancelled)?;
            let descriptor = state.describe(&session)?;
            // A large live Conversation will use canonical pages. Do not
            // replay and stage its entire journal just to refuse the display
            // envelope. An external change still requires the strict pass.
            #[cfg(all(unix, feature = "private-conversation"))]
            let oversized = state
                .writers
                .get(&session)
                .and_then(|w| w.fold.as_ref())
                .is_some_and(|f| f.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES));
            #[cfg(all(unix, feature = "nano-standby"))]
            let oversized = oversized
                || state
                    .parked(&session)
                    .is_some_and(crate::fold::Parked::oversized_display);
            #[cfg(all(unix, feature = "private-conversation"))]
            if oversized
                && let Some(writer) = state.writers.get(&session)
                && let WriterSource::Conversation(source) = &writer.backend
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
            let (prepare_writer, defer_appends) = if prepare_writer {
                let tail = descriptor
                    .local_path
                    .as_deref()
                    .and_then(|dir| conversation::owner(dir).ok().flatten())
                    .and_then(|owner| {
                        conversation::open_tail(&owner)
                            .ok()
                            .map(|tail| (owner.source_revision, tail))
                    });
                // A large journal may now contain a *small* conversation
                // after a replace. Length only routes the checkpoint probe.
                let working = tail
                    .as_ref()
                    .is_some_and(|(_, tail)| tail.has_working_state());
                probe_working = working
                    && !state.writers.contains_key(&session)
                    && tail
                        .as_ref()
                        .is_some_and(|(_, tail)| conversation::heavyweight_tail(tail));
                (
                    !working,
                    tail.as_ref()
                        .and_then(|&(base, ref tail)| DeferredAppend::candidate_tail(base, tail)),
                )
            } else {
                probe_working = false;
                (false, None)
            };
            #[cfg(not(all(unix, feature = "private-conversation")))]
            let defer_appends: Option<StorageRevision> = None;
            if prepare_writer {
                state.preparing_writer = Some(session.clone());
            }
            (
                descriptor,
                cut,
                MAX_STAGING_BYTES.saturating_sub(staged),
                prepare_writer,
                defer_appends,
            )
        };
        let _clear_preparation = prepare_writer.then(|| PreparingWriter(&self.state));
        let dir = descriptor
            .local_path
            .clone()
            .context("missing local session path")?;
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(&dir)? {
            // OpenSnapshot would restore this same checkpoint immediately
            // after a refused projection. Do it once, outside the service lock.
            // Only decline a display, never serve display records from a fold.
            check_cancelled(cancelled)?;
            if probe_working
                && let Some((mut snapshot, mut saved)) = conversation::load_checkpoint(&owner)
            {
                check_cancelled(cancelled)?;
                saved.page_history(&mut snapshot);
                let mut state = lock_for_read(&self.state, cancelled)?;
                if !state.writers.contains_key(&session)
                    && conversation::owner(&checked_path(&session)?)?.as_ref() == Some(&owner)
                    && saved.oversized_display(&owner)
                {
                    check_cancelled(cancelled)?;
                    state.admission = Some(saved);
                    return state.publish_display(None);
                }
            }
            return self.open_conversation_display(
                session,
                &owner,
                budget,
                prepare_writer,
                _defer_appends,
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
        defer_appends: Option<StorageRevision>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        let id = session.session_id;
        let mut display = DisplayWriter::new(budget, None);
        let observed = cache::SourceFiles::observe(owner);
        let (mut source, mut fold) = if let Some(hint) = defer_appends
            && owner.source_revision.session_seq == 0
        {
            replay_deferred_display(owner, id, &mut display, prepare_writer, hint, cancelled)?
        } else {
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
            })?
        };
        let revision = fold.revision();
        // An oversized replay can move into the admission slot instead of
        // producing a display state. Decide before handing off that fold.
        if fold.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES) {
            display = None;
        }
        // A display can exceed its staging budget while the verified working
        // state still fits. Preserve admission independently of display paging.
        let admission = (prepare_writer
            && !(display.is_none()
                && defer_appends.is_some()
                && suspended::StagedFold::conversation_cannot_fit(&fold)))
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

// Keep the ordinary callback and serializer out of this optional import
// route, including the one-mutation case and a source whose hint is absent.
#[cfg(all(unix, feature = "private-conversation"))]
#[inline(never)]
fn replay_deferred_display(
    owner: &control::ConversationOwner,
    id: SessionId,
    display: &mut Option<DisplayWriter>,
    prepare_writer: bool,
    hint: StorageRevision,
    cancelled: &dyn Fn() -> bool,
) -> Result<(conversation::ConversationSnapshot, Fold)> {
    use proteus_contracts::contracts::session_storage::SESSION_STORAGE_PAGE_BYTE_BUDGET;

    let mut defer = true;
    let mut pending = Vec::new();
    let result = conversation::replay(owner, id, cancelled, |fold, record, head| {
        if record.session_seq == 1 {
            // The actual pin can differ from the advisory probe. Retain the
            // ordinary staging route when the tail advanced in between.
            defer = head == hint;
            if !prepare_writer {
                fold.model_context =
                    proteus_session_semantics::ModelContextProjection::current_only();
            }
        }
        if defer && display.is_some() {
            if let Some(append) = DeferredAppend::capture(fold, &record, head) {
                fold.apply_replayed(id, record.into(), |_| {})?;
                pending.push(append);
                return Ok(());
            }
            // A checkpoint, replacement or paging could change the prefix.
            // Materialize its ordinary byte representation first.
            defer = false;
            DeferredAppend::flush(
                &mut pending,
                fold.validation.history(),
                display,
                false,
                cancelled,
            )?;
        }
        fold.apply_replayed(id, record.into(), |record| {
            stage_display(display, record, record.session_seq == head.session_seq)
        })
    })?;
    if !pending.is_empty() {
        // The complete strictly validated replay kept only Appends. Its
        // canonical pages already contain the same data, and this lower
        // bound activates the display stage's existing discard criterion.
        if result.1.payload_at_least(SESSION_STORAGE_PAGE_BYTE_BUDGET) {
            *display = None;
        } else {
            DeferredAppend::flush(
                &mut pending,
                result.1.validation.history(),
                display,
                true,
                cancelled,
            )?;
        }
    }
    Ok(result)
}

#[cfg(all(test, unix, feature = "private-conversation"))]
#[test]
fn deferred_appends_keep_exact_rows_when_a_later_replacement_needs_the_stage() {
    use proteus_contracts::{
        domain::{new_record_id, new_session_id, new_thread_id},
        model_standard::MessageRole,
        storage::journal::{HistoryMutated, HistoryMutationKind},
    };

    let id = new_session_id();
    let thread = new_thread_id();
    let records = [
        (HistoryMutationKind::Append, "первый\n".repeat(188_000)),
        (HistoryMutationKind::Append, "a second append".into()),
        (HistoryMutationKind::Replace, "the replacement".into()),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (mutation, text))| JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        session_id: id,
        record_id: new_record_id(),
        session_seq: i as u64 + 1,
        timestamp_ms: i as i64 + 10,
        execution_id: None,
        thread_id: Some(thread),
        turn_id: None,
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: i as u64,
            new_revision: i as u64 + 1,
            mutation,
            messages: vec![CanonicalMessage::text(MessageRole::Assistant, text)],
            compaction: None,
            tool_results: Vec::new(),
        }),
    })
    .collect::<Vec<_>>();
    let head = StorageRevision {
        session_seq: 3,
        history_revision: 3,
    };
    let mut fold = Fold::default();
    let mut deferred = DisplayWriter::new(MAX_STAGING_BYTES, None);
    let mut ordinary = DisplayWriter::new(MAX_STAGING_BYTES, None);
    let mut pending = Vec::new();
    for row in &records[..2] {
        let captured = DeferredAppend::capture(&fold, row, head).unwrap();
        pending.push(captured);
        fold.apply_replayed(id, row.clone().into(), |actual| {
            stage_display(&mut ordinary, actual, false)
        })
        .unwrap();
    }
    let replace = &records[2];
    assert!(DeferredAppend::capture(&fold, replace, head).is_none());
    DeferredAppend::flush(
        &mut pending,
        fold.validation.history(),
        &mut deferred,
        false,
        &|| false,
    )
    .unwrap();
    fold.apply_replayed(id, replace.clone().into(), |actual| {
        stage_display(&mut ordinary, actual, true);
        stage_display(&mut deferred, actual, true);
    })
    .unwrap();
    let mut ordinary = ordinary.unwrap().finish_projection(head).unwrap();
    let mut deferred = deferred.unwrap().finish_projection(head).unwrap();
    assert_eq!(ordinary.bytes, deferred.bytes);
    assert_eq!(
        ordinary.page(3, 0, 10, &|| false).unwrap(),
        deferred.page(3, 0, 10, &|| false).unwrap()
    );
}

#[cfg(all(test, unix, feature = "private-conversation"))]
#[test]
fn display_append_hint_only_uses_an_unsealed_tail_in_the_bounded_size_band() {
    use crate::tests::{Fixture, text};
    use proteus_contracts::domain::new_record_id;
    use proteus_contracts::storage::journal::{HistoryMutated, HistoryMutationKind};
    use record_store::sqlite_conversation::{CanonicalAppend, CanonicalRevision, CanonicalWriter};

    const MIB: usize = 1024 * 1024;
    for sealed in [false, true] {
        let mut fixture = Fixture::new(BackendKind::Jsonl);
        if sealed {
            fixture.append(vec![text("sealed prefix")]);
        }
        fixture
            .service
            .execute(SessionStorageRequest::ReleaseWriter {
                lease: fixture.lease.clone(),
            })
            .unwrap();
        let id = fixture.descriptor.session.session_id;
        let dir = fixture.descriptor.local_path.as_deref().unwrap();
        if !sealed {
            // A legacy writer without commits has not materialized its file.
            std::fs::File::create_new(dir.join(crate::backend::JSONL_JOURNAL_FILE)).unwrap();
        }
        activate_conversation(dir, id).unwrap();
        let owner = conversation::owner(dir).unwrap().unwrap();
        let base = owner.source_revision;
        assert_eq!(base.session_seq, u64::from(sealed));
        let mut writer = CanonicalWriter::open(
            &owner.root,
            &prepared::carrier(&owner.launch),
            base.session_seq,
        )
        .unwrap();
        let mut previous = writer.head().unwrap();
        let mut total = 0;
        for (i, bytes) in [4, 2, 2, 4, 4, 4, 4, 4, 4].into_iter().enumerate() {
            let current = CanonicalRevision {
                session_seq: previous.session_seq + 1,
                history_revision: previous.history_revision + 1,
            };
            let mut row = JournalRecord {
                schema_version: JOURNAL_SCHEMA_VERSION,
                record_id: new_record_id(),
                session_id: id,
                session_seq: current.session_seq,
                timestamp_ms: i as i64 + 100,
                execution_id: None,
                thread_id: None,
                turn_id: None,
                entry: JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision: previous.history_revision,
                    new_revision: current.history_revision,
                    mutation: HistoryMutationKind::Append,
                    messages: vec![text("")],
                    compaction: None,
                    tool_results: vec![],
                }),
            };
            let padding = bytes * MIB - serde_json::to_vec(&row).unwrap().len();
            let JournalEntry::HistoryMutated(change) = &mut row.entry else {
                unreachable!()
            };
            change.messages[0] = text(&"x".repeat(padding));
            let body = serde_json::to_vec(&row).unwrap();
            assert_eq!(body.len(), bytes * MIB);
            writer
                .append(CanonicalAppend {
                    previous,
                    current,
                    record_id: row.record_id,
                    body: &body,
                })
                .unwrap();
            previous = current;
            total += bytes;
            if matches!(total, 6 | 8 | 28 | 32) {
                let tail = conversation::open_tail(&owner).unwrap();
                let expected = (!sealed && (8..32).contains(&total)).then_some(StorageRevision {
                    session_seq: current.session_seq,
                    history_revision: current.history_revision,
                });
                assert_eq!(
                    DeferredAppend::candidate_tail(base, &tail),
                    expected,
                    "sealed={sealed}, logical tail={total} MiB"
                );
            }
            if sealed && total == 8 {
                break;
            }
        }
    }
}
