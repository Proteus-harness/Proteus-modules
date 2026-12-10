//! Capture display state in the same strict pass that validates its source.
use super::*;
use crate::backend::RecordSnapshot;
use crate::display::{DisplayWriter, MAX_STAGING_BYTES, state_fits};
use proteus_contracts::{
    contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES,
    model_standard::{CanonicalMessage, ContentPart},
};
use std::{
    sync::{MutexGuard, TryLockError},
    thread,
    time::Duration,
};

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<()> {
    ensure!(!cancelled(), "display snapshot capture canceled");
    Ok(())
}

struct PreparingWriter<'a>(&'a Mutex<State>);

impl Drop for PreparingWriter<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.lock() {
            state.preparing_writer = None;
        }
    }
}

pub(super) fn lock_for_read<'a, T>(
    mutex: &'a Mutex<T>,
    cancelled: &dyn Fn() -> bool,
) -> Result<MutexGuard<'a, T>> {
    loop {
        ensure!(!cancelled(), "storage read canceled");
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => bail!("storage read lock poisoned"),
            // The process cancellation flag cannot wake a blocked mutex waiter.
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn text_reaches_page_budget(record: &JournalRecord) -> bool {
    let JournalEntry::HistoryMutated(change) = &record.entry else {
        return false;
    };
    if change.new_revision != 1 {
        return false;
    }
    let mut remaining = SESSION_STORAGE_PAGE_BYTE_BUDGET;
    // Every Text value here is serialized in the staged row. JSON escaping
    // can only increase its byte count, so this is a sufficient lower bound.
    for part in change.messages.iter().flat_map(|message| &message.parts) {
        if let ContentPart::Text { text } = &part.payload {
            remaining = remaining.saturating_sub(text.len());
            if remaining == 0 {
                return true;
            }
        }
    }
    false
}

// Every canonical Text is serialized as UTF-8 or an escape at least as
// long. Raw text alone can prove overflow, but never prove that state fits.
fn history_text_exceeds_display_state_budget(messages: &[CanonicalMessage]) -> bool {
    messages
        .iter()
        .flat_map(|message| &message.parts)
        .try_fold(
            SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES,
            |remaining, part| match &part.payload {
                ContentPart::Text { text } => remaining.checked_sub(text.len()),
                _ => Some(remaining),
            },
        )
        .is_none()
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
            return self.open_conversation_display(session, &owner, budget, cancelled);
        }
        if matches!(self.kind, BackendKind::Sqlite)
            && let Some((source, fold, display)) =
                Sqlite::indexed_display(&dir, session.session_id, budget, cancelled)?
        {
            let state = fold.into_resume(session.session_id);
            if state_fits(&state) {
                let identity = StorageSnapshot {
                    session: session.clone(),
                    snapshot_id: Uuid::new_v4().to_string(),
                    revision: state.conversation.revision,
                    content_sha256: source.fingerprint().to_owned(),
                };
                let mut snapshot = SnapshotState::new(identity.clone(), source, true, None)?;
                snapshot.display = Some(display);
                let mut service = lock_for_read(&self.state, cancelled)?;
                service.checked_path(&session)?;
                service.remember_snapshot(snapshot);
                return Ok(SessionStorageResponse::DisplaySnapshot {
                    projection: Some(StorageDisplaySnapshot {
                        snapshot: identity,
                        state,
                    }),
                });
            }
        }
        let stamps = catalog::source_stamp(&dir, self.kind)?;
        if matches!(self.kind, BackendKind::Jsonl)
            && let Some((snapshot, projection, prefix)) =
                display_checkpoint::project(&dir, &session, &stamps, budget, cancelled)
        {
            let mut state = lock_for_read(&self.state, cancelled)?;
            state.checked_path(&session)?;
            if prefix.valid_at_with_cancellation(&dir, &stamps, cancelled)
                && catalog::source_matches(&dir, self.kind, &stamps)?
            {
                state.remember_snapshot(snapshot);
                return Ok(SessionStorageResponse::DisplaySnapshot {
                    projection: Some(projection),
                });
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
             replay_source: Option<&dyn RecordSnapshot>|
             -> Result<()> {
                check_cancelled(cancelled)?;
                state.apply_display_read(session.session_id, record, |record| {
                    if record.entry.kind().is_display_record()
                        && let Some(writer) = display
                        && ((record.session_seq == 1
                            && replay_source.is_some_and(|source| source.at_pinned_end())
                            && text_reaches_page_budget(record))
                            || writer.push(record).is_err())
                    {
                        *display = None;
                    }
                })?;
                if let Some(hash) = boundary {
                    *previous_boundary = Some((state.revision(), hash));
                }
                Ok(())
            };
        let (source, (state, previous_boundary, display)) = match self.kind {
            BackendKind::Jsonl if cfg!(unix) => Jsonl::replay_snapshot_with(
                &dir,
                session.session_id,
                cut,
                |extent| initialize(DisplayWriter::for_jsonl(budget, extent)),
                |fold, record, hash, source| apply(fold, record, hash, Some(source)),
            )?,
            BackendKind::Sqlite => Sqlite::replay_snapshot_owned(
                &dir,
                session.session_id,
                cut,
                || initialize(DisplayWriter::new(budget)),
                |fold, record, hash| apply(fold, record.into(), hash, None),
            )?,
            BackendKind::Jsonl => {
                let mut source = self.kind.backend().snapshot(&dir, session.session_id)?;
                let version = source.source_version()?;
                let writer = DisplayWriter::for_jsonl(budget, source.extent());
                let mut staged = initialize(writer);
                if !source.try_visit_rows(cut, &mut |record, hash| {
                    apply(&mut staged, record.into(), hash, None)
                })? {
                    let mut line = Vec::new();
                    let mut cache = crate::codec::ReplayReadCache::default();
                    while let Some(record) = source.next_replaying(&mut line, &mut cache)? {
                        let boundary = (cut == Some(record.session_seq)).then(|| {
                            source.remember_page_boundary(record.session_seq);
                            source.consumed_fingerprint()
                        });
                        apply(&mut staged, record, boundary, None)?;
                    }
                }
                if source.source_version()? != version {
                    source.verify_fixed_prefix()?;
                }
                (source, staged)
            }
        };
        check_cancelled(cancelled)?;
        let previous_boundary = previous_boundary.or_else(|| {
            (cut == Some(0)).then(|| (StorageRevision::default(), crate::io::sha256_hex(b"")))
        });
        let identity = StorageSnapshot {
            session: session.clone(),
            snapshot_id: Uuid::new_v4().to_string(),
            revision: state.revision(),
            content_sha256: source.fingerprint().to_owned(),
        };
        let head = blobs.map(|blobs| {
            let prefix = views::PrefixCache {
                stamps: Box::new(stamps),
                revision: identity.revision,
                hint: crate::backend::PrefixHint {
                    extent: source.extent(),
                    fingerprint: identity.content_sha256.clone(),
                },
                blob_digest: Some(catalog::durable::blob_stamp_digest(&blobs)),
            };
            let summary = catalog::SessionListFacts::from_history(state.validation.history())
                .with_descriptor(descriptor);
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
            if display.bytes >= SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES as u64
                && history_text_exceeds_display_state_budget(state.validation.history())
            {
                return Ok(None);
            }
            let state = state.into_resume(session.session_id);
            if !state_fits(&state) {
                return Ok(None);
            }
            let mut snapshot =
                SnapshotState::new(identity.clone(), source, true, previous_boundary)?;
            snapshot.display = Some(display);
            let projection = StorageDisplaySnapshot {
                snapshot: identity,
                state,
            };
            Ok(Some((snapshot, projection)))
        })()?;

        let mut state = lock_for_read(&self.state, cancelled)?;
        // Deletion may retire this locator while the fixed-prefix replay runs.
        state.checked_path(&session)?;
        if let Some((prefix, summary, blobs)) = head
            && catalog::source_matches(&dir, self.kind, &prefix.stamps)?
            && catalog::durable::matches_blob_stamps(&dir, &blobs) == Some(true)
        {
            state.save_catalog_head(&dir, summary, &prefix, &blobs);
            if matches!(self.kind, BackendKind::Jsonl)
                && let Some((_, projection)) = &prepared
            {
                display_checkpoint::save(&dir, &session, &prefix, &projection.state);
            }
            if let Some((fold, hash)) = suspended {
                let verified = catalog::WriterHead {
                    stamps: prefix.stamps,
                    blobs,
                    extent: prefix.hint.extent,
                    hash,
                };
                state.offer_suspended_writer(fold.bind(session.clone(), verified));
            }
        }
        check_cancelled(cancelled)?;
        let projection = prepared.map(|(snapshot, projection)| {
            state.remember_snapshot(snapshot);
            projection
        });
        Ok(SessionStorageResponse::DisplaySnapshot { projection })
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    fn open_conversation_display(
        &self,
        session: SessionLocator,
        owner: &control::ConversationOwner,
        budget: u64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        let id = session.session_id;
        let mut display = DisplayWriter::new(budget);
        let (source, fold) = conversation::replay(owner, id, cancelled, |fold, record| {
            fold.apply_display_read(id, record.into(), |record| {
                if record.entry.kind().is_display_record()
                    && let Some(writer) = &mut display
                    && writer.push(record).is_err()
                {
                    display = None;
                }
            })
        })?;
        let mut service = lock_for_read(&self.state, cancelled)?;
        service.checked_path(&session)?;
        let revision = fold.revision();
        let Some(display) = display.and_then(|writer| writer.finish_projection(revision)) else {
            return Ok(SessionStorageResponse::DisplaySnapshot { projection: None });
        };
        let state = fold.into_resume(id);
        if !state_fits(&state) {
            return Ok(SessionStorageResponse::DisplaySnapshot { projection: None });
        }
        let identity = StorageSnapshot {
            session,
            snapshot_id: Uuid::new_v4().to_string(),
            revision,
            content_sha256: source.fingerprint().to_owned(),
        };
        let mut snapshot = SnapshotState::new(identity.clone(), Box::new(source), true, None)?;
        snapshot.display = Some(display);
        service.remember_snapshot(snapshot);
        Ok(SessionStorageResponse::DisplaySnapshot {
            projection: Some(StorageDisplaySnapshot {
                snapshot: identity,
                state,
            }),
        })
    }
}
