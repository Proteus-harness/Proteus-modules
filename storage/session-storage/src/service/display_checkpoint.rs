//! A bounded, disposable UI checkpoint. Writer recovery never reads it.
use super::*;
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
    prefix: &views::PrefixCache,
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
        let Ok(dir) = self.checked_path(session) else {
            return;
        };
        let hint = head.prefix_hint();
        if has_fingerprint(&dir, &hint.fingerprint)
            || !head.matches_source(&dir, self.kind)
            || catalog::durable::matches_blob_stamps(&dir, &head.blobs) != Some(true)
        {
            return;
        }
        let Ok(descriptor) = self.describe(session) else {
            return;
        };
        let prefix = views::PrefixCache {
            stamps: Arc::new((*head.stamps).clone()),
            revision: fold.revision(),
            hint,
            blob_digest: None,
        };
        let summary = catalog::SessionListFacts::from_history(fold.validation.history())
            .with_descriptor(descriptor);
        // The exact same durable catalog is used by the startup/cache readers.
        catalog::durable::save(self.kind, &dir, &summary, &prefix, &head.blobs);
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
    file.take(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES as u64 + 1)
        .read_to_end(&mut payload)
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
) -> Option<(SnapshotState, StorageDisplaySnapshot, views::PrefixCache)> {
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

    let mut display = DisplayWriter::for_jsonl(budget, prefix.hint.extent)?;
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
    let mut snapshot = SnapshotState::new(identity.clone(), source, false, None).ok()?;
    snapshot.display = Some(display);
    let projection = StorageDisplaySnapshot {
        snapshot: identity,
        state,
    };
    Some((snapshot, projection, prefix))
}
