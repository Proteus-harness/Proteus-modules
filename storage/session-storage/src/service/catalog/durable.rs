//! A disposable catalog index over a previously validated journal and blobs.
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{BufWriter, Seek, SeekFrom, Write},
};

const FILE: &str = ".storage-catalog-v1.json";
const MAX_BYTES: usize = 4 * 1024 * 1024;
const SMALL_INDEX_HINT: usize = 16 * 1024;
const MAX_BLOBS: usize = 16_384;
const INVENTORY_SETUP_BATCH: usize = 128;
const STREAM_CHECKSUM_AT_CAPACITY: usize = 64 * 1024;
const CHECKSUM_BUFFER_BYTES: usize = 4 * 1024;
pub(in crate::service) type BlobStamps = BTreeMap<PathBuf, FileStamp>;
pub(in crate::service) type BlobStampDigest = [u8; 32];

// Keep an already-owned path on replacement. True means a distinct key was added.
fn set_blob_stamp(stamps: &mut BlobStamps, path: &Path, stamp: FileStamp) -> bool {
    if let Some(current) = stamps.get_mut(path) {
        *current = stamp;
        false
    } else {
        stamps.insert(path.to_owned(), stamp);
        true
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index<S = StorageSessionSummary, T = SourceStamp, F = String, B = BlobStamps> {
    summary: S,
    stamps: T,
    blobs: B,
    revision: StorageRevision,
    extent: u64,
    fingerprint: F,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    checksum: String,
    data: Index,
}

pub(in crate::service) fn blob_stamps(dir: &Path) -> Option<BlobStamps> {
    blob_stamps_with_cancellation(dir, &|| false)
}

pub(in crate::service) fn blob_stamps_with_cancellation(
    dir: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Option<BlobStamps> {
    let mut stamps = BTreeMap::new();
    walk_blob_stamps(dir, cancelled, |name, stamp| {
        stamps.insert(name.to_owned(), stamp);
        Some(stamps.len())
    })?;
    Some(stamps)
}

// The observer returns the number of distinct paths seen, not the number of
// directory entries. A changing directory can report a name more than once.
fn walk_blob_stamps(
    dir: &Path,
    cancelled: &dyn Fn() -> bool,
    mut observe: impl FnMut(&Path, FileStamp) -> Option<usize>,
) -> Option<()> {
    // Visit the root directly. Flat or absent inventories need no work stack.
    let mut path = PathBuf::new();
    let mut next = Some((PathBuf::new(), 0));
    let mut observed = 0;
    let mut pending = Vec::new();
    while let Some((mut relative, depth)) = next {
        if cancelled() {
            return None;
        }
        path.clear();
        path.push(dir);
        path.push("blobs");
        path.push(&relative);
        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if depth == 0 && error.kind() == std::io::ErrorKind::NotFound => {
                return Some(());
            }
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            if cancelled() || observed >= MAX_BLOBS {
                return None;
            }
            let leaf = entry.file_name();
            // Keep the pathname-based check, but reuse its directory buffer.
            path.push(&leaf);
            let meta = std::fs::symlink_metadata(&path).ok()?;
            path.pop();
            // The comparator borrows this reusable relative name; only the
            // collecting observer needs a separate allocation for each path.
            relative.push(leaf);
            if meta.is_dir() && depth < 16 {
                pending.push((relative.clone(), depth + 1));
            } else if !meta.is_file() {
                return None;
            }
            observed = observe(&relative, file_stamp(&meta).ok()?)?;
            relative.pop();
        }
        next = pending.pop();
    }
    Some(())
}

pub(in crate::service) fn matches_blob_stamps(dir: &Path, expected: &BlobStamps) -> Option<bool> {
    matches_with_cancellation(dir, expected, &|| false)
}

// Source first: a changed or unreadable journal cannot use this inventory.
// Callers keep their original policy for errors from reading source stamps.
pub(in crate::service) fn matches_source_and_blobs(
    dir: &Path,
    kind: BackendKind,
    source: &SourceStamp,
    blobs: &BlobStamps,
) -> Result<bool> {
    Ok(source_matches(dir, kind, source)? && matches_blob_stamps(dir, blobs) == Some(true))
}

fn matches_with_cancellation(
    dir: &Path,
    expected: &BlobStamps,
    cancelled: &dyn Fn() -> bool,
) -> Option<bool> {
    // Borrow the sorted keys and stamps. Only the last observation of
    // each path matters, even if the directory changes during the walk.
    let paths: Vec<_> = expected.iter().collect();
    let mut last = vec![None; paths.len()];
    let mut seen = 0;
    let mut unexpected = BTreeSet::new();
    let mut saw_mismatch = false;
    walk_blob_stamps(dir, cancelled, |name, stamp| {
        match paths.binary_search_by(|(p, _)| p.as_path().cmp(name)) {
            Ok(i) => {
                let matches = *paths[i].1 == stamp;
                saw_mismatch |= !matches;
                seen += usize::from(last[i].replace(matches).is_none());
            }
            Err(_) => {
                // Count distinct unexpected paths toward the walk limit too.
                unexpected.insert(name.to_owned());
            }
        }
        Some(seen + unexpected.len())
    })?;
    Some(
        unexpected.is_empty()
            && seen == paths.len()
            && (!saw_mismatch || last.iter().all(|&same| same == Some(true))),
    )
}

// Keep a thin reference to the owned path already in the inventory. Lookups
// still borrow Path, with exactly the same Hash and Eq as the source PathBuf.
#[derive(PartialEq, Eq, Hash)]
struct InventoryKey<'a>(&'a PathBuf);

impl std::borrow::Borrow<Path> for InventoryKey<'_> {
    fn borrow(&self) -> &Path {
        self.0.as_path()
    }
}

/// A second observation borrows all unchanged keys and stores only differences.
struct BlobRefresh<'a> {
    previous: &'a BlobStamps,
    // Removing a borrowed key records its first visit and leaves exactly
    // the missing paths when the walk completes.
    unseen: HashMap<InventoryKey<'a>, &'a FileStamp>,
    changed: BlobStamps,
    extra: usize,
}

impl<'a> BlobRefresh<'a> {
    fn new(previous: &'a BlobStamps, cancelled: &dyn Fn() -> bool) -> Option<Self> {
        if cancelled() {
            return None;
        }
        let mut unseen = HashMap::with_capacity(previous.len());
        for (index, (path, stamp)) in previous.iter().enumerate() {
            if index != 0 && index % INVENTORY_SETUP_BATCH == 0 && cancelled() {
                return None;
            }
            unseen.insert(InventoryKey(path), stamp);
        }
        Some(Self {
            previous,
            unseen,
            changed: BlobStamps::new(),
            extra: 0,
        })
    }

    fn observe(&mut self, path: &Path, stamp: FileStamp) -> usize {
        let first = self.unseen.remove(path);
        let original = first.or_else(|| self.previous.get(path));
        if original == Some(&stamp) {
            if first.is_none() {
                // A repeated observation may restore the original stamp.
                self.changed.remove(path);
            }
        } else if set_blob_stamp(&mut self.changed, path, stamp) && original.is_none() {
            self.extra += 1;
        }
        self.previous.len() - self.unseen.len() + self.extra
    }

    fn rebuild_remaining(mut self, cancelled: &dyn Fn() -> bool) -> Option<BlobStamps> {
        // The current observation already owns every changed or added path.
        // Copy the few unchanged survivors, not all the retired keys.
        for (index, (path, stamp)) in self.previous.iter().enumerate() {
            if index % INVENTORY_SETUP_BATCH == 0 && cancelled() {
                return None;
            }
            if !self.unseen.contains_key(path.as_path()) && !self.changed.contains_key(path) {
                self.changed.insert(path.clone(), stamp.clone());
            }
        }
        Some(self.changed)
    }

    fn finish(self) -> Option<(Vec<PathBuf>, BlobStamps)> {
        if self.unseen.is_empty() && self.changed.is_empty() {
            return None;
        }
        let missing = self
            .unseen
            .into_keys()
            .map(|InventoryKey(path)| path.clone())
            .collect();
        Some((missing, self.changed))
    }
}

/// Reuse the owned inventory on a complete walk. A failed scan leaves it intact.
pub(super) fn refresh_blob_stamps(
    dir: &Path,
    previous: &mut BlobStamps,
    cancelled: &dyn Fn() -> bool,
) -> Option<bool> {
    // An absent or empty inventory needs no auxiliary map of retired paths.
    // In the nonempty case, let Stop interrupt indexing while State is locked.
    let mut refresh = None;
    walk_blob_stamps(dir, cancelled, |path, stamp| {
        let refresh = match &mut refresh {
            Some(refresh) => refresh,
            None => refresh.insert(BlobRefresh::new(previous, cancelled)?),
        };
        Some(refresh.observe(path, stamp))
    })?;
    let Some(refresh) = refresh else {
        let unchanged = previous.is_empty();
        previous.clear();
        return Some(unchanged);
    };
    if refresh.unseen.len() == previous.len() {
        // No old path survived. The changed map already owns the entire
        // observed inventory; do not clone missing keys or reinsert new ones.
        let unchanged = previous.is_empty() && refresh.changed.is_empty();
        *previous = refresh.changed;
        return Some(unchanged);
    }
    // Keep in-place edits for normal churn. After a major contraction,
    // rebuilding owns fewer paths and does not repeatedly erase the old map.
    if refresh.unseen.len() > previous.len() / 2 {
        *previous = refresh.rebuild_remaining(cancelled)?;
        return Some(false);
    }
    let Some((missing, changed)) = refresh.finish() else {
        return Some(true);
    };
    for path in missing {
        previous.remove(&path);
    }
    for (path, stamp) in changed {
        previous.insert(path, stamp);
    }
    Some(false)
}

/// Keep only a fixed-size proof in the in-process catalog, including for
/// archives with thousands of payload files.
pub(in crate::service) fn blob_stamp_digest(stamps: &BlobStamps) -> BlobStampDigest {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    for (path, stamp) in stamps {
        let path = path.as_os_str().as_encoded_bytes();
        hash.update(&(path.len() as u64).to_le_bytes());
        hash.update(path);
        let mut metadata = [0; 56];
        metadata[..8].copy_from_slice(&stamp.len.to_le_bytes());
        metadata[8..24].copy_from_slice(&stamp.modified.to_le_bytes());
        metadata[24..32].copy_from_slice(&stamp.device.to_le_bytes());
        metadata[32..40].copy_from_slice(&stamp.inode.to_le_bytes());
        metadata[40..48].copy_from_slice(&stamp.changed.0.to_le_bytes());
        metadata[48..].copy_from_slice(&stamp.changed.1.to_le_bytes());
        hash.update(&metadata);
    }
    hash.finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digest length")
}

pub(super) fn update_blobs(
    dir: &Path,
    stamps: &mut BlobStamps,
    touched: Vec<PathBuf>,
) -> Option<()> {
    if touched.is_empty() {
        return Some(());
    }
    let root = dir.join("blobs");
    let mut absolute = PathBuf::new();
    for file in touched {
        for path in file.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            absolute.clear();
            absolute.push(&root);
            absolute.push(path);
            let meta = std::fs::symlink_metadata(&absolute).ok()?;
            let expected_type = if path == file {
                meta.is_file()
            } else {
                meta.is_dir()
            };
            if !expected_type {
                return None;
            }
            let stamp = file_stamp(&meta).ok()?;
            set_blob_stamp(stamps, path, stamp);
        }
        if stamps.len() > MAX_BLOBS {
            return None;
        }
    }
    Some(())
}

fn checksum_matches(mut bytes: Vec<u8>, index: &Index, expected: &str) -> Option<bool> {
    if bytes.capacity() < STREAM_CHECKSUM_AT_CAPACITY {
        bytes.clear();
        serde_json::to_writer(&mut bytes, index).ok()?;
        return Some(crate::io::sha256_matches(&bytes, expected));
    }

    // The parsed index owns its data. Hash the same compact encoding without
    // retaining the large read buffer or growing a whole canonical byte copy.
    drop(bytes);
    let mut writer =
        BufWriter::with_capacity(CHECKSUM_BUFFER_BYTES, crate::io::Sha256Writer::new());
    serde_json::to_writer(&mut writer, index).ok()?;
    let writer = writer.into_inner().ok()?;
    Some(crate::io::digest_matches(writer.finish(), expected))
}

#[cfg(test)]
pub(super) fn load(
    kind: BackendKind,
    dir: &Path,
    descriptor: &StorageSessionDescriptor,
    stamps: &SourceStamp,
) -> Option<(StorageSessionSummary, PrefixCache)> {
    let (facts, prefix) =
        load_facts_with_cancellation(kind, dir, &descriptor.session, stamps, &|| false)?;
    Some((facts.with_descriptor(descriptor.clone()), prefix))
}

/// Recover the cached history-derived fields without owning a fresh descriptor.
pub(in crate::service) fn load_facts_with_cancellation(
    kind: BackendKind,
    dir: &Path,
    session: &SessionLocator,
    stamps: &SourceStamp,
    cancelled: &dyn Fn() -> bool,
) -> Option<Projection> {
    let index = verified_index(kind, dir, session, stamps, cancelled)?;
    let prefix = PrefixCache::from_observation(
        Arc::new(index.stamps),
        index.revision,
        PrefixHint {
            extent: index.extent,
            fingerprint: index.fingerprint,
        },
        Some(&index.blobs),
    );
    let facts = SessionListFacts {
        message_count: index.summary.message_count,
        preview: index.summary.preview,
    };
    Some((facts, prefix))
}

pub(in crate::service) fn matches_display_snapshot(
    kind: BackendKind,
    dir: &Path,
    source: &StorageSnapshot,
    stamps: &SourceStamp,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    verified_index(kind, dir, &source.session, stamps, cancelled).is_some_and(|index| {
        index.revision == source.revision && index.fingerprint == source.content_sha256
    })
}

fn read_index_bytes(dir: &Path, cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    let bytes = record_store::object_io::cancellable_bounded_read(
        &dir.join(FILE),
        MAX_BYTES,
        SMALL_INDEX_HINT,
        cancelled,
    )
    .ok()?;
    // Stop may arrive after the final read; do not decode that index either.
    (!cancelled()).then_some(bytes)
}

#[test]
fn catalog_stop_abandons_a_wide_index_before_decoding() {
    use std::cell::Cell;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(FILE);
    let body = vec![b'x'; 3 * 1024 * 1024];
    std::fs::write(&file, &body).unwrap();
    let polls = Cell::new(0);
    let canceled = read_index_bytes(dir.path(), &|| {
        polls.set(polls.get() + 1);
        polls.get() >= 5
    });
    eprintln!(
        "index bytes returned on Stop: {}; polls: {}",
        canceled.as_ref().map_or(0, Vec::len),
        polls.get()
    );
    assert!(canceled.is_none());
    assert_eq!(polls.get(), 5);
    assert_eq!(read_index_bytes(dir.path(), &|| false), Some(body));

    std::fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(MAX_BYTES as u64 + 1)
        .unwrap();
    assert!(read_index_bytes(dir.path(), &|| false).is_none());
}

fn verified_index(
    kind: BackendKind,
    dir: &Path,
    session: &SessionLocator,
    stamps: &SourceStamp,
    cancelled: &dyn Fn() -> bool,
) -> Option<Index> {
    let bytes = read_index_bytes(dir, cancelled)?;
    let Envelope {
        checksum: expected,
        data: index,
    } = serde_json::from_slice(&bytes).ok()?;
    // Never re-encode an index that already disagrees with the live identity
    // or source stamp. A usable index must still pass the same checksum first.
    if &index.summary.descriptor.session != session
        || &index.stamps != stamps
        || cancelled()
        || !checksum_matches(bytes, &index, &expected)?
        || !matches_with_cancellation(dir, &index.blobs, cancelled)?
        || cancelled()
        || !source_matches(dir, kind, stamps).ok()?
        || !crate::io::is_sha256_hex(&index.fingerprint)
    {
        return None;
    }
    Some(index)
}

/// Write the existing v1 envelope to a fresh, unpublished file. Hash only the
/// compact data value and patch the fixed-size checksum before atomic rename.
fn encode_to(
    out: &mut (impl Write + Seek),
    data: &impl Serialize,
    blob_count: usize,
) -> Result<()> {
    const HEADER: &[u8] = concat!(
        r#"{"checksum":""#,
        "0000000000000000000000000000000000000000000000000000000000000000",
        r#"","data":"#,
    )
    .as_bytes();
    const CHECKSUM_AT: u64 = br#"{"checksum":""#.len() as u64;
    const BODY_BUDGET: usize = MAX_BYTES - HEADER.len() - 1;
    out.write_all(HEADER)?;
    let mut hash = crate::io::Sha256Writer::with_output(&mut *out);
    {
        // Ordinary inventories need only a small buffer. This hint, unlike the
        // exact byte budget, does not affect which documents can be published.
        let buffer_bytes = 256 + 128 * blob_count.min(62);
        let limited =
            crate::io::limited_writer(&mut hash, BODY_BUDGET, "catalog index exceeds maximum");
        let mut body = BufWriter::with_capacity(buffer_bytes, limited);
        serde_json::to_writer(&mut body, data)?;
        body.flush()?;
    }
    let checksum = hash.finish_hex();
    out.write_all(b"}")?;
    out.seek(SeekFrom::Start(CHECKSUM_AT))?;
    out.write_all(checksum.as_bytes())?;
    Ok(())
}

#[cfg(test)]
fn encode(data: &Index) -> Result<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    encode_to(&mut out, data, data.blobs.len())?;
    Ok(out.into_inner())
}

pub(in crate::service) fn save(
    kind: BackendKind,
    dir: &Path,
    summary: &StorageSessionSummary,
    prefix: &PrefixCache,
    blobs: &BlobStamps,
) {
    // Without journal.jsonl, recency comes from the session directory.
    // Writing even a disposable index there would reorder an empty chat.
    if matches!(kind, BackendKind::Jsonl) && prefix.stamps[0].is_none() {
        return;
    }
    // A concurrent append or payload replacement makes this generation unusable.
    if !matches_source_and_blobs(dir, kind, &prefix.stamps, blobs).unwrap_or(false) {
        return;
    }
    let data = Index {
        summary,
        stamps: prefix.stamps.as_ref(),
        blobs,
        revision: prefix.revision,
        extent: prefix.hint.extent,
        fingerprint: &prefix.hint.fingerprint,
    };
    let temporary = dir.join(format!(".storage-catalog-{}.tmp", Uuid::new_v4()));
    let _ = publish_derived(&temporary, |mut file| {
        encode_to(&mut file, &data, blobs.len())?;
        Ok(dir.join(FILE))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (crate::tests::Fixture, Index) {
        fixture_for(BackendKind::Jsonl)
    }

    fn fixture_for(kind: BackendKind) -> (crate::tests::Fixture, Index) {
        let mut f = crate::tests::Fixture::new(kind);
        f.append(vec![crate::tests::text(
            "quote: \" / slash: \\ / line: \n / Ёж 🦀",
        )]);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        f.service.catalog_summary(dir, false, &|| false).unwrap();
        let bytes = std::fs::read(dir.join(FILE)).unwrap();
        let envelope: Envelope = serde_json::from_slice(&bytes).unwrap();
        (f, envelope.data)
    }

    #[test]
    fn listing_an_unwritten_jsonl_chat_keeps_its_original_recency() {
        let f = crate::tests::Fixture::new(BackendKind::Jsonl);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let first = f.service.catalog_summary(dir, false, &|| false).unwrap();
        assert!(!dir.join(FILE).exists());
        let reopened = StorageService::new(BackendKind::Jsonl);
        assert_eq!(
            reopened.catalog_summary(dir, false, &|| false).unwrap(),
            first
        );
    }

    #[test]
    fn encoded_v1_matches_the_typed_envelope_byte_for_byte() {
        let (_f, mut data) = fixture();
        let stamp = data.stamps.iter().flatten().next().unwrap().clone();
        data.blobs.insert(PathBuf::from("blobs/Ёж \"abc\""), stamp);
        let actual = encode(&data).unwrap();
        let checksum = crate::io::sha256_hex(&serde_json::to_vec(&data).unwrap());
        let expected = serde_json::to_vec(&Envelope { checksum, data }).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn catalog_checksum_matches_compact_index_across_scratch_threshold() {
        let (_f, mut data) = fixture();
        let stamp = data.stamps.iter().flatten().next().unwrap().clone();
        for item in 0..512 {
            data.blobs.insert(
                PathBuf::from(format!("parts/{item:064x}.json")),
                stamp.clone(),
            );
        }
        data.blobs.insert(PathBuf::from("parts/Ω \"abc\""), stamp);
        let canonical = serde_json::to_vec(&data).unwrap();
        assert!(canonical.len() >= STREAM_CHECKSUM_AT_CAPACITY);
        let expected = crate::io::sha256_hex(&canonical);
        let upper = expected.to_ascii_uppercase();
        for capacity in [0, STREAM_CHECKSUM_AT_CAPACITY] {
            let check = |value: &str| checksum_matches(Vec::with_capacity(capacity), &data, value);
            assert_eq!(check(&expected), Some(true));
            assert_eq!(check(&expected[1..]), Some(false));
            assert_eq!(check(&upper), Some(upper == expected));
        }
    }

    #[test]
    fn larger_noncompact_catalog_keeps_the_same_typed_checksum_and_read_only_load() {
        for kind in crate::tests::backends() {
            let (f, data) = fixture_for(kind);
            let dir = f.descriptor.local_path.as_ref().unwrap();
            let descriptor = &data.summary.descriptor;
            let bound = &data.stamps;
            let (stock, prefix) = load(kind, dir, descriptor, bound).unwrap();
            let path = dir.join(FILE);
            let compact = std::fs::read(&path).unwrap();
            assert!(compact.len() < STREAM_CHECKSUM_AT_CAPACITY);
            assert_eq!(encode(&data).unwrap(), compact);

            // Larger input spelling of the same envelope, not a different checksum.
            let mut spaced = compact;
            spaced.resize(STREAM_CHECKSUM_AT_CAPACITY + 1, b' ');
            std::fs::write(&path, &spaced).unwrap();
            let (summary, observed) = load(kind, dir, descriptor, bound).unwrap();
            assert_eq!(summary, stock);
            assert!(observed.stamps == prefix.stamps);
            assert_eq!(observed.revision, prefix.revision);
            assert_eq!(observed.hint.extent, prefix.hint.extent);
            assert_eq!(observed.hint.fingerprint, prefix.hint.fingerprint);
            assert_eq!(observed.blob_digest, prefix.blob_digest);
            assert_eq!(std::fs::read(&path).unwrap(), spaced);

            let mut wrong: Envelope = serde_json::from_slice(&spaced).unwrap();
            let replacement = if wrong.checksum.starts_with('0') {
                "1"
            } else {
                "0"
            };
            wrong.checksum.replace_range(..1, replacement);
            let mut bytes = serde_json::to_vec(&wrong).unwrap();
            bytes.resize(STREAM_CHECKSUM_AT_CAPACITY + 1, b' ');
            std::fs::write(&path, &bytes).unwrap();
            assert!(load(kind, dir, descriptor, bound).is_none());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn limit_includes_the_entire_catalog_envelope() {
        let (_f, mut data) = fixture();
        data.summary.preview = Some(String::new());
        let padding = MAX_BYTES - encode(&data).unwrap().len();
        data.summary.preview = Some("x".repeat(padding));
        assert_eq!(encode(&data).unwrap().len(), MAX_BYTES);
        data.summary.preview.as_mut().unwrap().push('x');
        assert_eq!(
            encode(&data).unwrap_err().to_string(),
            "catalog index exceeds maximum"
        );
    }

    #[test]
    fn catalog_save_rechecks_inventory_without_replacing_a_rejected_sidecar() {
        let mut f = crate::tests::Fixture::new(BackendKind::Jsonl);
        f.append(vec![crate::tests::text(
            &"x".repeat(crate::codec::DEFAULT_BLOB_THRESHOLD + 1024),
        )]);
        let dir = f.descriptor.local_path.as_ref().unwrap();
        let summary = f.service.catalog_summary(dir, false, &|| false).unwrap();
        let sidecar = dir.join(FILE);
        let expected = std::fs::read(&sidecar).unwrap();
        let envelope: Envelope = serde_json::from_slice(&expected).unwrap();
        let (_, prefix) = load(
            BackendKind::Jsonl,
            dir,
            &summary.descriptor,
            &envelope.data.stamps,
        )
        .unwrap();
        let inventory = envelope.data.blobs;
        assert!(!inventory.is_empty());
        let root = dir.join("blobs");
        let expected_leaf = inventory
            .keys()
            .map(|path| root.join(path))
            .find(|path| path.is_file())
            .unwrap();
        let journal = summary.descriptor.record_location.as_ref().unwrap();
        let original_journal = std::fs::read(journal).unwrap();

        assert_eq!(matches_blob_stamps(dir, &inventory), Some(true));
        std::fs::remove_file(&sidecar).unwrap();
        save(BackendKind::Jsonl, dir, &summary, &prefix, &inventory);
        assert_eq!(std::fs::read(&sidecar).unwrap(), expected);

        let check_rejected = |outcome| {
            assert_eq!(matches_blob_stamps(dir, &inventory), outcome);
            assert_eq!(
                blob_stamps(dir).map(|observed| observed == inventory),
                outcome
            );
            assert!(source_stamp(dir, BackendKind::Jsonl).unwrap() == *prefix.stamps);
            save(BackendKind::Jsonl, dir, &summary, &prefix, &inventory);
            assert_eq!(std::fs::read(&sidecar).unwrap(), expected);
            assert_eq!(std::fs::read(journal).unwrap(), original_journal);
        };

        // A well-formed observation disagrees with the prior full stamp.
        std::fs::write(&expected_leaf, b"changed owned blob fixture").unwrap();
        check_rejected(Some(false));

        // No observed paths cannot satisfy this nonempty expected inventory.
        std::fs::rename(&root, dir.join("parked-fixture-blobs")).unwrap();
        check_rejected(Some(false));

        // A blob root that is no longer a directory fails the walk, not merely
        // the comparison; save declines with the old file still present.
        std::fs::write(&root, b"not a directory").unwrap();
        check_rejected(None);
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;

    fn stamp(n: u64) -> FileStamp {
        FileStamp {
            len: n,
            modified: u128::from(n),
            device: 0,
            inode: n,
            changed: (0, 0),
        }
    }

    #[test]
    fn refresh_tracks_the_last_observation_and_distinct_inventory() {
        let previous: BlobStamps = [("a", 1), ("b", 2), ("c", 3)]
            .into_iter()
            .map(|(path, n)| (path.into(), stamp(n)))
            .collect();
        for (observations, distinct, unchanged) in [
            (
                vec![("a", 9), ("b", 2), ("a", 1), ("c", 3), ("c", 3)],
                vec![1, 2, 2, 3, 3],
                true,
            ),
            (
                vec![("a", 1), ("b", 9), ("x", 7), ("x", 8), ("a", 4), ("b", 2)],
                vec![1, 2, 3, 3, 3, 3],
                false,
            ),
        ] {
            let mut refresh = BlobRefresh::new(&previous, &|| false).unwrap();
            let mut expected = BlobStamps::new();
            for ((path, n), count) in observations.into_iter().zip(distinct) {
                assert_eq!(refresh.observe(Path::new(path), stamp(n)), count);
                expected.insert(path.into(), stamp(n));
                assert_eq!(expected.len(), count);
            }
            let mut updated = previous.clone();
            let delta = refresh.finish();
            assert_eq!(delta.is_none(), unchanged);
            if let Some((missing, changed)) = delta {
                for path in missing {
                    updated.remove(&path);
                }
                for (p, s) in changed {
                    updated.insert(p, s);
                }
            }
            assert!(updated == expected);
            assert_eq!(blob_stamp_digest(&updated), blob_stamp_digest(&expected));
        }
    }

    #[test]
    fn stop_during_inventory_setup_preserves_the_previous_map() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("blobs");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("present"), b"one extant blob").unwrap();
        let fresh = blob_stamps(t.path()).unwrap();
        let mut previous: BlobStamps = (0..MAX_BLOBS)
            .map(|i| (format!("retired-{i}").into(), stamp(i as u64)))
            .collect();
        let polls = std::cell::Cell::new(0);
        let outcome = refresh_blob_stamps(t.path(), &mut previous, &|| {
            polls.set(polls.get() + 1);
            polls.get() >= 4
        });
        eprintln!(
            "catalog inventory setup: {outcome:?}, polls={}, retained={}",
            polls.get(),
            previous.len()
        );
        assert_eq!(outcome, None);
        assert_eq!(polls.get(), 4);
        assert_eq!(previous.len(), MAX_BLOBS);
        assert_eq!(previous.get(Path::new("retired-0")).map(|s| s.len), Some(0));
        assert_eq!(
            refresh_blob_stamps(t.path(), &mut previous, &|| false),
            Some(false)
        );
        assert!(previous == fresh);
    }

    #[test]
    fn refresh_handles_changed_files_and_failed_inventory_without_touching_old_map() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("blobs");
        std::fs::create_dir(&root).unwrap();
        for name in ["keep", "change", "remove"] {
            std::fs::write(root.join(name), b"original").unwrap();
        }
        let mut previous = blob_stamps(t.path()).unwrap();
        assert_eq!(
            refresh_blob_stamps(t.path(), &mut previous, &|| false),
            Some(true)
        );
        std::fs::write(root.join("change"), b"updated longer").unwrap();
        std::fs::remove_file(root.join("remove")).unwrap();
        std::fs::write(root.join("insert"), b"new").unwrap();
        let expected = blob_stamps(t.path()).unwrap();
        assert_eq!(
            refresh_blob_stamps(t.path(), &mut previous, &|| false),
            Some(false)
        );
        assert!(previous == expected);
        assert_eq!(
            refresh_blob_stamps(t.path(), &mut previous, &|| false),
            Some(true)
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::write(&root, b"not a directory").unwrap();
        assert_eq!(
            refresh_blob_stamps(t.path(), &mut previous, &|| false),
            None
        );
        assert!(previous == expected);
        std::fs::remove_file(&root).unwrap();
        assert_eq!(
            refresh_blob_stamps(t.path(), &mut previous, &|| false),
            Some(false)
        );
        assert!(previous.is_empty());

        // The next complete inventory has no paths in common with the old one.
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("replacement"), b"new inventory").unwrap();
        for mut prior in [previous, expected] {
            assert_eq!(
                refresh_blob_stamps(t.path(), &mut prior, &|| false),
                Some(false)
            );
            assert!(Some(prior) == blob_stamps(t.path()));
        }
    }
}
