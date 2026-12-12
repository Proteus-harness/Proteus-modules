//! A disposable catalog index over a previously validated journal and blobs.
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::OpenOptions,
    io::{BufWriter, Seek, SeekFrom, Write},
};

const FILE: &str = ".storage-catalog-v1.json";
const MAX_BYTES: usize = 4 * 1024 * 1024;
const SMALL_INDEX_HINT: usize = 16 * 1024;
const MAX_BLOBS: usize = 16_384;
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
        stamps.len()
    })?;
    Some(stamps)
}

// The observer returns the number of distinct paths seen, not the number of
// directory entries. A changing directory can report a name more than once.
fn walk_blob_stamps(
    dir: &Path,
    cancelled: &dyn Fn() -> bool,
    mut observe: impl FnMut(&Path, FileStamp) -> usize,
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
            observed = observe(&relative, file_stamp(&meta).ok()?);
            relative.pop();
        }
        next = pending.pop();
    }
    Some(())
}

struct BlobStampMatch<'a> {
    // Index keys are already sorted under the same Path ordering. Borrow
    // their stamps and keep only the outcome of the last observation.
    paths: Vec<(&'a PathBuf, &'a FileStamp)>,
    // Keep one densely packed last-observation byte per sorted entry.
    last: Vec<Option<bool>>,
    seen_expected: usize,
    saw_mismatch: bool,
    unexpected: BTreeSet<PathBuf>,
}

impl<'a> BlobStampMatch<'a> {
    fn new(expected: &'a BlobStamps) -> Self {
        Self {
            paths: expected.iter().collect(),
            last: vec![None; expected.len()],
            seen_expected: 0,
            saw_mismatch: false,
            unexpected: BTreeSet::new(),
        }
    }

    fn observe(&mut self, name: &Path, stamp: FileStamp) -> usize {
        match self.paths.binary_search_by(|(p, _)| p.as_path().cmp(name)) {
            Ok(index) => {
                let (_, expected) = self.paths[index];
                let last = &mut self.last[index];
                self.seen_expected += usize::from(last.is_none());
                let matches = *expected == stamp;
                self.saw_mismatch |= !matches;
                *last = Some(matches);
            }
            Err(_) => {
                // Keep distinct unexpected paths too, so the walk hits the
                // same cap at the same entry even for an invalid catalog.
                self.unexpected.insert(name.to_owned());
            }
        }
        self.seen_expected + self.unexpected.len()
    }

    fn matches(&self) -> bool {
        // If all paths were observed and none ever differed, the last stamp
        // matched for every key. A changing directory can repeat a path, so
        // after any disagreement use the same last-observation rule as before.
        self.unexpected.is_empty()
            && self.seen_expected == self.paths.len()
            && (!self.saw_mismatch || self.last.iter().all(|last| *last == Some(true)))
    }
}

pub(in crate::service) fn matches_blob_stamps(dir: &Path, expected: &BlobStamps) -> Option<bool> {
    matches_with_cancellation(dir, expected, &|| false)
}

fn matches_with_cancellation(
    dir: &Path,
    expected: &BlobStamps,
    cancelled: &dyn Fn() -> bool,
) -> Option<bool> {
    let mut seen = BlobStampMatch::new(expected);
    walk_blob_stamps(dir, cancelled, |name, stamp| seen.observe(name, stamp))?;
    Some(seen.matches())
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
    // Take the old stamp on first sight. An empty slot marks a repeat,
    // so a separate per-entry flag is unnecessary.
    known: HashMap<InventoryKey<'a>, Option<&'a FileStamp>>,
    changed: BlobStamps,
    seen: usize,
    extra: usize,
}

impl<'a> BlobRefresh<'a> {
    fn new(previous: &'a BlobStamps) -> Self {
        Self {
            previous,
            known: previous
                .iter()
                .map(|(p, s)| (InventoryKey(p), Some(s)))
                .collect(),
            changed: BlobStamps::new(),
            seen: 0,
            extra: 0,
        }
    }

    fn observe(&mut self, path: &Path, stamp: FileStamp) -> usize {
        if let Some(slot) = self.known.get_mut(path) {
            let first = slot.take();
            self.seen += usize::from(first.is_some());
            // Only a repeat needs a lookup in the immutable source map.
            if *first.unwrap_or_else(|| &self.previous[path]) != stamp {
                set_blob_stamp(&mut self.changed, path, stamp);
            } else if first.is_none() {
                // A repeated observation may restore the original stamp.
                self.changed.remove(path);
            }
        } else if set_blob_stamp(&mut self.changed, path, stamp) {
            self.extra += 1;
        }
        self.seen + self.extra
    }

    fn finish(self) -> Option<(Vec<PathBuf>, BlobStamps)> {
        if self.seen == self.known.len() && self.changed.is_empty() {
            return None;
        }
        let missing = if self.seen == self.known.len() {
            Vec::new()
        } else {
            self.known
                .into_iter()
                .filter(|(_, slot)| slot.is_some())
                .map(|(InventoryKey(path), _)| path.clone())
                .collect()
        };
        Some((missing, self.changed))
    }
}

/// Reuse the owned inventory on a complete walk. A failed scan leaves it intact.
pub(super) fn refresh_blob_stamps(
    dir: &Path,
    previous: &mut BlobStamps,
    cancelled: &dyn Fn() -> bool,
) -> Option<bool> {
    let mut refresh = BlobRefresh::new(previous);
    walk_blob_stamps(dir, cancelled, |path, stamp| refresh.observe(path, stamp))?;
    if refresh.seen == 0 {
        // No old path survived. The changed map already owns the entire
        // observed inventory; do not clone missing keys or reinsert new ones.
        let unchanged = previous.is_empty() && refresh.changed.is_empty();
        *previous = refresh.changed;
        return Some(unchanged);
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

fn checksum(mut bytes: Vec<u8>, index: &Index) -> Option<String> {
    if bytes.capacity() < STREAM_CHECKSUM_AT_CAPACITY {
        bytes.clear();
        serde_json::to_writer(&mut bytes, index).ok()?;
        return Some(crate::io::sha256_hex(&bytes));
    }

    // The parsed index owns its data. Hash the same compact encoding without
    // retaining the large read buffer or growing a whole canonical byte copy.
    drop(bytes);
    let mut writer =
        BufWriter::with_capacity(CHECKSUM_BUFFER_BYTES, crate::io::Sha256Writer::new());
    serde_json::to_writer(&mut writer, index).ok()?;
    let writer = writer.into_inner().ok()?;
    Some(writer.finish_hex())
}

pub(super) fn load(
    kind: BackendKind,
    dir: &Path,
    descriptor: &StorageSessionDescriptor,
    stamps: &SourceStamp,
) -> Option<(StorageSessionSummary, super::super::views::PrefixCache)> {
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
) -> Option<(SessionListFacts, super::super::views::PrefixCache)> {
    let index = verified_index(kind, dir, session, stamps, cancelled)?;
    let prefix = super::super::views::PrefixCache {
        stamps: Arc::new(index.stamps),
        revision: index.revision,
        hint: crate::backend::PrefixHint {
            extent: index.extent,
            fingerprint: index.fingerprint,
        },
        blob_digest: Some(blob_stamp_digest(&index.blobs)),
    };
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

fn verified_index(
    kind: BackendKind,
    dir: &Path,
    session: &SessionLocator,
    stamps: &SourceStamp,
    cancelled: &dyn Fn() -> bool,
) -> Option<Index> {
    let bytes =
        crate::io::bounded_read_with_size_hint(&dir.join(FILE), MAX_BYTES, SMALL_INDEX_HINT)
            .ok()?;
    let Envelope {
        checksum: expected,
        data: index,
    } = serde_json::from_slice(&bytes).ok()?;
    // Never re-encode an index that already disagrees with the live identity
    // or source stamp. A usable index must still pass the same checksum first.
    if &index.summary.descriptor.session != session
        || &index.stamps != stamps
        || cancelled()
        || expected != checksum(bytes, &index)?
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
    prefix: &super::super::views::PrefixCache,
    blobs: &BlobStamps,
) {
    let result = (|| -> Result<()> {
        // A concurrent append or payload replacement makes this generation unusable.
        ensure!(
            source_matches(dir, kind, &prefix.stamps)?,
            "catalog source changed"
        );
        ensure!(
            matches_blob_stamps(dir, blobs) == Some(true),
            "catalog blobs changed"
        );
        let data = Index {
            summary,
            stamps: prefix.stamps.as_ref(),
            blobs,
            revision: prefix.revision,
            extent: prefix.hint.extent,
            fingerprint: &prefix.hint.fingerprint,
        };
        let temporary = dir.join(format!(".storage-catalog-{}.tmp", Uuid::new_v4()));
        // Only clean up a temporary file this invocation successfully created.
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        let write = (|| -> Result<()> {
            encode_to(&mut file, &data, blobs.len())?;
            drop(file);
            // Missing, partial, and stale indexes all fall back to journal
            // replay. Publishing the cache does not need a durability barrier.
            std::fs::rename(&temporary, dir.join(FILE))?;
            Ok(())
        })();
        if write.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        write
    })();
    let _ = result;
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
        assert_eq!(
            checksum(Vec::new(), &data).as_deref(),
            Some(expected.as_str())
        );
        let retained = Vec::with_capacity(STREAM_CHECKSUM_AT_CAPACITY);
        assert_eq!(
            checksum(retained, &data).as_deref(),
            Some(expected.as_str())
        );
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
            let mut refresh = BlobRefresh::new(&previous);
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
