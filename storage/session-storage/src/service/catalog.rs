//! Metadata-invalidated bounded catalog cache; never used to authorize execution.
use super::*;
use proteus_contracts::model_standard::CanonicalMessage;
use std::{collections::hash_map::Entry, fs::Metadata, time::UNIX_EPOCH};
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
impl FileStamp {
    pub(super) fn same_file(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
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
pub(super) type SourceStamp = Vec<Option<FileStamp>>;
pub(super) fn source_stamp(dir: &Path, kind: BackendKind) -> Result<SourceStamp> {
    Ok(source_stamp_items(dir, kind)?.into())
}

pub(super) fn source_matches(
    dir: &Path,
    kind: BackendKind,
    stamps: &[Option<FileStamp>],
) -> Result<bool> {
    Ok(source_stamp_items(dir, kind)?.as_slice() == stamps)
}

fn source_stamp_items(dir: &Path, kind: BackendKind) -> Result<[Option<FileStamp>; 3]> {
    let mut journal = kind.description_path(dir);
    let journal_stamp = stamp(&journal)?;
    let wal = if journal.capacity() - journal.as_os_str().len() >= "-wal".len()
        && journal.to_str().is_some()
    {
        journal.as_mut_os_string().push("-wal");
        stamp(&journal)?
    } else {
        // Preserve the lossy sidecar name for non-UTF-8 paths.
        stamp(Path::new(&format!("{}-wal", journal.to_string_lossy())))?
    };
    Ok([
        journal_stamp,
        // Opening a read-only SQLite snapshot may create an empty WAL. It
        // carries no committed data and is equivalent to a missing WAL.
        wal.filter(|stamp| stamp.len != 0),
        stamp(&dir.join("session.json"))?,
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

pub(super) struct CachedSummary {
    stamps: Vec<Option<FileStamp>>,
    summary: StorageSessionSummary,
}

/// Authority for a resident fold starts at a verified replay and advances
/// only across this writer's own successful appends.
pub(super) struct WriterHead {
    pub stamps: SourceStamp,
    pub blobs: durable::BlobStamps,
    pub extent: u64,
    pub hash: ring::digest::Context,
}

impl WriterHead {
    pub(super) fn matches_source(&self, dir: &Path, kind: BackendKind) -> bool {
        source_stamp_items(dir, kind).is_ok_and(|items| items.as_slice() == self.stamps.as_slice())
    }

    pub fn advance(
        &mut self,
        dir: &Path,
        kind: BackendKind,
        append: crate::backend::Append,
    ) -> Option<()> {
        let items = source_stamp_items(dir, kind).ok()?;
        // Keep the allocation owned by the current verified writer head.
        self.stamps.clear();
        self.stamps.extend(items);
        durable::update_blobs(dir, &mut self.blobs, append.blobs)?;
        self.extent = append.extent;
        self.hash.update(&append.bytes);
        Some(())
    }
}

impl State {
    pub(super) fn catalog_before_sqlite_close(
        &self,
        session: &SessionLocator,
    ) -> Option<(PathBuf, super::views::PrefixCache, StorageSessionSummary)> {
        if !matches!(self.kind, BackendKind::Sqlite) {
            return None;
        }
        let cached = self.catalog.get(session)?;
        let prefix = self.prefixes.get(session)?;
        let dir = self.checked_path(session).ok()?;
        let stamps = source_stamp(&dir, self.kind).ok()?;
        if cached.stamps != stamps || !prefix.valid_at(&dir, &stamps) {
            return None;
        }
        Some((dir, prefix.clone(), cached.summary.clone()))
    }

    pub(super) fn load_catalog_head(
        &mut self,
        dir: &Path,
        descriptor: &StorageSessionDescriptor,
        stamps: &SourceStamp,
    ) -> Option<super::views::PrefixCache> {
        let (summary, prefix) = durable::load(self.kind, dir, descriptor, stamps)?;
        self.prefixes
            .remember(descriptor.session.clone(), prefix.clone());
        self.remember_summary(stamps.clone(), summary);
        Some(prefix)
    }

    pub(super) fn save_catalog_head(
        &mut self,
        dir: &Path,
        summary: StorageSessionSummary,
        prefix: &super::views::PrefixCache,
        blobs: durable::BlobStamps,
    ) {
        durable::save(self.kind, dir, &summary, prefix, &blobs);
        self.remember_catalog_head(summary, prefix);
    }

    pub(super) fn remember_catalog_head(
        &mut self,
        summary: StorageSessionSummary,
        prefix: &super::views::PrefixCache,
    ) {
        self.prefixes
            .remember(summary.descriptor.session.clone(), prefix.clone());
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
        stamps: &[Option<FileStamp>],
        cancelled: &dyn Fn() -> bool,
    ) -> Option<SessionListFacts> {
        let cached = self.catalog.get(session)?;
        if cached.stamps != stamps
            || !self
                .prefixes
                .get(session)?
                .valid_at_with_cancellation(dir, stamps, cancelled)
        {
            return None;
        }
        Some(SessionListFacts::from_cached(&cached.summary))
    }

    fn durable_summary(
        &mut self,
        dir: &Path,
        descriptor: &StorageSessionDescriptor,
        stamps: &[Option<FileStamp>],
        cancelled: &dyn Fn() -> bool,
    ) -> Option<StorageSessionSummary> {
        let (summary, prefix) =
            durable::load_with_cancellation(self.kind, dir, descriptor, stamps, cancelled)?;
        self.prefixes.remember(descriptor.session.clone(), prefix);
        self.remember_summary(stamps.to_vec(), summary.clone());
        Some(summary)
    }

    fn remember_summary(&mut self, stamps: SourceStamp, summary: StorageSessionSummary) {
        let session = summary.descriptor.session.clone();
        self.catalog
            .remember(session, CachedSummary { stamps, summary });
    }
}

/// Each resident has one queue entry. Lookup does not change eviction order;
/// only a refresh renews a resident, and only admission can evict another.
pub(super) struct CatalogCache<V> {
    entries: HashMap<SessionLocator, V>,
    order: VecDeque<SessionLocator>,
}

impl<V> Default for CatalogCache<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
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
        let entry = self.entries.remove(session)?;
        // One queue entry per resident. Removing it preserves the order of all others.
        if self.order.back() == Some(session) {
            self.order.pop_back();
        } else if let Some(index) = self.order.iter().position(|old| old == session) {
            self.order.remove(index);
        }
        Some(entry)
    }

    pub(super) fn remember(&mut self, session: SessionLocator, value: V) {
        let session = match self.entries.entry(session) {
            Entry::Occupied(mut entry) => {
                entry.insert(value);
                let key = entry.key();
                if self.order.back() == Some(key) {
                    return;
                }
                // Reuse the existing queue key; moving it maintains the
                // ordering of all other residents.
                let current = self.order.iter().position(|old| old == key);
                current
                    .and_then(|index| self.order.remove(index))
                    .unwrap_or_else(|| key.clone())
            }
            Entry::Vacant(entry) => {
                let key = entry.key().clone();
                entry.insert(value);
                if self.order.len() == MAX_CATALOG_ENTRIES {
                    let oldest = self.order.pop_front().expect("full catalog queue");
                    self.entries.remove(&oldest);
                }
                key
            }
        };
        self.order.push_back(session);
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
        let session = summary.descriptor.session.clone();
        let prefix = super::views::PrefixCache {
            stamps: self.stamps,
            revision: result.revision,
            hint: result.hint,
            blob_digest: result.blob_digest,
        };
        if !audit && let Some(blobs) = self.blobs {
            durable::save(state.kind, dir, &summary, &prefix, &blobs);
        }
        let summary_stamps = (!audit).then(|| prefix.stamps.clone());
        state.prefixes.remember(session, prefix);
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
        // Ordinary resident hits only compare these three stamps.
        let stamps = source_stamp_items(dir, self.kind)?;
        if !audit {
            if let Some(facts) = state.resident_facts(dir, &descriptor.session, &stamps, cancelled)
            {
                return Ok(facts.with_descriptor(descriptor));
            }
            check_cancelled(cancelled)?;
            if let Some(summary) = state.durable_summary(dir, &descriptor, &stamps, cancelled) {
                return Ok(summary);
            }
        }
        check_cancelled(cancelled)?;
        let dir = dir.to_path_buf();
        let read = CatalogRead {
            descriptor,
            stamps: stamps.into(),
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
