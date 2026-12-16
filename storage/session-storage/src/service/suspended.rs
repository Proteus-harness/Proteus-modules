//! A worker-owned file keeps the last verified writer fold across idle turns.
//! It has no durable name and cannot be loaded by a different worker.
use super::{catalog::durable::matches_source_and_blobs, *};
use std::{
    fs::File,
    io::{BufReader, BufWriter, Seek, Write},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) const CONVERSATION_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct SuspendedWriter {
    session: SessionLocator,
    head: SavedHead,
    file: File,
}

enum SavedHead {
    Journal(Box<catalog::WriterHead>),
    #[cfg(all(unix, feature = "private-conversation"))]
    Conversation(Box<conversation::WriterTip>),
}

impl SuspendedWriter {
    pub(super) fn session(&self) -> &SessionLocator {
        &self.session
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    pub(super) fn restore_conversation(
        self,
        source: &mut conversation::WriterBackend,
    ) -> Option<Fold> {
        let SavedHead::Conversation(tip) = self.head else {
            return None;
        };
        let fold = serde_json::from_reader(BufReader::new(self.file)).ok()?;
        source.restore_checkpoint(tip, &fold).then_some(fold)
    }

    pub(super) fn restore_journal(
        self,
        dir: &Path,
        kind: BackendKind,
    ) -> Option<(Box<catalog::WriterHead>, Fold)> {
        let head = match self.head {
            SavedHead::Journal(head) => head,
            #[cfg(all(unix, feature = "private-conversation"))]
            SavedHead::Conversation(_) => return None,
        };
        let unchanged = match catalog::source_stamp(dir, kind) {
            Ok(observed) if &observed == head.stamps.as_ref() => true,
            // The current file cannot extend this worker-owned fold. Don't
            // deserialize it just to throw it away; the caller does a cold read.
            Ok(observed) if !can_extend(kind, &head.stamps, &observed) => return None,
            _ => false,
        };
        let fold = serde_json::from_reader(BufReader::new(self.file)).ok()?;
        if unchanged
            && catalog::durable::matches_blob_stamps(dir, &head.blobs) == Some(true)
            && head.matches_source(dir, kind)
        {
            return Some((head, fold));
        }
        let stamps = catalog::source_stamp(dir, kind).ok()?;
        if !can_extend(kind, &head.stamps, &stamps) {
            return None;
        }
        let blobs = catalog::durable::blob_stamps(dir)?;
        if !head
            .blobs
            .iter()
            .all(|(path, stamp)| blobs.get(path) == Some(stamp))
        {
            return None;
        }
        // The new inventory covers the entire saved prefix. Only it is
        // needed for the post-replay check and the restored writer head.
        drop(head.blobs);
        let id = self.session.session_id;
        let (frames, fold) =
            Jsonl::replay_after_prefix(dir, id, head.extent, head.hash, fold).ok()?;
        if !matches_source_and_blobs(dir, kind, &stamps, &blobs).ok()? {
            return None;
        }
        let (extent, hash) = frames.writer_head();
        Some((
            Box::new(catalog::WriterHead {
                stamps: Box::new(stamps),
                blobs,
                extent,
                hash,
            }),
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
    #[cfg(all(unix, feature = "private-conversation"))]
    pub(super) fn file(&self) -> &File {
        &self.0
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    pub(super) fn decode(self) -> Option<Fold> {
        use std::io::Read;
        let mut bytes = Vec::new();
        self.0
            .take(CONVERSATION_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub(super) fn capture(dir: &Path, fold: &Fold) -> Option<Self> {
        Self::capture_bounded(dir, fold, MAX_BYTES)
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    pub(super) fn capture_conversation(dir: &Path, fold: &Fold) -> Option<Self> {
        Self::capture_bounded(dir, fold, CONVERSATION_BYTES)
    }

    fn capture_bounded(dir: &Path, fold: &Fold, limit: usize) -> Option<Self> {
        // Raw text alone can rule out capture without serializing. For a
        // larger estimate that also counts JSON fields, confirm the refusal
        // with the actual bounded writer before skipping the temporary file.
        if fold.history_json_exceeds_limit(limit)
            && (crate::fold::history_text_at_least(fold.validation.history(), limit)
                || Self::write_snapshot(std::io::sink(), fold, limit).is_none())
        {
            return None;
        }
        let mut file = tempfile::tempfile_in(dir).ok()?;
        Self::write_snapshot(&mut file, fold, limit)?;
        file.rewind().ok()?;
        Some(Self(file))
    }

    fn write_snapshot(writer: impl Write, fold: &Fold, limit: usize) -> Option<()> {
        let stream =
            crate::io::limited_writer(writer, limit, "suspended writer exceeds its byte budget");
        let mut stream = BufWriter::new(stream);
        serde_json::to_writer(&mut stream, fold).ok()?;
        stream.flush().ok()
    }

    pub(super) fn bind(
        self,
        session: SessionLocator,
        head: Box<catalog::WriterHead>,
    ) -> SuspendedWriter {
        SuspendedWriter {
            session,
            head: SavedHead::Journal(head),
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
        let writer = leased_writer(&mut self.writers, lease)?;
        let fold = writer.fold.take();
        let had_fold = fold.is_some();
        let head = match &mut writer.backend {
            WriterSource::Journal { head, .. } => head.take(),
            #[cfg(all(unix, feature = "private-conversation"))]
            WriterSource::Conversation(source) => {
                let staged = fold
                    .as_ref()
                    .filter(|_| !source.has_working_state() && source.verified_files())
                    .and_then(|fold| {
                        StagedFold::capture_conversation(&checked_path(&lease.session).ok()?, fold)
                    });
                if let Some(staged) = &staged {
                    source.checkpoint_conversation(&staged.0);
                }
                if let (Some(tip), Some(staged)) = (source.suspend(), staged) {
                    self.suspended = Some(SuspendedWriter {
                        session: lease.session.clone(),
                        head: SavedHead::Conversation(tip),
                        file: staged.0,
                    });
                }
                return Ok(had_fold);
            }
        };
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
