//! A worker-owned file keeps the last verified writer fold across idle turns.
//! It has no durable name and cannot be loaded by a different worker.
use super::*;
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Seek, Write},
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
        && current[2] == previous[2]
        && current[0]
            .as_ref()
            .zip(previous[0].as_ref())
            .is_some_and(|(new, old)| new.same_file(old))
}

// The staged fold does not keep a copy of the source inventory. Its owner
// attaches that inventory only once the corresponding head can be offered.
pub(super) struct StagedFold(File);

impl StagedFold {
    pub(super) fn capture(dir: &Path, fold: &Fold) -> Option<Self> {
        let mut file = tempfile::tempfile_in(dir).ok()?;
        let stream = LimitedWriter {
            out: &mut file,
            remaining: MAX_BYTES,
        };
        let mut stream = BufWriter::new(stream);
        serde_json::to_writer(&mut stream, fold).ok()?;
        stream.flush().ok()?;
        drop(stream);
        file.rewind().ok()?;
        Some(Self(file))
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

struct LimitedWriter<W> {
    out: W,
    remaining: usize,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::other("suspended writer exceeds its byte budget"));
        }
        let count = self.out.write(bytes)?;
        self.remaining -= count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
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
        self.writer(lease)?;
        self.checkpoint_writer_display(&lease.session);
        let writer = self.writer(lease)?;
        let fold = writer.fold.take();
        let head = writer.head.take();
        let had_fold = fold.is_some();
        if matches!(self.kind, BackendKind::Jsonl)
            && let (Some(fold), Some(head)) = (fold, head)
            && let Ok(dir) = checked_path(&lease.session)
            && let Some(staged) = StagedFold::capture(&dir, &fold)
        {
            self.suspended = Some(staged.bind(lease.session.clone(), head));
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
