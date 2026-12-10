//! A bounded, disposable UI checkpoint. Writer recovery never reads it.
use super::*;
use crate::display::DisplayWriter;
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES, StorageResumeState,
};
use ring::digest::{Context as Digest, SHA256};
use std::{
    fs::File,
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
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
    pub(super) fn checkpoint_writer_display(&mut self, session: &SessionLocator) {
        if !cfg!(unix) || !matches!(self.kind, BackendKind::Jsonl) {
            return;
        }
        let Some((fold, head)) = self
            .writers
            .get(session)
            .and_then(|writer| writer.fold.as_ref().zip(writer.head.as_ref()))
            .filter(|(_, head)| head.extent >= MIN_JOURNAL_BYTES)
        else {
            return;
        };
        let Ok(dir) = self.checked_path(session) else {
            return;
        };
        let prefix = views::PrefixCache {
            stamps: head.stamps.clone(),
            revision: fold.revision(),
            hint: crate::backend::PrefixHint {
                extent: head.extent,
                fingerprint: crate::io::digest_hex(head.hash.clone().finish()),
            },
            blob_digest: None,
        };
        if has_fingerprint(&dir, &prefix.hint.fingerprint)
            || !head.matches_source(&dir, self.kind)
            || catalog::durable::matches_blob_stamps(&dir, &head.blobs) != Some(true)
        {
            return;
        }
        let Ok(descriptor) = self.describe(session) else {
            return;
        };
        let summary = catalog::SessionListFacts::from_history(fold.validation.history())
            .with_descriptor(descriptor);
        // The exact same durable catalog is used by the startup/cache readers.
        catalog::durable::save(self.kind, &dir, &summary, &prefix, &head.blobs);
        save(&dir, session, &prefix, &fold.resume(session.session_id));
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
    let mut hash = Digest::new(&SHA256);
    hash.update(fingerprint.as_bytes());
    let checksum = {
        let mut stream = CheckpointWriter {
            out: BufWriter::new(file.as_file_mut()),
            hash,
            remaining: SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES,
        };
        serde_json::to_writer(&mut stream, &(session, state))?;
        stream.flush()?;
        stream.hash.finish()
    };
    file.seek(SeekFrom::Start(FINGERPRINT_BYTES as u64))?;
    file.write_all(checksum.as_ref())?;
    file.persist(dir.join(FILE))?;
    Ok(())
}

struct CheckpointWriter<W> {
    out: W,
    hash: Digest,
    remaining: usize,
}

impl<W: Write> Write for CheckpointWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::other("display checkpoint exceeds byte budget"));
        }
        let written = self.out.write(bytes)?;
        self.remaining -= written;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn read_state(
    dir: &Path,
    expected: &str,
    cancelled: &dyn Fn() -> bool,
) -> Option<(SessionLocator, StorageResumeState)> {
    // Inspect the header on the same regular file that supplies the payload.
    // A checkpoint for an older journal is disposable without reading its body.
    let mut file = File::open(dir.join(FILE)).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut header = [0; HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    let (fingerprint, checksum) = header.split_at(FINGERPRINT_BYTES);
    if fingerprint != expected.as_bytes() {
        return None;
    }

    let mut payload = Vec::new();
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
    serde_json::from_slice(&payload).ok()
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
    let (saved_session, state) = read_state(dir, &prefix.hint.fingerprint, cancelled)?;
    if &saved_session != session
        || state.conversation.revision != prefix.revision
        || state.usage.session_id != session.session_id
    {
        return None;
    }

    let mut display = DisplayWriter::for_jsonl(budget, prefix.hint.extent)?;
    let source = Jsonl::read_display_prefix(
        dir,
        session.session_id,
        &prefix.hint,
        prefix.revision.session_seq,
        |record| display.push(&record),
        cancelled,
    )
    .ok()?;
    let display = display.finish_projection(prefix.revision)?;
    let identity = StorageSnapshot {
        session: session.clone(),
        snapshot_id: Uuid::new_v4().to_string(),
        revision: prefix.revision,
        content_sha256: prefix.hint.fingerprint.clone(),
    };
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
