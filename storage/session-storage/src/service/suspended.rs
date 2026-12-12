//! A worker-owned file keeps the last verified writer fold across idle turns.
//! It has no durable name and cannot be loaded by a different worker.
use super::*;
use std::{
    fs::File,
    io::{BufReader, BufWriter, Seek, Write},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct SuspendedWriter {
    session: SessionLocator,
    head: catalog::WriterHead,
    file: File,
}

impl SuspendedWriter {
    pub(super) fn session(&self) -> &SessionLocator {
        &self.session
    }

    pub(super) fn restore(
        self,
        dir: &Path,
        kind: BackendKind,
    ) -> Option<(catalog::WriterHead, Fold)> {
        let unchanged = match catalog::source_stamp(dir, kind) {
            Ok(observed) if &observed == self.head.stamps.as_ref() => true,
            // The current file cannot extend this worker-owned fold. Don't
            // deserialize it just to throw it away; the caller does a cold read.
            Ok(observed) if !can_extend(kind, &self.head.stamps, &observed) => return None,
            _ => false,
        };
        let fold = serde_json::from_reader(BufReader::new(self.file)).ok()?;
        if unchanged
            && catalog::durable::matches_blob_stamps(dir, &self.head.blobs) == Some(true)
            && self.head.matches_source(dir, kind)
        {
            return Some((self.head, fold));
        }
        let stamps = catalog::source_stamp(dir, kind).ok()?;
        if !can_extend(kind, &self.head.stamps, &stamps) {
            return None;
        }
        let blobs = catalog::durable::blob_stamps(dir)?;
        if !self
            .head
            .blobs
            .iter()
            .all(|(path, stamp)| blobs.get(path) == Some(stamp))
        {
            return None;
        }
        // The new inventory covers the entire saved prefix. Only it is
        // needed for the post-replay check and the restored writer head.
        drop(self.head.blobs);
        let id = self.session.session_id;
        let (source, fold) = Jsonl::replay_after_prefix(
            dir,
            id,
            self.head.extent,
            self.head.hash,
            fold,
            |fold: &mut Fold, record| fold.apply_replayed(id, record),
        )
        .ok()?;
        if !catalog::source_matches(dir, kind, &stamps).ok()?
            || catalog::durable::matches_blob_stamps(dir, &blobs) != Some(true)
        {
            return None;
        }
        Some((
            catalog::WriterHead {
                stamps: Box::new(stamps),
                blobs,
                extent: source.extent(),
                hash: source.read_hash(),
            },
            fold,
        ))
    }
}

fn can_extend(
    kind: BackendKind,
    previous: &catalog::SourceStamp,
    current: &catalog::SourceStamp,
) -> bool {
    matches!(kind, BackendKind::Jsonl)
        && cfg!(unix)
        && catalog::same_journal_file_and_metadata(previous, current)
}

// The staged fold does not keep a copy of the source inventory. Its owner
// attaches that inventory only once the corresponding head can be offered.
pub(super) struct StagedFold(File);

impl StagedFold {
    pub(super) fn capture(dir: &Path, fold: &Fold) -> Option<Self> {
        // Raw text alone can rule out capture without serializing. For a
        // larger estimate that also counts JSON fields, confirm the refusal
        // with the actual bounded writer before skipping the temporary file.
        if fold.history_json_exceeds_limit(MAX_BYTES)
            && (crate::snapshot::history_text_at_least(fold.validation.history(), MAX_BYTES)
                || Self::write_snapshot(std::io::sink(), fold).is_none())
        {
            return None;
        }
        let mut file = tempfile::tempfile_in(dir).ok()?;
        Self::write_snapshot(&mut file, fold)?;
        file.rewind().ok()?;
        Some(Self(file))
    }

    fn write_snapshot(writer: impl Write, fold: &Fold) -> Option<()> {
        let stream = crate::io::limited_writer(
            writer,
            MAX_BYTES,
            "suspended writer exceeds its byte budget",
        );
        let mut stream = BufWriter::new(stream);
        serde_json::to_writer(&mut stream, fold).ok()?;
        stream.flush().ok()
    }

    pub(super) fn bind(
        self,
        session: SessionLocator,
        head: catalog::WriterHead,
    ) -> SuspendedWriter {
        SuspendedWriter {
            session,
            head,
            file: self.0,
        }
    }
}

impl State {
    pub(super) fn needs_suspended_writer(&self, session: &SessionLocator) -> bool {
        self.suspended.is_none()
            && self
                .writers
                .get(session)
                .is_none_or(|writer| writer.fold.is_none())
    }

    pub(super) fn offer_suspended_writer(&mut self, saved: SuspendedWriter) {
        if self.needs_suspended_writer(saved.session()) {
            self.suspended = Some(saved);
        }
    }

    pub(super) fn suspend_writer(&mut self, lease: &StorageWriterLease) -> Result<bool> {
        let writer = self.writer(lease)?;
        let fold = writer.fold.take();
        let head = writer.head.take();
        let had_fold = fold.is_some();
        writer.backend.discard_fold_projection();
        if matches!(self.kind, BackendKind::Jsonl)
            && let (Some(fold), Some(head)) = (fold, head)
        {
            // Recovery must capture the full validator. Once captured (or declined),
            // the display checkpoint can consume its messages rather than clone them.
            let staged = checked_path(&lease.session)
                .ok()
                .and_then(|dir| StagedFold::capture(&dir, &fold));
            self.checkpoint_writer_display(&lease.session, fold, &head);
            if let Some(staged) = staged {
                self.suspended = Some(staged.bind(lease.session.clone(), head));
            }
        }
        Ok(had_fold)
    }

    pub(super) fn discard_suspended_writer(&mut self, session: &SessionLocator) {
        if self
            .suspended
            .as_ref()
            .is_some_and(|saved| saved.session() == session)
        {
            self.suspended = None;
        }
    }
}
