//! Metadata-invalidated bounded catalog cache; never used to authorize execution.
use super::*;
use hashlink::LinkedHashMap;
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
fn file_stamp(meta: &Metadata) -> Result<FileStamp> {
    #[cfg(unix)]
    let (device, inode, changed) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), (meta.ctime(), meta.ctime_nsec()))
    };
    #[cfg(not(unix))]
    let (device, inode, changed) = (0, 0, (0, 0));
    Ok(FileStamp {
        len: meta.len(),
        modified: meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        device,
        inode,
        changed,
    })
}
// An observation covers the journal, its backend WAL (if any) and session.json.
pub(super) type SourceStamp = [Option<FileStamp>; 3];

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

/// Authority for a resident fold starts at a verified replay and advances
/// only across this writer's own successful appends.
pub(super) struct WriterHead {
    pub stamps: Box<SourceStamp>,
    pub blobs: durable::BlobStamps,
    pub extent: u64,
    pub hash: ring::digest::Context,
}

impl WriterHead {
    pub(super) fn prefix_hint(&self) -> crate::backend::PrefixHint {
        crate::backend::PrefixHint {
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
    ) -> Option<(PathBuf, &super::views::PrefixCache, &StorageSessionSummary)> {
        if !matches!(self.kind, BackendKind::Sqlite) {
            return None;
        }
        let cached = self.catalog.get(session)?;
        let prefix = self.prefixes.get(session)?;
        let dir = self.checked_path(session).ok()?;
        let stamps = source_stamp(&dir, self.kind).ok()?;
        if *cached.stamps != stamps || !prefix.valid_at(&dir, &stamps) {
            return None;
        }
        Some((dir, prefix, &cached.summary))
    }

    pub(super) fn load_catalog_head(
        &mut self,
        dir: &Path,
        descriptor: &StorageSessionDescriptor,
        stamps: &SourceStamp,
    ) -> Option<&super::views::PrefixCache> {
        let (summary, prefix) = durable::load(self.kind, dir, descriptor, stamps)?;
        let observed = Arc::clone(&prefix.stamps);
        self.prefixes
            .remember(Cow::Borrowed(&descriptor.session), prefix);
        self.remember_summary(observed, summary);
        self.prefixes.get(&descriptor.session)
    }

    pub(super) fn save_catalog_head(
        &mut self,
        dir: &Path,
        summary: StorageSessionSummary,
        prefix: &super::views::PrefixCache,
        blobs: &durable::BlobStamps,
    ) {
        durable::save(self.kind, dir, &summary, prefix, blobs);
        self.remember_catalog_head(summary, prefix);
    }

    pub(super) fn remember_catalog_head(
        &mut self,
        summary: StorageSessionSummary,
        prefix: &super::views::PrefixCache,
    ) {
        self.prefixes
            .remember(Cow::Borrowed(&summary.descriptor.session), prefix.clone());
        self.remember_summary(prefix.stamps.clone(), summary);
    }

    pub(super) fn resident_catalog_paths(&self) -> HashSet<PathBuf> {
        self.catalog
            .iter()
            .filter(|(key, _)| self.prefixes.get(key).is_some())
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
            || !self
                .prefixes
                .get(session)?
                .valid_at_with_cancellation(dir, stamps, cancelled)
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
        if let Some(current) = self.catalog.entries.to_back(session) {
            *current = value;
        } else {
            self.catalog.insert_new(session.clone(), value);
        }
    }
}

/// Insertion and refresh renew residency; lookup leaves the eviction order alone.
pub(super) struct CatalogCache<V> {
    entries: LinkedHashMap<SessionLocator, V, RandomState>,
}

impl<V> Default for CatalogCache<V> {
    fn default() -> Self {
        Self {
            entries: LinkedHashMap::with_hasher(RandomState::new()),
        }
    }
}

impl<V> CatalogCache<V> {
    pub(super) fn get(&self, session: &SessionLocator) -> Option<&V> {
        self.entries.get(session)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&SessionLocator, &V)> {
        self.entries.iter()
    }

    pub(super) fn remove(&mut self, session: &SessionLocator) -> Option<V> {
        self.entries.remove(session)
    }

    pub(super) fn remember(&mut self, session: Cow<'_, SessionLocator>, value: V) {
        if let Some(current) = self.entries.to_back(session.as_ref()) {
            *current = value;
            return;
        }
        self.insert_new(session.into_owned(), value);
    }

    fn insert_new(&mut self, session: SessionLocator, value: V) {
        if self.entries.len() == MAX_CATALOG_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.insert(session, value);
    }
}

// The readonly replay owns no service handles and publishes no state or files.
struct CatalogRead {
    descriptor: StorageSessionDescriptor,
    stamps: SourceStamp,
    blobs: Option<durable::BlobStamps>,
}

struct Projection {
    facts: SessionListFacts,
    revision: StorageRevision,
    hint: crate::backend::PrefixHint,
    blob_digest: Option<durable::BlobStampDigest>,
}

impl CatalogRead {
    fn replay(
        &self,
        kind: BackendKind,
        dir: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Projection> {
        check_cancelled(cancelled)?;
        let session = self.descriptor.session.session_id;
        let apply = |fold: &mut Fold, record: JournalReadRecord| {
            check_cancelled(cancelled)?;
            fold.apply_validated_replayed(session, record)
        };
        let (fold, hint) = match kind {
            BackendKind::Sqlite => {
                Sqlite::replay_catalog(dir, session, |fold: &mut Fold, record| {
                    check_cancelled(cancelled)?;
                    fold.apply_validated_owned(session, record)
                })?
            }
            BackendKind::Jsonl => {
                let (source, fold) = Jsonl::replay_snapshot_with(
                    dir,
                    session,
                    None,
                    |_| Fold::default(),
                    |fold, record, _, _| apply(fold, record),
                )?;
                let hint = crate::backend::PrefixHint {
                    extent: source.extent(),
                    fingerprint: source.fingerprint().to_owned(),
                };
                (fold, hint)
            }
        };
        check_cancelled(cancelled)?;
        Ok(Projection {
            facts: SessionListFacts::from_history(fold.validation.history()),
            revision: fold.revision(),
            hint,
            blob_digest: self.blobs.as_ref().map(durable::blob_stamp_digest),
        })
    }

    fn publish(
        self,
        state: &mut State,
        dir: &Path,
        result: Projection,
        audit: bool,
    ) -> StorageSessionSummary {
        let summary = result.facts.with_descriptor(self.descriptor);
        let prefix = super::views::PrefixCache {
            stamps: Arc::new(self.stamps),
            revision: result.revision,
            hint: result.hint,
            blob_digest: result.blob_digest,
        };
        if !audit && let Some(blobs) = self.blobs {
            durable::save(state.kind, dir, &summary, &prefix, &blobs);
        }
        let summary_stamps = (!audit).then(|| prefix.stamps.clone());
        state
            .prefixes
            .remember(Cow::Borrowed(&summary.descriptor.session), prefix);
        if let Some(stamps) = summary_stamps {
            state.remember_summary(stamps, summary.clone());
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
        let mut state = display::lock_for_read(&self.state, cancelled)?;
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
            let current_stamps = || -> Result<SourceStamp> {
                Ok([
                    stamp(&conversation_migration::stage_path(&owner.root))?,
                    stamp(journal)?,
                    stamp(&conversation::wal_path(journal))?.filter(|stamp| stamp.len != 0),
                ])
            };
            let stamps = current_stamps()?;
            if !audit
                && let Some(cached) = state.catalog.get(&descriptor.session)
                && *cached.stamps == stamps
            {
                return Ok(
                    SessionListFacts::from_cached(&cached.summary).with_descriptor(descriptor)
                );
            }
            drop(state);
            let id = descriptor.session.session_id;
            let facts = {
                let (_, fold) = conversation::replay(&owner, id, cancelled, |fold, record| {
                    fold.apply_validated_owned(id, record)
                })?;
                SessionListFacts::from_history(fold.validation.history())
            };
            // The full validated history need not wait for the writer lock.
            let mut state = display::lock_for_read(&self.state, cancelled)?;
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
                let observed = Arc::clone(&prefix.stamps);
                state
                    .prefixes
                    .remember(Cow::Borrowed(&descriptor.session), prefix);
                let summary = facts.with_descriptor(descriptor);
                state.remember_summary(observed, summary.clone());
                return Ok(summary);
            }
        }
        check_cancelled(cancelled)?;
        let dir = dir.to_path_buf();
        let read = CatalogRead {
            descriptor,
            stamps,
            blobs: durable::blob_stamps_with_cancellation(&dir, cancelled),
        };
        check_cancelled(cancelled)?;
        if read.blobs.is_none() {
            // Without a bounded inventory we cannot fence a detached replay.
            let projection = read.replay(self.kind, &dir, cancelled)?;
            check_cancelled(cancelled)?;
            return Ok(read.publish(&mut state, &dir, projection, audit));
        }
        drop(state);
        let projection = read.replay(self.kind, &dir, cancelled);
        self.finish_catalog(&dir, read, projection, audit, cancelled)
    }

    fn finish_catalog(
        &self,
        dir: &Path,
        mut read: CatalogRead,
        projection: Result<Projection>,
        audit: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StorageSessionSummary> {
        let mut state = display::lock_for_read(&self.state, cancelled)?;
        let descriptor = state.open(dir)?;
        ensure!(
            descriptor.session == read.descriptor.session,
            "catalog session incarnation changed"
        );
        let stamps = source_stamp(dir, self.kind)?;
        let unchanged = if stamps == read.stamps {
            match read.blobs.as_mut() {
                Some(previous) => match durable::refresh_blob_stamps(dir, previous, cancelled) {
                    Some(unchanged) => unchanged,
                    None => {
                        read.blobs = None;
                        false
                    }
                },
                None => {
                    read.blobs = durable::blob_stamps_with_cancellation(dir, cancelled);
                    read.blobs.is_none()
                }
            }
        } else {
            read.blobs = durable::blob_stamps_with_cancellation(dir, cancelled);
            false
        };
        check_cancelled(cancelled)?;
        if !unchanged {
            // The same session changed during replay. Re-read this candidate
            // once under the ordinary writer fence, never the entire catalog.
            let current = CatalogRead {
                descriptor,
                stamps,
                blobs: read.blobs,
            };
            let result = current.replay(self.kind, dir, cancelled)?;
            check_cancelled(cancelled)?;
            return Ok(current.publish(&mut state, dir, result, audit));
        }
        let projection = projection?;
        read.descriptor = descriptor;
        Ok(read.publish(&mut state, dir, projection, audit))
    }
}
