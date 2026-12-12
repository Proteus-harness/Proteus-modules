//! Lossless content-defined chunks shared by large journal payloads.
use crate::io::{
    MAX_PAYLOAD_BYTES, atomic_write, bounded_file_eq, bounded_read_into, digest_matches,
    sha256_hex, sha256_matches,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
};

const MAGIC: &[u8] = b"PROTEUS-SHARED-BLOB-1\n";
const MIN_CHUNK: usize = 16 * 1024;
const MAX_CHUNK: usize = 64 * 1024;
const MAX_CHUNKS: usize = MAX_PAYLOAD_BYTES / MIN_CHUNK + 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFields<'a, Chunks> {
    bytes: usize,
    #[serde(borrow)]
    sha256: Cow<'a, str>,
    chunks: Chunks,
}

// Readers own the decoded descriptors; the writer only borrows its list.
// Both use the same wire schema, including field order and strict decoding.
type Manifest<'a> = ManifestFields<'a, Vec<Chunk<'a>>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Chunk<'a> {
    #[serde(borrow)]
    sha256: Cow<'a, str>,
    bytes: usize,
}

const fn gear_table() -> [u64; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut value = (index as u64).wrapping_add(0x9e3779b97f4a7c15);
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        table[index] = value ^ (value >> 31);
        index += 1;
    }
    table
}
const GEAR: [u64; 256] = gear_table();

fn chunk_directory(session: &Path) -> PathBuf {
    let mut path = session.join("blobs");
    path.push("shared");
    path
}

fn push_chunk_file(path: &mut PathBuf, hash: &str) -> Result<()> {
    ensure!(crate::io::is_sha256_hex(hash), "invalid shared blob hash");
    path.push(hash);
    path.set_extension("bin");
    Ok(())
}

fn chunk_file(hash: &str) -> Result<PathBuf> {
    let mut path = PathBuf::with_capacity("shared/".len() + 64 + ".bin".len());
    path.push("shared");
    push_chunk_file(&mut path, hash)?;
    Ok(path)
}

/// Gear shifts the previous state left one bit for every byte. After 64
/// updates none of the earlier state survives. Seed only that suffix before
/// the first eligible cut; boundaries and persisted chunk hashes stay identical.
fn chunk_len(bytes: &[u8]) -> usize {
    let end = bytes.len().min(MAX_CHUNK);
    if end <= MIN_CHUNK {
        return end;
    }
    let start = MIN_CHUNK - u64::BITS as usize;
    let mut rolling = 0_u64;
    for (offset, byte) in bytes[start..end].iter().enumerate() {
        rolling = rolling.wrapping_shl(1).wrapping_add(GEAR[*byte as usize]);
        let length = start + offset + 1;
        if length >= MIN_CHUNK && rolling & 0x7fff == 0 {
            return length;
        }
    }
    end
}

/// A digest that belongs to this exact borrowed payload. Callers cannot
/// attach a digest copied from a different buffer or mutate these bytes.
pub(crate) struct BlobIdentity<'a> {
    bytes: &'a [u8],
    sha256: String,
}

impl<'a> BlobIdentity<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_PAYLOAD_BYTES, "blob exceeds maximum");
        Ok(Self {
            bytes,
            sha256: sha256_hex(bytes),
        })
    }

    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn into_sha256(self) -> String {
        self.sha256
    }

    pub(crate) fn pack(&self, session: &Path) -> Result<PackedBlob> {
        pack_inner(session, self.bytes, Some(self))
    }
}

/// Serialized output and, only for a manifest produced here, its own typed
/// descriptors. Other callers cannot manufacture file lists for stored bytes.
pub(crate) struct PackedBlob {
    stored: Vec<u8>,
    chunks: Option<Vec<Chunk<'static>>>,
}

impl PackedBlob {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.stored
    }

    pub(crate) fn chunk_files(&self) -> Result<Vec<PathBuf>> {
        match &self.chunks {
            Some(chunks) => files_for_chunks(chunks),
            // Plain bytes keep the existing detection/parse path.
            None => chunk_files(&self.stored),
        }
    }
}

/// Write all shared chunks before publishing the returned manifest. Journal
/// references continue to identify the hash and size of the original bytes.
pub fn pack(session: &Path, bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(pack_inner(session, bytes, None)?.stored)
}

fn pack_inner(
    session: &Path,
    bytes: &[u8],
    identity: Option<&BlobIdentity<'_>>,
) -> Result<PackedBlob> {
    ensure!(bytes.len() <= MAX_PAYLOAD_BYTES, "blob exceeds maximum");
    if bytes.len() < MIN_CHUNK {
        return Ok(PackedBlob {
            stored: bytes.to_vec(),
            chunks: None,
        });
    }
    let mut chunks = Vec::new();
    let mut path = chunk_directory(session);
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let (chunk, rest) = remaining.split_at(chunk_len(remaining));
        chunks.push(store_chunk(&mut path, chunk, identity)?);
        remaining = rest;
    }
    // If the whole body was one chunk, its checked identity is already ours.
    let sha256 = match (
        identity.filter(|id| std::ptr::eq(id.bytes, bytes)),
        chunks.as_slice(),
    ) {
        (Some(id), _) => Cow::Borrowed(id.sha256()),
        (None, [only]) => Cow::Borrowed(only.sha256.as_ref()),
        (None, _) => Cow::Owned(sha256_hex(bytes)),
    };
    let manifest = ManifestFields {
        bytes: bytes.len(),
        sha256,
        chunks: chunks.as_slice(),
    };
    let mut packed = MAGIC.to_vec();
    serde_json::to_writer(&mut packed, &manifest)?;
    ensure!(
        packed.len() <= MAX_PAYLOAD_BYTES,
        "blob manifest exceeds maximum"
    );
    Ok(PackedBlob {
        stored: packed,
        chunks: Some(chunks),
    })
}

// Only the same immutable slice, including its length, carries this digest.
fn packing_digest(bytes: &[u8], identity: Option<&BlobIdentity<'_>>) -> String {
    identity
        .filter(|id| std::ptr::eq(id.bytes, bytes))
        .map_or_else(|| sha256_hex(bytes), |id| id.sha256.clone())
}

fn store_chunk(
    path: &mut PathBuf,
    bytes: &[u8],
    identity: Option<&BlobIdentity<'_>>,
) -> Result<Chunk<'static>> {
    let sha256 = packing_digest(bytes, identity);
    push_chunk_file(path, &sha256)?;
    if path.try_exists()? {
        ensure!(
            bounded_file_eq(path, bytes, MAX_CHUNK)?,
            "shared blob collision"
        );
    } else {
        atomic_write(path, bytes)?;
    }
    path.pop();
    Ok(Chunk {
        sha256: Cow::Owned(sha256),
        bytes: bytes.len(),
    })
}

/// Ordinary JSON blobs remain readable. Packed bytes are verified both at each
/// chunk and as a complete payload before a caller parses canonical records.
pub fn unpack<'a>(session: &Path, stored: &'a [u8]) -> Result<Cow<'a, [u8]>> {
    Ok(unpack_checked(session, stored, None, None)?.0)
}

/// Reuse the descriptors from the same manifest whose data matched the write.
pub(crate) fn verified_chunk_files(
    session: &Path,
    stored: &[u8],
    requested: &BlobIdentity<'_>,
) -> Result<Vec<PathBuf>> {
    match matching_chunks(
        session,
        stored,
        requested,
        "content-addressed blob collision",
    )? {
        Some(chunks) => files_for_chunks(&chunks),
        None => Ok(Vec::new()),
    }
}

/// Return a smaller representation only after reading back its shared chunks.
pub(crate) fn compact_archive_payload(
    session: &Path,
    stored: &[u8],
    hash: String,
    expected_bytes: u64,
) -> Result<Option<Vec<u8>>> {
    let format = verify_expected(session, stored, &hash, expected_bytes)?;
    if matches!(format, BlobFormat::Chunked) || stored.len() < MIN_CHUNK {
        return Ok(None);
    }
    // Plain authenticated this exact immutable slice, not an earlier file read.
    let original = BlobIdentity {
        bytes: stored,
        sha256: hash,
    };
    let packed = original.pack(session)?.stored;
    if packed.len() >= stored.len() {
        return Ok(None);
    }
    matching_chunks(
        session,
        &packed,
        &original,
        "compacted payload differs from the original",
    )?;
    Ok(Some(packed))
}

fn matching_chunks<'a>(
    session: &Path,
    stored: &'a [u8],
    requested: &BlobIdentity<'a>,
    mismatch: &'static str,
) -> Result<Option<Vec<Chunk<'a>>>> {
    let (content, chunks) = unpack_checked(session, stored, None, Some(requested))?;
    let requested = requested.bytes;
    ensure!(
        std::ptr::eq(content.as_ref(), requested) || content.as_ref() == requested,
        mismatch
    );
    Ok(chunks)
}

/// The caller has already packed or verified these bytes.
pub(crate) fn chunk_files(stored: &[u8]) -> Result<Vec<PathBuf>> {
    let Some(body) = stored.strip_prefix(MAGIC) else {
        return Ok(Vec::new());
    };
    let manifest: Manifest<'_> = serde_json::from_slice(body)?;
    files_for_chunks(&manifest.chunks)
}

fn files_for_chunks(chunks: &[Chunk<'_>]) -> Result<Vec<PathBuf>> {
    chunks
        .iter()
        .map(|chunk| chunk_file(&chunk.sha256))
        .collect()
}

pub(crate) fn unpack_expected<'a>(
    session: &Path,
    stored: &'a [u8],
    sha256: &str,
    bytes: u64,
) -> Result<Cow<'a, [u8]>> {
    Ok(unpack_checked(session, stored, Some((sha256, bytes)), None)?.0)
}

fn checked_manifest<'a>(
    stored: &'a [u8],
    expected: Option<(&str, u64)>,
) -> Result<Option<Manifest<'a>>> {
    ensure!(
        stored.len() <= MAX_PAYLOAD_BYTES,
        "stored blob exceeds maximum"
    );
    let Some(body) = stored.strip_prefix(MAGIC) else {
        if let Some((hash, length)) = expected {
            ensure!(stored.len() as u64 == length, "journal blob size mismatch");
            ensure!(sha256_matches(stored, hash), "journal blob hash mismatch");
        }
        return Ok(None);
    };
    let manifest: Manifest<'_> = serde_json::from_slice(body)?;
    ensure!(
        manifest.bytes <= MAX_PAYLOAD_BYTES,
        "expanded blob exceeds maximum"
    );
    ensure!(
        !manifest.chunks.is_empty() && manifest.chunks.len() <= MAX_CHUNKS,
        "invalid shared blob chunk count"
    );
    if let Some((hash, length)) = expected {
        ensure!(
            manifest.bytes as u64 == length && manifest.sha256 == hash,
            "shared manifest differs from journal blob identity"
        );
    }
    Ok(Some(manifest))
}

fn chunk_end(chunk: &Chunk<'_>, start: usize, total: usize) -> Result<usize> {
    ensure!(
        chunk.bytes > 0 && chunk.bytes <= MAX_CHUNK && chunk.bytes <= total.saturating_sub(start),
        "shared blob chunk exceeds declared payload"
    );
    Ok(start + chunk.bytes)
}

fn read_verified_chunk(path: &mut PathBuf, chunk: &Chunk<'_>, content: &mut [u8]) -> Result<()> {
    push_chunk_file(path, &chunk.sha256)?;
    let count = bounded_read_into(path, MAX_CHUNK, content)?;
    ensure!(count == chunk.bytes, "shared blob chunk size mismatch");
    ensure!(
        sha256_matches(content, &chunk.sha256),
        "shared blob chunk hash mismatch"
    );
    path.pop();
    Ok(())
}

/// Physical encoding determined only after successful verification.
#[derive(Debug)]
pub(crate) enum BlobFormat {
    Plain,
    Chunked,
}

/// Verify exactly the same bytes as unpack_expected without keeping the body.
/// A repeated chunk must use the first observed bytes, even if its file later
/// changes; keep only chunks with another occurrence, and free after last use.
pub(crate) fn verify_expected(
    session: &Path,
    stored: &[u8],
    hash: &str,
    bytes: u64,
) -> Result<BlobFormat> {
    let Some(manifest) = checked_manifest(stored, Some((hash, bytes)))? else {
        return Ok(BlobFormat::Plain);
    };
    if let [chunk] = manifest.chunks.as_slice() {
        let end = chunk_end(chunk, 0, manifest.bytes)?;
        let mut content = vec![0; end];
        read_verified_chunk(&mut chunk_directory(session), chunk, &mut content)?;
        ensure!(end == manifest.bytes, "shared blob size mismatch");
        // The verified chunk is the entire payload. Bind its authenticated
        // digest to the manifest rather than hashing the same bytes twice.
        ensure!(chunk.sha256 == manifest.sha256, "shared blob hash mismatch");
        return Ok(BlobFormat::Chunked);
    }
    let mut last = HashMap::new();
    for (i, chunk) in manifest.chunks.iter().enumerate() {
        last.insert(chunk.sha256.as_ref(), i);
    }
    let mut repeating: HashMap<&str, Vec<u8>> = HashMap::new();
    let mut scratch = Vec::new();
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut used = 0;
    let mut path = chunk_directory(session);
    for (i, chunk) in manifest.chunks.iter().enumerate() {
        used = chunk_end(chunk, used, manifest.bytes)?;
        let key = chunk.sha256.as_ref();
        let later = last[key] != i;
        match repeating.entry(key) {
            Entry::Occupied(entry) => {
                let content = entry.get();
                ensure!(
                    content.len() == chunk.bytes,
                    "shared blob chunk size mismatch"
                );
                digest.update(content);
                if !later {
                    entry.remove();
                }
            }
            Entry::Vacant(entry) if later => {
                // Retain exactly the bytes filled by the verification read.
                let mut content = vec![0; chunk.bytes];
                read_verified_chunk(&mut path, chunk, &mut content)?;
                digest.update(&content);
                entry.insert(content);
            }
            Entry::Vacant(_) => {
                if scratch.is_empty() {
                    scratch.resize(MAX_CHUNK.min(manifest.bytes), 0);
                }
                let content = &mut scratch[..chunk.bytes];
                read_verified_chunk(&mut path, chunk, content)?;
                digest.update(content);
            }
        }
    }
    ensure!(used == manifest.bytes, "shared blob size mismatch");
    ensure!(
        digest_matches(digest.finish(), &manifest.sha256),
        "shared blob hash mismatch"
    );
    Ok(BlobFormat::Chunked)
}

fn unpack_checked<'a>(
    session: &Path,
    stored: &'a [u8],
    expected: Option<(&str, u64)>,
    compare: Option<&BlobIdentity<'a>>,
) -> Result<(Cow<'a, [u8]>, Option<Vec<Chunk<'a>>>)> {
    let Some(manifest) = checked_manifest(stored, expected)? else {
        return Ok((Cow::Borrowed(stored), None));
    };
    // While every chunk agrees, the caller's bytes are the verified prefix.
    // If not, retain the actual bytes and finish all checks before comparing.
    let mut bytes = compare
        .is_none()
        .then(|| Vec::with_capacity(manifest.bytes));
    let mut scratch = Vec::new();
    let mut start = 0;
    let requested = compare.map_or(&[][..], |identity| identity.bytes);
    // A chunk can occur many times in one payload. Index only ranges in our
    // output; a later unpack verifies its files independently.
    let mut verified = HashMap::new();
    let mut path = chunk_directory(session);
    for chunk in &manifest.chunks {
        let end = chunk_end(chunk, start, manifest.bytes)?;
        let vacant = match verified.entry(chunk.sha256.as_ref()) {
            Entry::Occupied(entry) => {
                let (offset, len): (usize, usize) = *entry.get();
                ensure!(len == chunk.bytes, "shared blob chunk size mismatch");
                let range = offset..offset + len;
                if bytes.is_none() && requested.get(start..end) != Some(&requested[range.clone()]) {
                    let mut observed = Vec::with_capacity(manifest.bytes);
                    observed.extend_from_slice(&requested[..start]);
                    bytes = Some(observed);
                }
                if let Some(bytes) = &mut bytes {
                    bytes.extend_from_within(range);
                }
                start = end;
                continue;
            }
            Entry::Vacant(entry) => entry,
        };
        let content = if let Some(bytes) = &mut bytes {
            bytes.resize(end, 0);
            &mut bytes[start..end]
        } else {
            if scratch.is_empty() {
                scratch.resize(MAX_CHUNK.min(manifest.bytes), 0);
            }
            &mut scratch[..chunk.bytes]
        };
        read_verified_chunk(&mut path, chunk, content)?;
        if bytes.is_none() {
            let content = &scratch[..chunk.bytes];
            if requested.get(start..end) != Some(content) {
                let mut observed = Vec::with_capacity(manifest.bytes);
                observed.extend_from_slice(&requested[..start]);
                observed.extend_from_slice(content);
                bytes = Some(observed);
            }
        }
        vacant.insert((start, chunk.bytes));
        start = end;
    }
    ensure!(start == manifest.bytes, "shared blob size mismatch");
    let bytes = match bytes {
        Some(bytes) => Cow::Owned(bytes),
        None => Cow::Borrowed(&requested[..start]),
    };
    // A borrowed complete body proved every chunk matches these immutable
    // bytes. Retain the previous hashing path for prefixes and mismatches.
    let matches = if let (Cow::Borrowed(content), Some(identity)) = (&bytes, compare)
        && content.len() == identity.bytes.len()
    {
        identity.sha256() == manifest.sha256.as_ref()
    } else {
        sha256_matches(&bytes, &manifest.sha256)
    };
    ensure!(matches, "shared blob hash mismatch");
    drop(verified);
    Ok((bytes, Some(manifest.chunks)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_packed_blob_checks_the_complete_borrowed_identity() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = [vec![0; MAX_CHUNK], vec![1; MAX_CHUNK], vec![0; MAX_CHUNK]].concat();
        let identity = BlobIdentity::new(&bytes).unwrap();
        let packed = identity.pack(dir.path()).unwrap();
        assert_eq!(
            verified_chunk_files(dir.path(), packed.as_bytes(), &identity).unwrap(),
            packed.chunk_files().unwrap(),
        );

        let prefix = pack(dir.path(), &bytes[..2 * MAX_CHUNK]).unwrap();
        let mut different = bytes.clone();
        different[0] = 3;
        let wrong = pack(dir.path(), &different).unwrap();
        for observed in [&prefix, &wrong] {
            assert_eq!(
                verified_chunk_files(dir.path(), observed, &identity)
                    .unwrap_err()
                    .to_string(),
                "content-addressed blob collision",
            );
        }

        let mut manifest: Manifest<'_> =
            serde_json::from_slice(&packed.as_bytes()[MAGIC.len()..]).unwrap();
        manifest.sha256 = Cow::Owned(manifest.sha256.to_ascii_uppercase());
        let mut broken = MAGIC.to_vec();
        serde_json::to_writer(&mut broken, &manifest).unwrap();
        assert_eq!(
            verified_chunk_files(dir.path(), &broken, &identity)
                .unwrap_err()
                .to_string(),
            "shared blob hash mismatch",
        );
        let chunk = dir
            .path()
            .join("blobs")
            .join(chunk_file(&manifest.chunks[1].sha256).unwrap());
        std::fs::write(&chunk, vec![2; manifest.chunks[1].bytes]).unwrap();
        assert_eq!(
            verified_chunk_files(dir.path(), &broken, &identity)
                .unwrap_err()
                .to_string(),
            "shared blob chunk hash mismatch",
        );
        std::fs::remove_file(&chunk).unwrap();
        let error = verified_chunk_files(dir.path(), &broken, &identity).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound,
        );
    }

    #[test]
    fn sole_verified_chunk_must_still_cover_the_manifest_and_match_its_digest() {
        let dir = tempfile::tempdir().unwrap();
        let content = vec![7; MIN_CHUNK];
        let packed = pack(dir.path(), &content).unwrap();
        let mut manifest: Manifest<'_> = serde_json::from_slice(&packed[MAGIC.len()..]).unwrap();
        assert_eq!(manifest.chunks.len(), 1);
        let check = |m: &Manifest<'_>| {
            let mut stored = MAGIC.to_vec();
            serde_json::to_writer(&mut stored, m).unwrap();
            verify_expected(dir.path(), &stored, &m.sha256, m.bytes as u64)
        };
        check(&manifest).unwrap();
        manifest.sha256 = Cow::Owned(sha256_hex(b"different body"));
        assert_eq!(
            check(&manifest).unwrap_err().to_string(),
            "shared blob hash mismatch"
        );
        manifest.bytes += 1;
        assert_eq!(
            check(&manifest).unwrap_err().to_string(),
            "shared blob size mismatch"
        );
    }

    fn payload() -> Vec<u8> {
        let mut state = 7_u64;
        (0..1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b'a' + (state % 26) as u8
            })
            .collect()
    }

    #[test]
    fn chunk_boundaries_match_the_persisted_layout() {
        // All zeroes have no natural cut. The two final bytes below make
        // the original Gear accumulator reach the cut mask exactly at MIN.
        let mut fixed = vec![0; MAX_CHUNK + 1];
        for len in [1, MIN_CHUNK - 1, MIN_CHUNK, MIN_CHUNK + 1, MAX_CHUNK + 1] {
            assert_eq!(chunk_len(&fixed[..len]), len.min(MAX_CHUNK));
        }
        fixed[MIN_CHUNK - 2..MIN_CHUNK].copy_from_slice(&[227, 180]);
        assert_eq!(chunk_len(&fixed), MIN_CHUNK);
        // Golden lengths from the original full scan, including a forced
        // maximum, natural cuts after resets, and the final short remainder.
        let mut state = 7_u64;
        let bytes: Vec<_> = (0..4 * MAX_CHUNK + 73)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let mut remaining = &bytes[..];
        for expected in [33240, 65536, 19642, 26104, 25984, 50094, 41617] {
            assert_eq!(chunk_len(remaining), expected);
            remaining = &remaining[expected..];
        }
        assert!(remaining.is_empty());
    }

    #[test]
    fn verification_of_repeated_and_unique_chunks_matches_unpack() {
        for layout in [[0, 1, 0, 1], [0, 1, 0, 2], [0, 1, 2, 3]] {
            let dir = tempfile::tempdir().unwrap();
            let bytes = layout.map(|byte| vec![byte; MAX_CHUNK]).concat();
            let packed = pack(dir.path(), &bytes).unwrap();
            let hash = sha256_hex(&bytes);
            let length = bytes.len() as u64;
            let verify = |stored: &[u8]| verify_expected(dir.path(), stored, &hash, length);
            let unpack = |stored: &[u8]| {
                unpack_expected(dir.path(), stored, &hash, length).map(|bytes| bytes.into_owned())
            };
            assert_eq!(unpack(&packed).unwrap(), bytes);
            assert!(matches!(verify(&packed).unwrap(), BlobFormat::Chunked));
            assert!(matches!(verify(&bytes).unwrap(), BlobFormat::Plain));
            let mut manifest: Manifest<'_> =
                serde_json::from_slice(&packed[MAGIC.len()..]).unwrap();
            assert_eq!(manifest.chunks.len(), layout.len());
            if layout[0] == layout[2] {
                assert_eq!(manifest.chunks[0].sha256, manifest.chunks[2].sha256);
                manifest.chunks[2].bytes -= 1;
                let mut invalid = MAGIC.to_vec();
                serde_json::to_writer(&mut invalid, &manifest).unwrap();
                assert_eq!(
                    verify(&invalid).unwrap_err().to_string(),
                    unpack(&invalid).unwrap_err().to_string()
                );
            }
            let path = dir
                .path()
                .join("blobs")
                .join(chunk_file(&manifest.chunks[1].sha256).unwrap());
            for length in [MAX_CHUNK, MAX_CHUNK - 1] {
                std::fs::write(&path, vec![42; length]).unwrap();
                assert_eq!(
                    verify(&packed).unwrap_err().to_string(),
                    unpack(&packed).unwrap_err().to_string()
                );
            }
        }
    }

    #[test]
    fn repeated_chunk_ranges_validate_lengths_and_are_local_to_one_unpack() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = [vec![0; MAX_CHUNK], vec![1; MAX_CHUNK], vec![0; MAX_CHUNK]].concat();
        let packed = pack(dir.path(), &bytes).unwrap();
        let mut manifest: Manifest<'_> = serde_json::from_slice(&packed[MAGIC.len()..]).unwrap();
        assert_eq!(manifest.chunks.len(), 3);
        assert_eq!(manifest.chunks[0].sha256, manifest.chunks[2].sha256);
        assert_eq!(unpack(dir.path(), &packed).unwrap(), bytes);
        manifest.chunks[2].bytes -= 1;
        let mut invalid = MAGIC.to_vec();
        serde_json::to_writer(&mut invalid, &manifest).unwrap();
        assert!(
            unpack(dir.path(), &invalid)
                .unwrap_err()
                .to_string()
                .contains("chunk size")
        );
        let path = dir
            .path()
            .join("blobs")
            .join(chunk_file(&manifest.chunks[0].sha256).unwrap());
        std::fs::write(path, vec![2; MAX_CHUNK]).unwrap();
        assert!(unpack(dir.path(), &packed).is_err());
    }

    #[test]
    fn fresh_pack_file_list_matches_parsed_order_and_keeps_repeated_paths() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = [vec![0; MAX_CHUNK], vec![1; MAX_CHUNK], vec![0; MAX_CHUNK]].concat();
        let packed = BlobIdentity::new(&bytes).unwrap().pack(dir.path()).unwrap();
        let paths = packed.chunk_files().unwrap();
        assert_eq!(paths, chunk_files(packed.as_bytes()).unwrap());
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0], paths[2]);
        assert_ne!(paths[0], paths[1]);
        assert_eq!(unpack(dir.path(), packed.as_bytes()).unwrap(), bytes);

        let legacy = br#"{"stock":true}"#;
        let raw = BlobIdentity::new(legacy).unwrap().pack(dir.path()).unwrap();
        assert_eq!(raw.as_bytes(), legacy);
        assert!(raw.chunk_files().unwrap().is_empty());
        assert_eq!(raw.chunk_files().unwrap(), chunk_files(legacy).unwrap());
    }

    #[test]
    fn shifted_payloads_share_chunks_and_restore_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let original = payload();
        let mut changed = b"new prefix".to_vec();
        changed.extend_from_slice(&original);
        for bytes in [&original, &changed] {
            let packed = pack(dir.path(), bytes).unwrap();
            assert_eq!(unpack(dir.path(), &packed).unwrap(), *bytes);
        }
        let total: u64 = std::fs::read_dir(dir.path().join("blobs/shared"))
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum();
        assert!(
            total < original.len() as u64 * 3 / 2,
            "shared bytes {total}"
        );
        assert_eq!(
            unpack(dir.path(), br#"{"old":true}"#).unwrap().as_ref(),
            br#"{"old":true}"#
        );
    }

    #[test]
    fn changed_or_missing_chunks_and_expansion_limits_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let packed = pack(dir.path(), &payload()).unwrap();
        let mut manifest: Manifest<'_> = serde_json::from_slice(&packed[MAGIC.len()..]).unwrap();
        let chunk = dir
            .path()
            .join("blobs")
            .join(chunk_file(&manifest.chunks[0].sha256).unwrap());
        let original = std::fs::read(&chunk).unwrap();
        std::fs::write(&chunk, vec![b'!'; original.len()]).unwrap();
        assert!(unpack(dir.path(), &packed).is_err());
        std::fs::remove_file(chunk).unwrap();
        assert!(unpack(dir.path(), &packed).is_err());
        manifest.bytes = MAX_PAYLOAD_BYTES + 1;
        let mut oversized = MAGIC.to_vec();
        serde_json::to_writer(&mut oversized, &manifest).unwrap();
        assert!(unpack(dir.path(), &oversized).is_err());
    }
}
