//! A bounded, disposable UI checkpoint. Writer recovery never reads it.
use super::{catalog::durable::matches_source_and_blobs, *};
use crate::display::DisplayWriter;
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES, StorageResumeState,
};
use ring::digest::{Context as Digest, SHA256};
use std::{
    fs::File,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
};

const FILE: &str = ".storage-display-v1";
const MIN_JOURNAL_BYTES: u64 = 1024 * 1024;
const FINGERPRINT_BYTES: usize = 64;
const CHECKSUM_BYTES: usize = 32;
const HEADER_BYTES: usize = FINGERPRINT_BYTES + CHECKSUM_BYTES;

fn has_fingerprint(dir: &Path, expected: &str) -> bool {
    File::open(dir.join(FILE)).is_ok_and(|mut file| {
        // A matching fingerprint alone can survive truncation. Do not skip a
        // writer checkpoint when even the envelope or its payload is missing.
        let mut prefix = [0; HEADER_BYTES + 1];
        file.read_exact(&mut prefix).is_ok() && &prefix[..FINGERPRINT_BYTES] == expected.as_bytes()
    })
}

pub(super) fn save(
    dir: &Path,
    session: &SessionLocator,
    prefix: &catalog::PrefixCache,
    state: &StorageResumeState,
) {
    if cfg!(unix)
        && prefix.hint.extent >= MIN_JOURNAL_BYTES
        && prefix.hint.fingerprint.len() == FINGERPRINT_BYTES
        && prefix.revision == state.conversation.revision
    {
        let _ = save_file(dir, session, &prefix.hint.fingerprint, state);
    }
}

impl State {
    /// Publish directly from the validated writer before releasing its history.
    pub(super) fn checkpoint_writer_display(
        &self,
        session: &SessionLocator,
        fold: Fold,
        head: &catalog::WriterHead,
    ) {
        if !cfg!(unix)
            || !matches!(self.kind, BackendKind::Jsonl)
            || head.extent < MIN_JOURNAL_BYTES
        {
            return;
        }
        let Ok(dir) = checked_path(session) else {
            return;
        };
        let hint = head.prefix_hint();
        if has_fingerprint(&dir, &hint.fingerprint)
            || !matches_source_and_blobs(&dir, self.kind, &head.stamps, &head.blobs)
                .unwrap_or(false)
        {
            return;
        }
        let Ok(descriptor) = self.describe(session) else {
            return;
        };
        let prefix = catalog::PrefixCache::from_observation(
            Arc::new((*head.stamps).clone()),
            fold.revision(),
            hint,
            None,
        );
        let summary = catalog::SessionListFacts::from_writer(&fold).with_descriptor(descriptor);
        // The exact same durable catalog is used by the startup/cache readers.
        catalog::durable::save(self.kind, &dir, &summary, &prefix, &head.blobs);
        if fold.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES) {
            return;
        }
        save(
            &dir,
            session,
            &prefix,
            &fold.into_resume(session.session_id),
        );
    }
}

fn save_file(
    dir: &Path,
    session: &SessionLocator,
    fingerprint: &str,
    state: &StorageResumeState,
) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(fingerprint.as_bytes())?;
    file.write_all(&[0; CHECKSUM_BYTES])?;
    // The header is already written. Seed the digest with its fingerprint,
    // then batch JSON fragments before hashing, not just before file writes.
    let mut hash = crate::io::Sha256Writer::with_prefix(file.as_file_mut(), fingerprint.as_bytes());
    {
        let mut output = BufWriter::new(&mut hash);
        let stream = crate::io::limited_writer(
            &mut output,
            SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES,
            "display checkpoint exceeds byte budget",
        );
        serde_json::to_writer(stream, &(session, state))?;
        output.flush()?;
    }
    let checksum = hash.finish();
    file.seek(SeekFrom::Start(FINGERPRINT_BYTES as u64))?;
    file.write_all(checksum.as_ref())?;
    file.persist(dir.join(FILE))?;
    Ok(())
}

fn read_checkpoint_body(
    input: impl Read,
    payload: &mut Vec<u8>,
    budget: u64,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<usize> {
    use std::io::{Error, Result};

    struct Cancellable<R, C>(R, C);
    impl<R: Read, C: Fn() -> bool> Read for Cancellable<R, C> {
        fn read(&mut self, output: &mut [u8]) -> Result<usize> {
            if (self.1)() {
                return Err(Error::other("display checkpoint read canceled"));
            }
            let count = output.len().min(64 * 1024);
            self.0.read(&mut output[..count])
        }
    }

    Cancellable(input.take(budget), cancelled).read_to_end(payload)
}

#[cfg(test)]
mod body_read_tests {
    use super::*;
    use std::{cell::Cell, io};

    struct Payload<'a> {
        total: usize,
        read: &'a Cell<usize>,
    }

    impl Read for Payload<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = output.len().min(self.total - self.read.get());
            output[..count].fill(b' ');
            self.read.set(self.read.get() + count);
            Ok(count)
        }
    }

    #[test]
    fn canceled_checkpoint_stops_before_reading_the_remaining_body() {
        let read = Cell::new(0);
        let mut payload = Vec::with_capacity(2 * 1024 * 1024);
        let total = payload.capacity();
        let input = Payload { total, read: &read };
        assert!(
            read_checkpoint_body(input, &mut payload, total as u64, &|| read.get() > 0).is_err()
        );
        assert!((1..=64 * 1024).contains(&read.get()));
    }

    #[test]
    fn body_read_respects_budget_and_keeps_prefix_without_cancellation() {
        let read = Cell::new(0);
        let mut payload = vec![b'+'];
        let input = Payload {
            total: 100_000,
            read: &read,
        };
        assert_eq!(
            read_checkpoint_body(input, &mut payload, 75_000, &|| false).unwrap(),
            75_000
        );
        assert_eq!(read.get(), 75_000);
        assert_eq!(payload.len(), 75_001);
        assert_eq!(payload[0], b'+');
        assert!(payload[1..].iter().all(|byte| *byte == b' '));
    }
}

fn verified_payload(dir: &Path, expected: &str, cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    // Inspect the header on the same regular file that supplies the payload.
    // A checkpoint for an older journal is disposable without reading its body.
    let mut file = File::open(dir.join(FILE)).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut header = [0; HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    let (fingerprint, checksum) = header.split_at(FINGERPRINT_BYTES);
    if fingerprint != expected.as_bytes() {
        return None;
    }

    // The open file's length is only a capacity hint after the header
    // matches. Still check actual bytes, EOF and the checksum below.
    let hint = metadata.len().saturating_sub(HEADER_BYTES as u64);
    let mut payload = Vec::new();
    if hint <= SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES as u64 {
        // Failed reservations fall back to the original incremental read.
        let _ = payload.try_reserve_exact(hint as usize);
    }
    read_checkpoint_body(
        file,
        &mut payload,
        SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES as u64 + 1,
        cancelled,
    )
    .ok()?;
    if payload.len() > SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES || cancelled() {
        return None;
    }
    let mut hash = Digest::new(&SHA256);
    hash.update(fingerprint);
    hash.update(&payload);
    if hash.finish().as_ref() != checksum {
        return None;
    }
    Some(payload)
}

pub(super) fn project(
    dir: &Path,
    session: &SessionLocator,
    stamps: &catalog::SourceStamp,
    budget: u64,
    cancelled: &dyn Fn() -> bool,
) -> Option<(views::PreparedDisplay, catalog::PrefixCache)> {
    if !cfg!(unix) || !dir.join(FILE).is_file() {
        return None;
    }
    let (_, prefix) = catalog::durable::load_facts_with_cancellation(
        BackendKind::Jsonl,
        dir,
        session,
        stamps,
        cancelled,
    )?;
    let payload = verified_payload(dir, &prefix.hint.fingerprint, cancelled)?;

    let mut display = DisplayWriter::new(budget, Some(prefix.hint.extent))?;
    let source = Jsonl::read_display_prefix(
        dir,
        session.session_id,
        &prefix.hint,
        prefix.revision.session_seq,
        |record| {
            let at_end = record.session_seq == prefix.revision.session_seq;
            display.push_owned(record.into_record(), at_end)
        },
        cancelled,
    )
    .ok()?;
    let display = display.finish_projection(prefix.revision)?;
    // Append-only and over-budget stages fall back to canonical history. Do
    // not materialize another complete resume tree until the stage will serve.
    let (saved_session, state): (SessionLocator, StorageResumeState) =
        serde_json::from_slice(&payload).ok()?;
    drop(payload);
    if &saved_session != session
        || state.conversation.revision != prefix.revision
        || state.usage.session_id != session.session_id
    {
        return None;
    }

    let identity = views::fresh_snapshot(saved_session, prefix.revision, &prefix.hint.fingerprint);
    // This snapshot can serve the display stage. Its saved state is never an
    // in-process witness for writer admission or canonical snapshot reads.
    let snapshot = SnapshotState::new(identity, source, false, None).ok()?;
    Some((snapshot.project(state, display), prefix))
}
