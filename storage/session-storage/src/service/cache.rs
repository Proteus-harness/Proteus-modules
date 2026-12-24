//! Disposable read caches are not canonical storage and never acquire a writer.
use super::*;
use crate::backend::snapshot_prefix_identity;
use serde::{Deserialize, Serialize};
use std::io::{BufWriter, Write};

#[cfg(all(target_os = "linux", feature = "private-conversation"))]
mod quota;
mod retention;

const CACHE_ENVELOPE_ALLOWANCE: usize = 1024 * 1024;
const MAX_CACHE_FILE_BYTES: usize = SESSION_STORAGE_MAX_CACHE_BYTES + CACHE_ENVELOPE_ALLOWANCE;
// Size the input once for ordinary pages plus their envelope. Larger files
// still grow on demand; the byte limit is checked on the actual read.
const CACHE_READ_HINT_MAX_BYTES: usize =
    SESSION_STORAGE_PAGE_BYTE_BUDGET + CACHE_ENVELOPE_ALLOWANCE;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cache<'a, S = StorageSnapshot, V = serde_json::Value> {
    #[serde(default, borrow, skip_serializing_if = "Option::is_none")]
    etag: Option<&'a str>,
    source: S,
    value: V,
}
fn path(dir: &Path, key: &str) -> PathBuf {
    use ring::digest::{SHA256, digest};

    const PREFIX: &str = ".storage-cache-";
    const SUFFIX: &str = ".json";
    let digest = digest(&SHA256, key.as_bytes());
    let mut name = String::with_capacity(PREFIX.len() + digest.as_ref().len() * 2 + SUFFIX.len());
    name.push_str(PREFIX);
    crate::io::append_digest_hex(&mut name, digest);
    name.push_str(SUFFIX);
    dir.join(name)
}

// Display publication writes many small objects for one verified Conversation.
// Keep only the last source, never its fold, a read transaction or the caller's
// handle. This shortcut is private to disposable cache writes.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) struct CheckedSource {
    source: StorageSnapshot,
    owner: control::ConversationOwner,
    files: SourceFiles,
    #[cfg(target_os = "linux")]
    quota: quota::ColdWrites,
}

#[cfg(all(unix, feature = "private-conversation"))]
#[derive(PartialEq, Eq, Serialize)]
pub(super) struct SourceFiles {
    rows: catalog::SourceStamp,
    receipt: catalog::FileStamp,
    manifest: catalog::FileStamp,
}

#[cfg(all(unix, feature = "private-conversation"))]
impl SourceFiles {
    pub(super) fn observe(owner: &control::ConversationOwner) -> Option<Self> {
        let root = &owner.root;
        let journal = record_store::sqlite_conversation::canonical_path(
            root,
            &prepared::carrier(&owner.launch),
        )
        .ok()?;
        let stage = prepared::stage_path(root);
        record_store::sqlite_stage::stage_metadata(&stage).ok()?;
        let stamp = |name: &str| {
            let meta = std::fs::symlink_metadata(root.join(name)).ok()?;
            if !meta.is_file() {
                return None;
            }
            catalog::file_stamp(&meta).ok()
        };
        let rows = catalog::conversation_stamps(root, &journal).ok()?;
        rows[0].as_ref()?;
        rows[1].as_ref()?;
        Some(Self {
            rows,
            receipt: stamp(prepared::PREPARED_RECEIPT)?,
            manifest: stamp(prepared::SOURCE_MANIFEST)?,
        })
    }

    fn display_tag(
        &self,
        source: &StorageSnapshot,
        owner: &control::ConversationOwner,
    ) -> Option<String> {
        let bytes = serde_json::to_vec(&(snapshot_prefix_identity(source), owner, self)).ok()?;
        serde_json::to_string(&crate::io::sha256_hex(&bytes)).ok()
    }

    pub(super) fn display_matches(
        dir: &Path,
        owner: &control::ConversationOwner,
        source: &StorageSnapshot,
    ) -> Option<()> {
        let files = Self::observe(owner)?;
        let tag = files.display_tag(source, owner)?;
        let saved =
            crate::io::bounded_read(&path(dir, "conversation-display-source-v1"), 66).ok()?;
        if saved != tag.as_bytes() {
            return None;
        }
        let head = conversation::open_tail(owner).ok()?.head();
        (head.session_seq == source.revision.session_seq
            && head.history_revision == source.revision.history_revision
            && conversation::owner(dir).ok()?.as_ref() == Some(owner)
            && Self::observe(owner)? == files)
            .then_some(())
    }

    // Observe both sides of a strict replay. If anything moved, the pin is
    // still valid for its reader but cannot establish a current cache source.
    pub(super) fn verified(
        self,
        source: &StorageSnapshot,
        owner: &control::ConversationOwner,
    ) -> Option<Box<CheckedSource>> {
        (self == Self::observe(owner)?).then(|| {
            // Only a completed, stable replay can mint this display hint.
            // It is not a snapshot handle or evidence for writer admission.
            if let Some(dir) = owner.root.parent()
                && let Some(tag) = self.display_tag(source, owner)
            {
                let dest = path(dir, "conversation-display-source-v1");
                if crate::io::bounded_read(&dest, 66).ok().as_deref() != Some(tag.as_bytes()) {
                    let temp = dir.join(format!(".storage-cache-{}.tmp", Uuid::new_v4()));
                    let _ = publish_derived(&temp, |mut file| {
                        file.write_all(tag.as_bytes())?;
                        Ok(dest)
                    });
                }
            }
            Box::new(CheckedSource {
                source: source.clone(),
                owner: owner.clone(),
                files: self,
                #[cfg(target_os = "linux")]
                quota: quota::ColdWrites::default(),
            })
        })
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
impl CheckedSource {
    fn matches(&self, dir: &Path, source: &StorageSnapshot) -> bool {
        snapshot_prefix_identity(&self.source) == snapshot_prefix_identity(source)
            && conversation::owner(dir).is_ok_and(|owner| owner.as_ref() == Some(&self.owner))
            && SourceFiles::observe(&self.owner).as_ref() == Some(&self.files)
            && conversation::open_tail(&self.owner).is_ok_and(|tail| {
                let head = tail.head();
                head.session_seq == source.revision.session_seq
                    && head.history_revision == source.revision.history_revision
            })
    }
}

pub(super) fn read_cache(
    session: &SessionLocator,
    key: &str,
    source: Option<StorageSnapshot>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<StorageMetadataDocument>> {
    ensure!(!cancelled(), "storage read canceled");
    let input = locator::decode(session)?;
    let dir = &input.checked()?.path;
    let mut stopped = false;
    let bytes = record_store::object_io::cancellable_bounded_read(
        &path(dir, key),
        MAX_CACHE_FILE_BYTES,
        CACHE_READ_HINT_MAX_BYTES,
        || {
            stopped |= cancelled();
            stopped
        },
    );
    // Malformed or missing cache files are still misses. Cancellation is not
    // a successful cache lookup with no document.
    ensure!(!stopped && !cancelled(), "storage read canceled");
    // Drop the envelope and both snapshots before hashing a usable candidate.
    let candidate = || {
        let bytes = bytes.ok()?;
        let cached: Cache = serde_json::from_slice(&bytes).ok()?;
        if &cached.source.session != session
            || source.is_some_and(|s| {
                snapshot_prefix_identity(&s) != snapshot_prefix_identity(&cached.source)
            })
        {
            return None;
        }
        let expected: Option<[u8; 64]> = match cached.etag {
            Some(tag) => Some(tag.as_bytes().try_into().ok()?),
            None => None,
        };
        Some((cached.value, expected))
    };
    let candidate = candidate();
    ensure!(!cancelled(), "storage read canceled");
    let Some((value, expected)) = candidate else {
        return Ok(None);
    };
    let etag = storage_value_etag(&value)?;
    ensure!(!cancelled(), "storage read canceled");
    if expected.is_some_and(|expected| expected.as_slice() != etag.as_bytes()) {
        return Ok(None);
    }
    // Cache values are published by atomic rename. Recheck the locator after
    // reading so a retired incarnation cannot cross a concurrent replacement.
    input.checked()?;
    Ok(Some(StorageMetadataDocument { etag, value }))
}

impl State {
    fn cache_source_matches(
        &mut self,
        input: locator::Input,
        source: &StorageSnapshot,
        _dir: &Path,
    ) -> Result<bool> {
        #[cfg(all(unix, feature = "private-conversation"))]
        if let Some(checked) = &self.cache_source
            && self
                .writers
                .get(input.session())
                .is_none_or(|writer| writer.fold.is_none())
            && checked.matches(_dir, source)
        {
            input.checked()?;
            return Ok(true);
        }
        let (fresh, _) = self.prepare_snapshot(input, &|| false)?;
        Ok(snapshot_prefix_identity(&fresh.identity) == snapshot_prefix_identity(source))
    }

    pub(super) fn write_cache(
        &mut self,
        session: SessionLocator,
        key: String,
        source: StorageSnapshot,
        value: serde_json::Value,
    ) -> Result<SessionStorageResponse> {
        ensure!(
            source.session == session,
            "cache source belongs to another session"
        );
        // Failures of the initial probe skip a disposable write. A failure
        // during the subsequent snapshot capture must still be reported.
        let Some((input, dir)) = locator::decode(session).ok().and_then(|input| {
            let path = &input.checked().ok()?.path;
            if !path.is_dir() {
                return None;
            }
            let dir = path.clone();
            Some((input, dir))
        }) else {
            return Ok(SessionStorageResponse::CacheWritten { etag: None });
        };
        let session_id = input.session().session_id;
        if !self.cache_source_matches(input, &source, &dir)? {
            return Ok(SessionStorageResponse::CacheWritten { etag: None });
        }
        let etag = storage_value_etag(&value)?;
        let cache = Cache {
            etag: Some(&etag),
            source,
            value,
        };
        // execute() has already checked the compact value against the contract limit.
        // A small header therefore proves the whole file fits. For unusual snapshot
        // IDs count the exact envelope, still before opening the temporary file.
        let header = Cache {
            etag: cache.etag,
            source: &cache.source,
            value: (),
        };
        if crate::io::compact_json_len(&header)? > CACHE_ENVELOPE_ALLOWANCE {
            ensure!(
                crate::io::compact_json_len(&cache)? <= MAX_CACHE_FILE_BYTES,
                "cache value exceeds maximum"
            );
        }
        // No create_dir_all: a cache write may never resurrect a deleted session.
        let temp = dir.join(format!(".storage-cache-{}.tmp", Uuid::new_v4()));
        let Ok(destination) = publish_derived(&temp, |file| {
            {
                // Compact headers stay cheap; long string runs bypass the buffer.
                let mut writer = BufWriter::with_capacity(1024, &file);
                serde_json::to_writer(&mut writer, &cache)?;
                writer.flush()?;
            }
            // The complete envelope is on the open file. Do not keep the JSON
            // tree alive through the identity recheck, rename and quota scan.
            drop(cache);
            // Publish the complete value for live readers. A crash may lose
            // this derived file and the client can rebuild it from the journal.
            ensure!(
                identity::resolve_session_identity(&dir)?.session_id == session_id,
                "cache target identity changed"
            );
            Ok(path(&dir, &key))
        }) else {
            return Ok(SessionStorageResponse::CacheWritten { etag: None });
        };
        #[cfg(all(target_os = "linux", feature = "private-conversation"))]
        let accounted = self.cache_source.as_mut().is_some_and(|source| {
            // Only consecutive content-addressed objects form a burst.
            // The first index or mutable head releases all watches.
            source
                .quota
                .account(&dir, &temp, &destination, key.ends_with(&etag))
        });
        #[cfg(not(all(target_os = "linux", feature = "private-conversation")))]
        let accounted = false;
        if !accounted {
            evict(&dir, &destination)?;
        }
        Ok(SessionStorageResponse::CacheWritten { etag: Some(etag) })
    }
}

const CACHE_QUOTA_BYTES: u64 = 128 * 1024 * 1024;

fn is_cache_name(name: &std::ffi::OsStr) -> bool {
    // These are ASCII boundaries on the native string; no Unicode display
    // conversion is needed to classify a cache document.
    let bytes = name.as_encoded_bytes();
    bytes.starts_with(b".storage-cache-") && bytes.ends_with(b".json")
}

/// Quota applies across all content-addressed generations and page keys.
fn evict(dir: &Path, keep: &Path) -> Result<()> {
    let keep_name = keep.file_name();
    let mut files = Vec::new();
    let mut total = 0_u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !is_cache_name(&name) {
            continue;
        }
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        total = total.saturating_add(meta.len());
        if Some(name.as_os_str()) != keep_name {
            files.push((meta.modified()?, name, meta.len()));
        }
    }
    evict_oldest(dir, total, files)
}

fn eviction_order<T, K: Ord>(
    files: &[T],
    mut key: impl FnMut(&T) -> K,
) -> impl Iterator<Item = usize> {
    use std::{cmp::Reverse, collections::BinaryHeap};

    // Build in linear time. A small quota overage may remove just one page;
    // only order the entries actually pulled. Index breaks ties as stable
    // sorting did, even when file timestamps have coarse granularity.
    let mut queue: BinaryHeap<_> = files
        .iter()
        .enumerate()
        .map(|(index, file)| Reverse((key(file), index)))
        .collect();
    std::iter::from_fn(move || queue.pop().map(|Reverse((_, index))| index))
}

#[test]
fn small_cache_excess_does_not_order_the_whole_inventory() {
    use std::{cell::Cell, rc::Rc};

    #[derive(Eq, PartialEq)]
    struct Counted((u8, u64), Rc<Cell<usize>>);

    impl Ord for Counted {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.1.set(self.1.get() + 1);
            self.0.cmp(&other.0)
        }
    }

    impl PartialOrd for Counted {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    let files: Vec<_> = (0..8192)
        .map(|i| ((i % 3) as u8, ((i * 7_919) % 16_381) as u64))
        .collect();
    let mut expected: Vec<_> = (0..files.len()).collect();
    expected.sort_by_key(|&index| files[index]);
    let comparisons = Rc::new(Cell::new(0));
    let mut evaluations = 0;
    let actual: Vec<_> = eviction_order(&files, |value| {
        evaluations += 1;
        Counted(*value, comparisons.clone())
    })
    .take(4)
    .collect();
    eprintln!(
        "eviction comparisons for four of {} files: {}",
        files.len(),
        comparisons.get()
    );
    assert_eq!(actual, expected[..4]);
    assert_eq!(evaluations, files.len());
    assert!(comparisons.get() < files.len() * 3);

    let ties = [(2, 0), (0, 0), (1, 0), (0, 0), (1, 0)];
    assert_eq!(
        eviction_order(&ties, |key| *key).collect::<Vec<_>>(),
        [1, 3, 2, 4, 0]
    );
}

fn evict_oldest(
    dir: &Path,
    mut total: u64,
    files: Vec<(std::time::SystemTime, std::ffi::OsString, u64)>,
) -> Result<()> {
    if total <= CACHE_QUOTA_BYTES {
        return Ok(());
    }
    // Appending a turn reuses sealed leaves without touching their mtimes.
    // Evicting solely by age makes the start of the active chat disappear
    // before obsolete revisions, including while a repair is publishing.
    let active = retention::Display::read(dir);
    let mut order = eviction_order(&files, |(modified, name, _)| {
        (
            active.as_ref().map(|view| view.priority(name, *modified)),
            *modified,
        )
    });
    while total > CACHE_QUOTA_BYTES {
        let Some(index) = order.next() else { break };
        let (_, name, bytes) = &files[index];
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // The inventory included this page. If a peer already removed it,
        // its bytes are gone just as surely as after our own unlink.
        total = total.saturating_sub(*bytes);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
