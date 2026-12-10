use super::*;
use crate::codec;
use ::record_store::jsonl_frames::{append_complete_frame, complete_jsonl_offset, restore_offset};
use anyhow::{Context, ensure};
use proteus_contracts::storage::journal::JournalKind;
use ring::digest::{Context as HashContext, SHA256};
use std::{fs::File, path::PathBuf};

mod frames;
use frames::{PinnedFrames, ReadFrame};
#[cfg(test)]
use std::{fs::OpenOptions, io::Write};

#[derive(Default)]
pub(crate) struct Jsonl {
    committed_offset: Option<u64>,
    blob_threshold: usize,
    verified_nodes: codec::VerifiedNodes,
}
impl Jsonl {
    pub(crate) fn new() -> Self {
        Self {
            committed_offset: None,
            blob_threshold: codec::DEFAULT_BLOB_THRESHOLD,
            verified_nodes: Default::default(),
        }
    }

    pub(crate) fn replay_snapshot_with<T>(
        dir: &Path,
        id: SessionId,
        cut: Option<u64>,
        initialize: impl Fn(u64) -> T,
        apply: impl Fn(&mut T, JournalReadRecord, Option<String>, &dyn RecordSnapshot) -> Result<()>,
    ) -> Result<(Box<dyn RecordSnapshot>, T)> {
        ensure!(
            !dir.join(SQLITE_JOURNAL_FILE).try_exists()?,
            "session contains a SQLite journal; select its storage implementation or explicitly migrate it"
        );
        let (mut source, version) = JsonlSnapshot::pin(dir, id, None)?;
        let extent = source.extent();
        let observed = if cfg!(unix) {
            let fold = replay_records_with(&mut source, cut, initialize(extent), &apply)?;
            let fingerprint = source.consumed_fingerprint();
            if source.source_version()? == version {
                source.fingerprint = Some(fingerprint);
                return Ok((Box::new(source), fold));
            }
            Some(fingerprint)
        } else {
            None
        };

        // Discard the first attempt if the inode changed. Re-authenticate
        // the same pinned extent before replaying it, excluding any appends.
        let version = source.source_version()?;
        let fingerprint = source.frames.hash_fixed_prefix()?;
        ensure!(
            observed.is_none_or(|observed| observed == fingerprint),
            "journal complete prefix changed during snapshot capture"
        );
        source.fingerprint = Some(fingerprint);
        source.reset()?;
        source.fully_read = false;
        source.has_external_payloads = false;
        source.page_boundary = None;
        let fold = replay_records_with(&mut source, cut, initialize(extent), &apply)?;
        let replayed_version = source.source_version()?;
        if replayed_version != version {
            source.verify_fixed_prefix()?;
            ensure!(
                source.source_version()? == replayed_version,
                "journal changed during snapshot capture"
            );
        }
        Ok((Box::new(source), fold))
    }

    /// Read the visible records of an independently validated prefix. The
    /// caller checks the blob inventory as well as the physical journal hash.
    pub(crate) fn read_display_prefix(
        dir: &Path,
        id: SessionId,
        hint: &PrefixHint,
        last_seq: u64,
        mut observe: impl FnMut(JournalReadRecord) -> Result<()>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Box<dyn RecordSnapshot>> {
        #[derive(serde::Deserialize)]
        struct Header {
            session_seq: u64,
            kind: JournalKind,
        }
        ensure!(
            !dir.join(SQLITE_JOURNAL_FILE).try_exists()?,
            "session contains a SQLite journal"
        );
        let (mut source, version) = JsonlSnapshot::pin(dir, id, Some(hint))?;
        let mut line = Vec::new();
        let mut cache = ReplayReadCache::default();
        let mut sequence = 0;
        while let Some(record) = source.next_decoding(&mut line, |dir, id, payload| {
            ensure!(!cancelled(), "display snapshot capture canceled");
            let header: Header = serde_json::from_slice(payload)?;
            sequence += 1;
            ensure!(
                header.session_seq == sequence,
                "unexpected sequence in display source"
            );
            if header.kind.is_display_record() {
                let (record, _) = codec::decode_replaying(dir, id, payload, &mut cache)?;
                Ok((Some(record), true))
            } else {
                // The catalog already verified this row. Its bytes still
                // contribute to the pinned journal digest.
                Ok((None, true))
            }
        })? {
            if let Some(record) = record {
                observe(record)?;
            }
        }
        ensure!(sequence == last_seq, "display source revision changed");
        ensure!(
            source.source_version()? == version,
            "journal changed during display read"
        );
        source.reset()?;
        Ok(Box::new(source))
    }

    pub(crate) fn replay_after_prefix<T>(
        dir: &Path,
        id: SessionId,
        extent: u64,
        hash: HashContext,
        fold: T,
        apply: impl Fn(&mut T, JournalReadRecord) -> Result<()>,
    ) -> Result<(Box<dyn RecordSnapshot>, T)> {
        let (mut source, version) = JsonlSnapshot::pin(dir, id, None)?;
        ensure!(
            source.extent() >= extent,
            "journal shortened below suspended prefix"
        );
        ensure!(
            source.frames.hash_prefix(extent)?.as_ref() == hash.clone().finish().as_ref(),
            "suspended journal prefix changed"
        );
        source.frames.position(extent, hash)?;
        let fold = replay_records_with(&mut source, None, fold, &|fold, record, _, _| {
            apply(fold, record)
        })?;
        ensure!(
            source.source_version()? == version,
            "journal changed during suffix recovery"
        );
        source.fingerprint = Some(source.consumed_fingerprint());
        Ok((Box::new(source), fold))
    }
}

impl JournalBackend for Jsonl {
    fn snapshot(&mut self, dir: &Path, id: SessionId) -> Result<Box<dyn RecordSnapshot>> {
        ensure!(
            !dir.join(SQLITE_JOURNAL_FILE).try_exists()?,
            "session contains a SQLite journal; select its storage implementation or explicitly migrate it"
        );
        Ok(Box::new(JsonlSnapshot::open(dir, id, None)?))
    }
    fn snapshot_warm(
        &mut self,
        dir: &Path,
        id: SessionId,
        hint: &PrefixHint,
    ) -> Result<Box<dyn RecordSnapshot>> {
        ensure!(
            !dir.join(SQLITE_JOURNAL_FILE).try_exists()?,
            "session contains a SQLite journal"
        );
        Ok(Box::new(JsonlSnapshot::open(dir, id, Some(hint))?))
    }
    fn recover(&mut self, dir: &Path, _id: SessionId) -> Result<()> {
        ensure!(
            !dir.join(SQLITE_JOURNAL_FILE).try_exists()?,
            "session contains a SQLite journal; storage implementations cannot silently replace it"
        );
        let path = dir.join(JSONL_JOURNAL_FILE);
        let length = match File::open(&path) {
            Ok(mut file) => complete_jsonl_offset(&mut file)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        restore_offset(&path, length)?;
        self.committed_offset = Some(length);
        Ok(())
    }
    fn append(&mut self, dir: &Path, record: &JournalRecord) -> Result<Append> {
        let path = dir.join(JSONL_JOURNAL_FILE);
        let committed = self
            .committed_offset
            .context("JSONL writer must recover before append")?;
        restore_offset(&path, committed)?;
        let (line, blobs) =
            codec::encode_cached(dir, record, self.blob_threshold, &mut self.verified_nodes)?;
        let next = append_complete_frame(&path, committed, &line)?;
        self.committed_offset = Some(next);
        Ok(Append {
            extent: next,
            bytes: line,
            blobs,
        })
    }
}

struct PageBoundary {
    after: u64,
    offset: u64,
    hash: HashContext,
}

struct JsonlSnapshot {
    frames: PinnedFrames,
    dir: PathBuf,
    id: SessionId,
    fingerprint: Option<String>,
    has_external_payloads: bool,
    // A resident writer can attest semantics before this reader has scanned blobs.
    fully_read: bool,
    page_boundary: Option<PageBoundary>,
}
impl JsonlSnapshot {
    fn open(dir: &Path, id: SessionId, hint: Option<&PrefixHint>) -> Result<Self> {
        let (mut source, _) = Self::pin(dir, id, hint)?;
        if hint.is_none() {
            source.fingerprint = Some(source.frames.hash_fixed_prefix()?);
        }
        Ok(source)
    }

    fn pin(
        dir: &Path,
        id: SessionId,
        hint: Option<&PrefixHint>,
    ) -> Result<(Self, Option<SourceVersion>)> {
        let (frames, version) =
            PinnedFrames::pin(&dir.join(JSONL_JOURNAL_FILE), hint.map(|hint| hint.extent))?;
        let source = Self {
            frames,
            dir: dir.to_owned(),
            id,
            fingerprint: hint.map(|hint| hint.fingerprint.clone()),
            has_external_payloads: false,
            fully_read: false,
            page_boundary: None,
        };
        Ok((source, version))
    }

    fn next_decoding<T>(
        &mut self,
        line: &mut Vec<u8>,
        decode_record: impl FnOnce(&Path, SessionId, &[u8]) -> Result<(T, bool)>,
    ) -> Result<Option<T>> {
        let decoded = self.frames.next(line, |payload| {
            let (record, external) = decode_record(&self.dir, self.id, payload)?;
            self.has_external_payloads |= external;
            Ok(record)
        })?;
        match decoded {
            ReadFrame::Absent => Ok(None),
            ReadFrame::End => {
                if let Some(expected) = &self.fingerprint {
                    ensure!(
                        self.consumed_fingerprint() == *expected,
                        "journal complete prefix changed during snapshot read"
                    );
                }
                self.fully_read = true;
                Ok(None)
            }
            ReadFrame::Decoded(record) => Ok(Some(record)),
        }
    }
}

impl RecordSnapshot for JsonlSnapshot {
    fn at_pinned_end(&self) -> bool {
        self.frames.at_pinned_end()
    }

    fn page_cursor(&self) -> super::PageCursor {
        self.frames.cursor()
    }
    fn restore_page_cursor(&mut self, cursor: super::PageCursor) -> Result<()> {
        self.frames.position(cursor.position, cursor.hash)
    }

    fn source_version(&self) -> Result<Option<SourceVersion>> {
        self.frames.source_version()
    }
    fn verify_fixed_prefix(&self) -> Result<()> {
        ensure!(
            crate::io::digest_matches(
                self.frames.hash_prefix(self.frames.length())?,
                self.fingerprint(),
            ),
            "journal complete prefix changed during snapshot read"
        );
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        self.frames.position(0, HashContext::new(&SHA256))
    }
    fn remember_page_boundary(&mut self, after: u64) {
        let cursor = self.frames.cursor();
        self.page_boundary = Some(PageBoundary {
            after,
            offset: cursor.position,
            hash: cursor.hash,
        });
    }
    fn reset_for_page(&mut self, after: u64) -> Result<()> {
        if let Some(cut) = &self.page_boundary
            && cut.after == after
            && cut.offset >= self.frames.length() - cut.offset
            && !self.has_external_payloads
        {
            // An offset is not authority: authenticate all pinned bytes before
            // skipping older records. Resume hashing at the actual line boundary.
            self.verify_fixed_prefix()?;
            return self.frames.position(cut.offset, cut.hash.clone());
        }
        self.reset()
    }
    fn next(&mut self) -> Result<Option<JournalRecord>> {
        self.next_with_scratch(&mut Vec::new())
    }
    fn next_with_scratch(&mut self, line: &mut Vec<u8>) -> Result<Option<JournalRecord>> {
        self.next_decoding(line, codec::decode)
    }
    fn next_replaying(
        &mut self,
        line: &mut Vec<u8>,
        cache: &mut ReplayReadCache,
    ) -> Result<Option<JournalReadRecord>> {
        self.next_decoding(line, |dir, id, payload| {
            codec::decode_replaying(dir, id, payload, cache)
        })
    }
    fn next_capturing_external(
        &mut self,
        line: &mut Vec<u8>,
        witness: &mut Option<codec::ExternalWitness>,
    ) -> Result<Option<JournalRecord>> {
        self.next_decoding(line, |dir, id, payload| {
            codec::decode_with_witness(dir, id, payload, Some(witness))
        })
    }
    fn next_reauthenticating_external(
        &mut self,
        witness: codec::ExternalWitness,
        record: JournalRecord,
    ) -> Result<Option<JournalRecord>> {
        self.next_decoding(&mut Vec::new(), |dir, id, payload| {
            if witness.reauthenticate(dir, payload)? {
                return Ok((record, true));
            }
            drop(record);
            codec::decode(dir, id, payload)
        })
    }
    fn consumed_fingerprint(&self) -> String {
        crate::io::digest_hex(self.frames.read_hash().finish())
    }
    fn confirm_verified_data(&self) -> Result<bool> {
        if !self.fully_read || self.has_external_payloads {
            // Even an unchanged journal cannot prove blobs still exist.
            return Ok(false);
        }
        self.verify_fixed_prefix()?;
        Ok(true)
    }
    fn fingerprint(&self) -> &str {
        self.fingerprint.as_deref().expect("sealed JSONL snapshot")
    }
    fn read_hash(&self) -> ring::digest::Context {
        self.frames.read_hash()
    }
    fn extent(&self) -> u64 {
        self.frames.length()
    }
    fn prefix_fingerprint(&mut self, sequence: u64) -> Result<Option<String>> {
        self.reset()?;
        let mut found = (sequence == 0).then(|| crate::io::sha256_hex(b""));
        let mut line = Vec::new();
        while let Some(record) = self.next_with_scratch(&mut line)? {
            if record.session_seq == sequence {
                found = Some(self.consumed_fingerprint());
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
#[test]
fn buffer_capacity_tracks_the_pinned_extent_not_the_live_file() {
    use crate::BackendKind;
    use crate::tests::{Fixture, text};

    let mut f = Fixture::new(BackendKind::Jsonl);
    let dir = f.descriptor.local_path.clone().unwrap();
    let path = f.descriptor.record_location.clone().unwrap();
    let id = f.descriptor.session.session_id;
    let capacity = |snap: &JsonlSnapshot| snap.frames.buffer_capacity();
    std::fs::write(&path, []).unwrap();
    let mut empty = JsonlSnapshot::open(&dir, id, None).unwrap();
    assert_eq!(capacity(&empty), 0);

    let first = f.append(vec![text(&"x".repeat(1024))]).entry;
    let first_length = std::fs::metadata(&path).unwrap().len();
    let cold = JsonlSnapshot::open(&dir, id, None).unwrap();
    assert_eq!(capacity(&cold) as u64, first_length);
    let hint = PrefixHint {
        extent: first_length,
        fingerprint: cold.fingerprint().into(),
    };

    for _ in 0..6 {
        f.append(vec![text(&"y".repeat(16 * 1024))]);
    }
    assert!(empty.next().unwrap().is_none());
    let mut warm = JsonlSnapshot::open(&dir, id, Some(&hint)).unwrap();
    assert_eq!(capacity(&warm), capacity(&cold));
    for _ in 0..2 {
        assert_eq!(warm.next().unwrap().unwrap().entry, first);
        assert!(warm.next().unwrap().is_none());
        assert_eq!(warm.consumed_fingerprint(), hint.fingerprint);
        warm.reset().unwrap();
    }

    let complete = std::fs::metadata(&path).unwrap().len();
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"torn")
        .unwrap();
    let long = JsonlSnapshot::open(&dir, id, None).unwrap();
    assert_eq!(long.extent(), complete);
    assert_eq!(capacity(&long), 64 * 1024);
}
