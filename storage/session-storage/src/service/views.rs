use super::*;
use crate::backend::PrefixHint;

#[derive(Clone)]
pub(super) struct PrefixCache {
    pub stamps: Arc<catalog::SourceStamp>,
    pub revision: StorageRevision,
    pub hint: PrefixHint,
    pub blob_digest: Option<catalog::durable::BlobStampDigest>,
}

impl PrefixCache {
    pub fn valid_at(&self, dir: &Path, stamps: &catalog::SourceStamp) -> bool {
        self.valid_at_with_cancellation(dir, stamps, &|| false)
    }

    pub(super) fn valid_at_with_cancellation(
        &self,
        dir: &Path,
        stamps: &catalog::SourceStamp,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        self.stamps.as_ref() == stamps
            && self.blob_digest.is_some_and(|digest| {
                catalog::durable::blob_stamps_with_cancellation(dir, cancelled)
                    .as_ref()
                    .map(catalog::durable::blob_stamp_digest)
                    == Some(digest)
            })
    }
}
/// Issue a new read handle for the caller's already chosen journal prefix.
pub(super) fn fresh_snapshot(
    session: SessionLocator,
    revision: StorageRevision,
    fingerprint: &str,
) -> StorageSnapshot {
    StorageSnapshot {
        session,
        snapshot_id: Uuid::new_v4().to_string(),
        revision,
        content_sha256: fingerprint.to_owned(),
    }
}

impl State {
    pub(super) fn prepare_snapshot(&mut self, session: SessionLocator) -> Result<SnapshotState> {
        let dir = self.checked_path(&session)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(&dir)? {
            let id = session.session_id;
            let (source, revision): (Box<dyn crate::backend::RecordSnapshot>, _) =
                if let Some(writer) = self.writers.get_mut(&session)
                    && let Some(fold) = &writer.fold
                {
                    (writer.backend.snapshot(&dir, id)?, fold.revision())
                } else {
                    let (source, fold) =
                        conversation::replay(&owner, id, &|| false, |fold, record| {
                            fold.apply_validated_owned(id, record)
                        })?;
                    (Box::new(source), fold.revision())
                };
            let identity = fresh_snapshot(session, revision, source.fingerprint());
            self.checked_path(&identity.session)?;
            return SnapshotState::new(identity, source, true, None);
        }
        let stamps = catalog::source_stamp(&dir, self.kind)?;
        let cached = self
            .prefixes
            .get(&session)
            .filter(|cache| cache.valid_at(&dir, &stamps));
        let descriptor = self.describe(&session)?;
        let kind = self.kind;
        let session_id = session.session_id;
        let warm = |cached: &PrefixCache| -> Result<_> {
            let source = kind
                .backend()
                .snapshot_warm(&dir, session_id, &cached.hint)?;
            ensure!(
                catalog::source_matches(&dir, kind, &cached.stamps)?,
                "journal changed during snapshot capture"
            );
            Ok((source, cached.revision))
        };
        let mut verified = false;
        let mut previous_boundary = None;
        let (mut source, revision) = if let Some(cached) = cached {
            warm(cached)?
        } else if let Some(writer) = self.writers.get(&session)
            && let (Some(fold), Some(head)) = (&writer.fold, &writer.head)
            && *head.stamps == stamps
            && catalog::durable::matches_blob_stamps(&dir, &head.blobs) == Some(true)
        {
            let prefix = PrefixCache {
                stamps: Arc::new(stamps),
                revision: fold.revision(),
                hint: head.prefix_hint(),
                blob_digest: Some(catalog::durable::blob_stamp_digest(&head.blobs)),
            };
            let summary = catalog::SessionListFacts::from_history(fold.validation.history())
                .with_descriptor(descriptor);
            catalog::durable::save(kind, &dir, &summary, &prefix, &head.blobs);
            self.remember_catalog_head(summary, &prefix);
            verified = true;
            warm(&prefix)?
        } else if let Some(cached) = self.load_catalog_head(&dir, &descriptor, &stamps) {
            warm(cached)?
        } else if matches!(kind, BackendKind::Sqlite)
            && let Some(indexed) = Sqlite::indexed_snapshot(&dir, session_id)?
        {
            verified = true;
            indexed
        } else {
            let blobs = catalog::durable::blob_stamps(&dir);
            let cut = self
                .prefixes
                .get(&session)
                .map(|cache| cache.revision.session_seq);
            let apply =
                |(state, boundary): &mut (Fold, Option<_>), record: JournalReadRecord, hash| {
                    state.apply_validated_replayed(session_id, record)?;
                    if let Some(hash) = hash {
                        *boundary = Some((state.revision(), hash));
                    }
                    Ok(())
                };
            let (source, (state, boundary)) =
                kind.replay_with_boundary(&dir, session_id, cut, apply)?;
            previous_boundary = boundary.or_else(|| {
                (cut == Some(0)).then(|| (StorageRevision::default(), crate::io::sha256_hex(b"")))
            });
            let revision = state.revision();
            // The canonical reader is already pinned. Only the bounded preview
            // and count are needed while rechecking and publishing its catalog.
            let catalog = blobs.map(|blobs| {
                let summary = catalog::SessionListFacts::from_history(state.validation.history())
                    .with_descriptor(descriptor);
                (blobs, summary)
            });
            drop(state);
            if let Some((blobs, summary)) = catalog
                && catalog::durable::matches_blob_stamps(&dir, &blobs) == Some(true)
                && catalog::source_matches(&dir, self.kind, &stamps)?
            {
                let prefix = PrefixCache {
                    stamps: Arc::new(stamps),
                    revision,
                    hint: PrefixHint {
                        extent: source.extent(),
                        fingerprint: source.fingerprint().to_owned(),
                    },
                    blob_digest: Some(catalog::durable::blob_stamp_digest(&blobs)),
                };
                self.save_catalog_head(&dir, summary, &prefix, &blobs);
            }
            verified = true;
            (source, revision)
        };
        let identity = fresh_snapshot(session, revision, source.fingerprint());
        source.reset()?;
        SnapshotState::new(identity, source, verified, previous_boundary)
    }
    pub(super) fn snapshot(&mut self, session: SessionLocator) -> Result<StorageSnapshot> {
        let prepared = self.prepare_snapshot(session)?;
        let identity = prepared.identity.clone();
        self.remember_snapshot(prepared);
        Ok(identity)
    }
    pub(super) fn remember_snapshot(&mut self, prepared: SnapshotState) {
        let id: Box<str> = prepared.identity.snapshot_id.as_str().into();
        self.snapshots.insert(id, prepared);
        if self.snapshots.len() > MAX_SNAPSHOTS {
            self.snapshots.pop_front();
        }
    }
    pub(super) fn read_model_context_before_turn(
        &mut self,
        snapshot: StorageSnapshot,
        turn_id: proteus_contracts::domain::TurnId,
    ) -> Result<SessionStorageResponse> {
        // Validate the caller's exact live handle before considering resident
        // state. A writer can be newer than an older pinned snapshot.
        let source = checked_snapshot(&mut self.snapshots, &snapshot)?;
        let verified = source.is_verified_unchanged()?;
        let observations = if verified
            && let Some(writer) = self.writers.get(&snapshot.session)
            && let Some((fold, _)) = writer.fold_at(snapshot.revision, &snapshot.content_sha256)
        {
            fold.model_context.before_turn(turn_id)
        } else {
            source.model_context_before_turn(turn_id)?
        }
        .context("model context requested outside the latest admitted turn")?;
        Ok(SessionStorageResponse::ModelContext { observations })
    }

    pub(super) fn read_usage(
        &mut self,
        snapshot: StorageSnapshot,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        let source = checked_snapshot(&mut self.snapshots, &snapshot)?;
        if let Some(usage) = source.source.projected_usage()? {
            ensure!(!cancelled(), "storage read canceled");
            return Ok(SessionStorageResponse::Usage { usage });
        }
        let source_unchanged = source.source_is_unchanged()?;
        let id = snapshot.session.session_id;
        if source_unchanged
            && matches!(self.kind, BackendKind::Jsonl)
            && let Some(writer) = self.writers.get(&snapshot.session)
            && let Some((fold, head)) = writer.fold_at(snapshot.revision, &snapshot.content_sha256)
        {
            // The writer has already validated this exact prefix. A warm
            // snapshot's own descriptor is only a hint, and an external blob
            // can change without touching the journal.
            let dir = checked_path(&snapshot.session)?;
            if head.matches_source(&dir, self.kind)
                && catalog::durable::matches_blob_stamps(&dir, &head.blobs) == Some(true)
            {
                ensure!(!cancelled(), "storage read canceled");
                return Ok(SessionStorageResponse::Usage {
                    usage: fold.usage.snapshot(id),
                });
            }
        }
        let usage = source.fold_usage(cancelled)?;
        Ok(SessionStorageResponse::Usage {
            usage: usage.into_snapshot(id),
        })
    }
    pub(super) fn get_snapshot(
        &mut self,
        snapshot: &StorageSnapshot,
    ) -> Result<&mut SnapshotState> {
        checked_snapshot(&mut self.snapshots, snapshot)
    }
}

impl Writer {
    // A matching prefix does not by itself establish that the source or its blobs are current.
    fn fold_at(
        &self,
        revision: StorageRevision,
        fingerprint: &str,
    ) -> Option<(&Fold, &catalog::WriterHead)> {
        let fold = self.fold.as_ref()?;
        let head = self.head.as_ref()?;
        (fold.revision() == revision && head.matches_fingerprint(fingerprint))
            .then_some((fold, head))
    }
}

fn checked_snapshot<'a>(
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
