//! Metadata-invalidated bounded catalog cache; never used to authorize execution.
use super::*;
use crate::backend::PrefixHint;
use hashlink::LinkedHashMap;
#[cfg(test)]
use proteus_contracts::model_standard::CanonicalMessage;
use std::{borrow::Cow, collections::hash_map::RandomState, fs::Metadata, time::UNIX_EPOCH};
pub(super) mod durable;
#[cfg(test)]
mod replay_tests;
#[cfg(test)]
mod tests;

pub(super) fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<()> {
    ensure!(!cancelled(), "storage catalog scan canceled");
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileStamp {
    len: u64,
    modified: u128,
    device: u64,
    inode: u64,
    changed: (i64, i64),
}
fn stamp(path: &Path) -> Result<Option<FileStamp>> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(file_stamp(&meta)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
pub(super) fn file_stamp(meta: &Metadata) -> Result<FileStamp> {
    let identity = crate::io::file_identity(meta).unwrap_or_default();
    Ok(FileStamp {
        len: meta.len(),
        modified: meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        device: identity.device,
        inode: identity.inode,
        changed: identity.changed,
    })
}
// An observation covers the journal, its backend WAL (if any) and session.json.
pub(super) type SourceStamp = [Option<FileStamp>; 3];

#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn conversation_stamps(root: &Path, journal: &Path) -> Result<SourceStamp> {
    Ok([
        stamp(&prepared::stage_path(root))?,
        stamp(journal)?,
        stamp(&conversation::wal_path(journal))?.filter(|stamp| stamp.len != 0),
    ])
}

// Ignores WAL and journal content stamps. Each caller still checks whether
// its own prefix or post-close checkpoint can be reused.
pub(super) fn same_journal_file_and_metadata(
    [old_journal, _, old_metadata]: &SourceStamp,
    [new_journal, _, new_metadata]: &SourceStamp,
) -> bool {
    old_metadata == new_metadata
        && old_journal
            .as_ref()
            .zip(new_journal.as_ref())
            .is_some_and(|(old, new)| old.device == new.device && old.inode == new.inode)
}

pub(super) fn source_matches(dir: &Path, kind: BackendKind, stamps: &SourceStamp) -> Result<bool> {
    Ok(&source_stamp(dir, kind)? == stamps)
}

/// A live JSONL writer can append between looking up the catalog and pinning
/// the reader. Only the original extent belongs to this snapshot. Check its
/// digest before accepting growth of the same file under the same identity.
pub(super) fn check_snapshot_source(
    dir: &Path,
    kind: BackendKind,
    stamps: &SourceStamp,
    source: &dyn crate::backend::RecordSnapshot,
) -> Result<()> {
    let current = source_stamp(dir, kind)?;
    if &current == stamps {
        return Ok(());
    }
    ensure!(
        cfg!(unix)
            && matches!(kind, BackendKind::Jsonl)
            && same_journal_file_and_metadata(stamps, &current)
            && matches!((&stamps[0], &current[0]), (Some(old), Some(new)) if new.len > old.len),
        "journal changed during warm snapshot capture"
    );
    source.verify_fixed_prefix()
}

pub(super) fn source_stamp(dir: &Path, kind: BackendKind) -> Result<SourceStamp> {
    let mut path = kind.description_path(dir);
    let journal_stamp = stamp(&path)?;
    let wal = if let Some(name) = kind.wal_file_name() {
        path.set_file_name(name);
        stamp(&path)?
    } else {
        None
    };
    dir.clone_into(&mut path);
    path.push(identity::SESSION_METADATA_FILE);
    Ok([
        journal_stamp,
        // Opening a read-only SQLite snapshot may create an empty WAL. It
        // carries no committed data and is equivalent to a missing WAL.
        wal.filter(|stamp| stamp.len != 0),
        stamp(&path)?,
    ])
}

/// History-derived list fields, independent of the current descriptor.
pub(super) struct SessionListFacts {
    message_count: usize,
    preview: Option<String>,
}

impl SessionListFacts {
    pub(super) fn from_writer(fold: &Fold) -> Self {
        Self {
            message_count: fold.validation.history().len(),
            preview: fold.preview(),
        }
    }

    #[cfg(test)]
    pub(super) fn from_history(messages: &[CanonicalMessage]) -> Self {
        Self {
            message_count: messages.len(),
            preview: proteus_session_semantics::session_preview::canonical(messages),
        }
    }

    pub(super) fn from_cached(summary: &StorageSessionSummary) -> Self {
        Self {
            message_count: summary.message_count,
            preview: summary.preview.clone(),
        }
    }

    pub(super) fn with_descriptor(
        self,
        descriptor: StorageSessionDescriptor,
    ) -> StorageSessionSummary {
        StorageSessionSummary {
            descriptor,
            message_count: self.message_count,
            preview: self.preview,
        }
    }
}

// A summary and prefix published together share one immutable observation.
// Either queue may refresh or evict independently; compare stamp values as before.
pub(super) struct CachedSummary {
    stamps: Arc<SourceStamp>,
    summary: StorageSessionSummary,
}

#[derive(Clone)]
pub(super) struct PrefixCache {
    pub stamps: Arc<SourceStamp>,
    pub revision: StorageRevision,
    pub hint: PrefixHint,
    pub blob_digest: Option<durable::BlobStampDigest>,
}

impl PrefixCache {
    // Derive the inventory witness from the observation, not from a
    // separately supplied digest. An unavailable inventory stays unverified.
    pub(super) fn from_observation(
        stamps: Arc<SourceStamp>,
        revision: StorageRevision,
        hint: PrefixHint,
        blobs: Option<&durable::BlobStamps>,
    ) -> Self {
        Self {
            stamps,
            revision,
            hint,
            blob_digest: blobs.map(durable::blob_stamp_digest),
        }
    }

    // Snapshot and Display project the same sealed reader into the resident catalog.
    pub(super) fn replayed(
        stamps: SourceStamp,
        revision: StorageRevision,
        source: &dyn crate::backend::RecordSnapshot,
        blobs: &durable::BlobStamps,
    ) -> Self {
        Self::from_observation(
            Arc::new(stamps),
            revision,
            PrefixHint {
                extent: source.extent(),
                fingerprint: source.fingerprint().to_owned(),
            },
            Some(blobs),
        )
    }

    pub(super) fn valid_at(
        &self,
        dir: &Path,
        stamps: &SourceStamp,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        self.stamps.as_ref() == stamps
            && self.blob_digest.is_some_and(|digest| {
                durable::blob_stamps_with_cancellation(dir, cancelled)
                    .as_ref()
                    .map(durable::blob_stamp_digest)
                    == Some(digest)
            })
    }
}

/// Authority for a resident fold starts at a verified replay and advances
/// only across this writer's own successful appends.
pub(super) struct WriterHead {
    pub stamps: Box<SourceStamp>,
    pub blobs: durable::BlobStamps,
    pub extent: u64,
    pub hash: ring::digest::Context,
}

impl WriterHead {
    pub(super) fn prefix_hint(&self) -> PrefixHint {
        PrefixHint {
            extent: self.extent,
            fingerprint: crate::io::digest_hex(self.hash.clone().finish()),
        }
    }

    pub(super) fn matches_source(&self, dir: &Path, kind: BackendKind) -> bool {
        source_matches(dir, kind, &self.stamps).unwrap_or(false)
    }

    pub fn advance(
        &mut self,
        dir: &Path,
        kind: BackendKind,
        append: crate::backend::Append,
    ) -> Option<()> {
        *self.stamps = source_stamp(dir, kind).ok()?;
        durable::update_blobs(dir, &mut self.blobs, append.blobs)?;
        self.extent = append.extent;
        self.hash.update(&append.bytes);
        Some(())
    }

    pub(super) fn matches_fingerprint(&self, expected: &str) -> bool {
        crate::io::digest_matches(self.hash.clone().finish(), expected)
    }
}

impl State {
    pub(super) fn catalog_before_sqlite_close(
        &self,
        session: &SessionLocator,
    ) -> Option<(PathBuf, &PrefixCache, &StorageSessionSummary)> {
        if !matches!(self.kind, BackendKind::Sqlite) {
            return None;
        }
        let cached = self.catalog.get(session)?;
        let prefix = self.prefixes.get(session)?;
        let dir = checked_path(session).ok()?;
        let stamps = source_stamp(&dir, self.kind).ok()?;
        if *cached.stamps != stamps || !prefix.valid_at(&dir, &stamps, &|| false) {
            return None;
        }
        Some((dir, prefix, &cached.summary))
    }

    pub(super) fn save_catalog_head(
        &mut self,
        dir: &Path,
        summary: StorageSessionSummary,
        prefix: PrefixCache,
        blobs: &durable::BlobStamps,
    ) {
        durable::save(self.kind, dir, &summary, &prefix, blobs);
        self.remember_catalog_head(Cow::Owned(summary), prefix);
    }

    pub(super) fn remember_catalog_head(
        &mut self,
        summary: Cow<'_, StorageSessionSummary>,
        prefix: PrefixCache,
    ) {
        let stamps = Arc::clone(&prefix.stamps);
        self.remember_prefix(&summary.descriptor.session, prefix);
        self.remember_summary(stamps, summary.into_owned());
    }

    pub(super) fn resident_catalog_paths(&self) -> HashSet<PathBuf> {
        self.catalog
            .iter()
            .filter(|(key, _)| self.prefixes.contains_key(*key))
            .filter_map(|(_, cached)| cached.summary.descriptor.local_path.clone())
            .collect()
    }

    fn resident_facts(
        &self,
        dir: &Path,
        session: &SessionLocator,
        stamps: &SourceStamp,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<SessionListFacts> {
        let cached = self.catalog.get(session)?;
        if cached.stamps.as_ref() != stamps
            || !self.prefixes.get(session)?.valid_at(dir, stamps, cancelled)
        {
            return None;
        }
        Some(SessionListFacts::from_cached(&cached.summary))
    }

    fn remember_summary(&mut self, stamps: Arc<SourceStamp>, summary: StorageSessionSummary) {
        let value = CachedSummary { stamps, summary };
        // The descriptor already owns the lookup key. Only a new entry
        // needs an independent key for the resident queue.
        let session = &value.summary.descriptor.session;
        if let Some(current) = self.catalog.to_back(session) {
            *current = value;
        } else {
            insert_new(&mut self.catalog, session.clone(), value);
        }
    }

    fn remember_prefix(&mut self, session: &SessionLocator, prefix: PrefixCache) {
        if let Some(current) = self.prefixes.to_back(session) {
            *current = prefix;
        } else {
            insert_new(&mut self.prefixes, session.clone(), prefix);
        }
    }
}

/// Insertion and refresh renew residency; lookup leaves the eviction order alone.
pub(super) type CatalogCache<V> = LinkedHashMap<SessionLocator, V, RandomState>;

fn insert_new<V>(entries: &mut CatalogCache<V>, session: SessionLocator, value: V) {
    if entries.len() == MAX_CATALOG_ENTRIES {
        entries.pop_front();
    }
    entries.insert(session, value);
}

// The readonly replay owns no service handles and publishes no state or files.
struct CatalogRead {
    descriptor: StorageSessionDescriptor,
    stamps: Arc<SourceStamp>,
}

// Results admitted after a detached replay always have an initial inventory.
struct DetachedCatalog {
    source: CatalogRead,
    blobs: durable::BlobStamps,
    projection: Result<Projection>,
}

// Both replay and a verified sidecar yield the same descriptor-free head.
pub(super) type Projection = (SessionListFacts, PrefixCache);

impl CatalogRead {
    fn replay(
        &self,
        kind: BackendKind,
        dir: &Path,
        blobs: Option<&durable::BlobStamps>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Projection> {
        check_cancelled(cancelled)?;
        let session = self.descriptor.session.session_id;
        let apply = |fold: &mut Fold, record: JournalReadRecord| {
            check_cancelled(cancelled)?;
            fold.apply_validated_owned(session, record)
        };
        let (fold, hint) = match kind {
            BackendKind::Sqlite => {
                Sqlite::replay_catalog(dir, session, |fold, record| apply(fold, record.into()))?
            }
            BackendKind::Jsonl => {
                let (source, fold) = Jsonl::replay_snapshot_with(
                    dir,
                    session,
                    None,
                    |_| Fold::default(),
                    |fold, record, _, _| apply(fold, record),
                )?;
                (fold, source.into_hint())
            }
        };
        check_cancelled(cancelled)?;
        Ok((
            SessionListFacts::from_writer(&fold),
            PrefixCache::from_observation(Arc::clone(&self.stamps), fold.revision(), hint, blobs),
        ))
    }

    fn finish_locked(
        self,
        state: &mut State,
        dir: &Path,
        blobs: Option<durable::BlobStamps>,
        audit: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StorageSessionSummary> {
        let projection = self.replay(state.kind, dir, blobs.as_ref(), cancelled)?;
        check_cancelled(cancelled)?;
        Ok(self.publish(state, dir, blobs, projection, audit))
    }

    fn publish(
        self,
        state: &mut State,
        dir: &Path,
        blobs: Option<durable::BlobStamps>,
        (facts, prefix): Projection,
        audit: bool,
    ) -> StorageSessionSummary {
        let summary = facts.with_descriptor(self.descriptor);
        if !audit && let Some(blobs) = blobs {
            durable::save(state.kind, dir, &summary, &prefix, &blobs);
        }
        if audit {
            state.remember_prefix(&summary.descriptor.session, prefix);
        } else {
            state.remember_catalog_head(Cow::Borrowed(&summary), prefix);
        }
        summary
    }
}

impl StorageService {
    pub(super) fn catalog_summary(
        &self,
        path: &Path,
        audit: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StorageSessionSummary> {
        let mut state = lock_for_read(&self.state, cancelled)?;
        let descriptor = state.open(path)?;
        // prime_catalog also accepts a journal path. Work only in the resolved directory.
        let dir = descriptor
            .local_path
            .as_deref()
            .context("session has no local path")?;
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(owner) = conversation::owner(dir)? {
            let journal = descriptor
                .record_location
                .as_deref()
                .context("Conversation has no journal location")?;
            let current_stamps = || conversation_stamps(&owner.root, journal);
            let stamps = current_stamps()?;
            if !audit
                && let Some(cached) = state.catalog.get(&descriptor.session)
                && *cached.stamps == stamps
            {
                return Ok(
                    SessionListFacts::from_cached(&cached.summary).with_descriptor(descriptor)
                );
            }
            if !audit
                && let Some(writer) = state.writers.get(&descriptor.session)
                && let Some(fold) = &writer.fold
                && let WriterSource::Conversation(source) = &writer.backend
                && source.verified_owner(&owner)
            {
                return Ok(SessionListFacts::from_writer(fold).with_descriptor(descriptor));
            }
            drop(state);
            let id = descriptor.session.session_id;
            let facts = if !audit && let Some(facts) = conversation::working_catalog(&owner) {
                facts
            } else {
                let fold = conversation::replay_fold(&owner, id, cancelled, |fold, record| {
                    fold.apply_validated_owned(id, record)
                })?;
                SessionListFacts::from_writer(&fold)
            };
            // The full validated history need not wait for the writer lock.
            let mut state = lock_for_read(&self.state, cancelled)?;
            let observed = state.open(dir)?;
            ensure!(
                observed.session == descriptor.session,
                "catalog session incarnation changed"
            );
            let summary = facts.with_descriptor(observed);
            if stamps == current_stamps()? {
                state.remember_summary(Arc::new(stamps), summary.clone());
            }
            return Ok(summary);
        }
        // Ordinary resident hits only compare these three stamps.
        let stamps = source_stamp(dir, self.kind)?;
        if !audit {
            if let Some(facts) = state.resident_facts(dir, &descriptor.session, &stamps, cancelled)
            {
                return Ok(facts.with_descriptor(descriptor));
            }
            check_cancelled(cancelled)?;
            if let Some((facts, prefix)) = durable::load_facts_with_cancellation(
                self.kind,
                dir,
                &descriptor.session,
                &stamps,
                cancelled,
            ) {
                let summary = facts.with_descriptor(descriptor);
                state.remember_catalog_head(Cow::Borrowed(&summary), prefix);
                return Ok(summary);
            }
        }
        check_cancelled(cancelled)?;
        let dir = dir.to_path_buf();
        let source = CatalogRead {
            descriptor,
            stamps: Arc::new(stamps),
        };
        let blobs = durable::blob_stamps_with_cancellation(&dir, cancelled);
        check_cancelled(cancelled)?;
        let Some(blobs) = blobs else {
            // Without a bounded inventory we cannot fence a detached replay.
            return source.finish_locked(&mut state, &dir, None, audit, cancelled);
        };
        drop(state);
        let projection = source.replay(self.kind, &dir, Some(&blobs), cancelled);
        let detached = DetachedCatalog {
            source,
            blobs,
            projection,
        };
        self.finish_catalog(&dir, detached, audit, cancelled)
    }

    fn finish_catalog(
        &self,
        dir: &Path,
        DetachedCatalog {
            mut source,
            blobs,
            projection,
        }: DetachedCatalog,
        audit: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StorageSessionSummary> {
        let mut state = lock_for_read(&self.state, cancelled)?;
        let descriptor = state.open(dir)?;
        ensure!(
            descriptor.session == source.descriptor.session,
            "catalog session incarnation changed"
        );
        let stamps = source_stamp(dir, self.kind)?;
        let (inventory, unchanged) = if stamps == *source.stamps {
            let mut blobs = blobs;
            let refresh = durable::refresh_blob_stamps(dir, &mut blobs, cancelled);
            (refresh.map(|_| blobs), refresh == Some(true))
        } else {
            let observed = durable::blob_stamps_with_cancellation(dir, cancelled);
            drop(blobs);
            (observed, false)
        };
        check_cancelled(cancelled)?;
        source.descriptor = descriptor;
        if unchanged {
            return Ok(source.publish(&mut state, dir, inventory, projection?, audit));
        }
        // Only retry this candidate; its inventory was refreshed above.
        source.stamps = Arc::new(stamps);
        source.finish_locked(&mut state, dir, inventory, audit, cancelled)
    }
}
