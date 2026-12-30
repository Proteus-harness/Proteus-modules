//! One worker-private checkpoint across idle turns, backed by an anonymous
//! file or the writer's existing pages for an oversized Conversation.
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
}

enum SavedHead {
    Journal(Box<catalog::WriterHead>, File),
    #[cfg(all(unix, feature = "private-conversation"))]
    Conversation(Box<conversation::WriterTip>, StagedFold),
    #[cfg(all(unix, feature = "private-conversation"))]
    Paged(Box<conversation::WriterTip>, Box<Fold>),
    #[cfg(all(unix, feature = "nano-standby"))]
    Parked(crate::fold::Parked),
}

impl SuspendedWriter {
    #[cfg(all(unix, feature = "nano-standby"))]
    pub(super) fn parked_for(&self, session: &SessionLocator) -> Option<&crate::fold::Parked> {
        match &self.head {
            SavedHead::Parked(parked) if &self.session == session => Some(parked),
            _ => None,
        }
    }

    pub(super) fn session(&self) -> &SessionLocator {
        &self.session
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    pub(super) fn paged_for(&self, session: &SessionLocator) -> bool {
        &self.session == session && matches!(self.head, SavedHead::Paged(..))
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    pub(super) fn restore_conversation(
        self,
        source: &mut conversation::WriterBackend,
        _dir: &Path,
    ) -> Result<Option<Fold>> {
        let (tip, fold) = match self.head {
            SavedHead::Conversation(tip, staged) => {
                let Ok(fold) = serde_json::from_reader(BufReader::new(staged.0)) else {
                    return Ok(None);
                };
                (tip, fold)
            }
            SavedHead::Paged(tip, fold) => (tip, *fold),
            #[cfg(feature = "nano-standby")]
            SavedHead::Parked(parked) => {
                return source
                    .recover_parked(_dir, self.session.session_id, parked)
                    .map(Some);
            }
            SavedHead::Journal(..) => return Ok(None),
        };
        Ok(source.restore_checkpoint(tip, &fold).then_some(fold))
    }

    pub(super) fn restore_journal(
        self,
        dir: &Path,
        kind: BackendKind,
    ) -> Option<(Box<catalog::WriterHead>, Fold)> {
        let (head, file) = match self.head {
            SavedHead::Journal(head, file) => (head, file),
            #[cfg(all(unix, feature = "private-conversation"))]
            SavedHead::Conversation(..) | SavedHead::Paged(..) => return None,
            #[cfg(all(unix, feature = "nano-standby"))]
            SavedHead::Parked(..) => return None,
        };
        let unchanged = match catalog::source_stamp(dir, kind) {
            Ok(observed) if &observed == head.stamps.as_ref() => true,
            // The current file cannot extend this worker-owned fold. Don't
            // deserialize it just to throw it away; the caller does a cold read.
            Ok(observed) if !can_extend(kind, &head.stamps, &observed) => return None,
            _ => false,
        };
        let fold = if unchanged {
            let fold = decode_journal_stage(&file)?;
            // Keep the fast path checks after decoding, so a slow stage read
            // cannot hide a concurrent source or attachment change.
            if catalog::durable::matches_blob_stamps(dir, &head.blobs) == Some(true)
                && head.matches_source(dir, kind)
            {
                return Some((head, fold));
            }
            Some(fold)
        } else {
            None
        };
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
        // A changed source must be a valid extension with all of its old
        // inventory present. Only load the staged history after those checks.
        let fold = match fold {
            Some(fold) => fold,
            None => decode_journal_stage(&file)?,
        };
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

fn decode_journal_stage(file: &File) -> Option<Fold> {
    #[cfg(test)]
    crate::diagnostics::suspended_journal_decode();
    serde_json::from_reader(BufReader::new(file)).ok()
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
        let bytes = read_conversation_stage(self.0)?;
        serde_json::from_slice(&bytes).ok()
    }

    pub(super) fn capture(dir: &Path, fold: &Fold) -> Option<Self> {
        Self::capture_bounded(dir, fold, MAX_BYTES)
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    pub(super) fn capture_conversation(dir: &Path, fold: &Fold) -> Option<Self> {
        Self::capture_bounded(dir, fold, CONVERSATION_BYTES)
    }

    // This is only a lower bound on the existing anonymous file size.
    // The writer's budget, serializer and all journal verification stay put.
    #[cfg(all(unix, feature = "private-conversation"))]
    #[inline(never)]
    pub(super) fn conversation_cannot_fit(fold: &Fold) -> bool {
        use proteus_contracts::model_standard::{CanonicalMessage, ContentPart, MessageRole};
        const LIMIT: usize = CONVERSATION_BYTES;
        const MAX_REMAINING: usize = LIMIT / 4;
        const OVERFLOW: &str = "suspended writer lower bound exceeded";
        let history = fold.validation.history();
        // Small/ordinary and oversized paged admissions follow their prior routes.
        if history.len() < 8192 || fold.payload_at_least(LIMIT) {
            return false;
        }
        let user = CanonicalMessage::text(MessageRole::User, "");
        let assistant = CanonicalMessage::text(MessageRole::Assistant, "");
        let (Ok(user_bytes), Ok(assistant_bytes)) = (
            crate::io::compact_json_len(&user),
            crate::io::compact_json_len(&assistant),
        ) else {
            return false;
        };
        let mut body = 0usize;
        for row in history {
            if row.phase.is_some()
                || row.name.is_some()
                || row.tool_call_id.is_some()
                || !row.metadata.is_null()
                || row.parts.is_cold()
                || row.parts.len() != 1
            {
                return false;
            }
            let (unit, shell_bytes) = match row.role {
                MessageRole::User => (&user.parts[0], user_bytes),
                MessageRole::Assistant => (&assistant.parts[0], assistant_bytes),
                _ => return false,
            };
            let part = &row.parts[0];
            let ContentPart::Text { text } = &part.payload else {
                return false;
            };
            if part.provenance != unit.provenance || part.scope != unit.scope {
                return false;
            }
            // IDs and the fixed shell have the same encoding length; JSON
            // string escaping can only increase the raw UTF-8 byte length.
            body = body
                .saturating_add(shell_bytes)
                .saturating_add(text.len())
                .saturating_add(1);
        }
        let remaining = LIMIT.saturating_sub(body - 1);
        if remaining > MAX_REMAINING {
            return false;
        }
        // This clone stays detached and is never applied or published.
        // Its Serde form is the same validator with an empty history array;
        // all omitted outer Fold fields only increase the staging bytes.
        let metadata = fold.validation.checkpoint_suffix(history.len());
        let sink = crate::io::limited_writer(std::io::sink(), remaining, OVERFLOW);
        serde_json::to_writer(sink, &metadata)
            .is_err_and(|error| error.is_io() && error.to_string() == OVERFLOW)
    }

    fn capture_bounded(dir: &Path, fold: &Fold, limit: usize) -> Option<Self> {
        if fold.payload_at_least(limit) {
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
            head: SavedHead::Journal(head, self.0),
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

    #[cfg(all(unix, feature = "nano-standby"))]
    pub(super) fn parked(&self, session: &SessionLocator) -> Option<&crate::fold::Parked> {
        self.suspended.as_ref()?.parked_for(session)
    }

    #[cfg(all(unix, feature = "nano-standby"))]
    pub(super) fn park_waiting_writer(&mut self, lease: &StorageWriterLease) {
        if self.suspended.is_some() {
            return;
        }
        let Ok(writer) = leased_writer(&mut self.writers, lease) else {
            return;
        };
        let WriterSource::Conversation(source) = &mut writer.backend else {
            return;
        };
        if !source.verified_files()
            || !writer
                .fold
                .as_mut()
                .is_some_and(|fold| crate::fold::Parked::prepare(source.root(), fold))
        {
            return;
        }
        source.release_caches();
        let fold = writer.fold.take().expect("prepared live writer");
        self.suspended = Some(SuspendedWriter {
            session: lease.session.clone(),
            head: SavedHead::Parked(crate::fold::Parked::freeze(fold)),
        });
        #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
        super::PARKED.set(true);
    }

    pub(super) fn suspend_writer(&mut self, lease: &StorageWriterLease) -> Result<bool> {
        #[cfg(all(unix, feature = "nano-standby"))]
        if self.parked(&lease.session).is_some() {
            leased_writer(&mut self.writers, lease)?;
            return Ok(false);
        }
        let writer = leased_writer(&mut self.writers, lease)?;
        let fold = writer.fold.take();
        let had_fold = fold.is_some();
        let head = match &mut writer.backend {
            WriterSource::Journal { head, .. } => head.take(),
            #[cfg(all(unix, feature = "private-conversation"))]
            WriterSource::Conversation(source) => {
                // A paged history larger than the checkpoint budget would
                // otherwise require a complete replay on every wakeup. Keep
                // just this worker's one slot, fenced by restore_checkpoint.
                if fold.as_ref().is_some_and(|fold| {
                    fold.payload_at_least(CONVERSATION_BYTES) && fold.can_keep_paged()
                }) && source.verified_files()
                {
                    if let (Some(tip), Some(fold)) = (source.suspend(), fold) {
                        self.suspended = Some(SuspendedWriter {
                            session: lease.session.clone(),
                            head: SavedHead::Paged(tip, Box::new(fold)),
                        });
                    }
                    return Ok(had_fold);
                }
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
                        head: SavedHead::Conversation(tip, staged),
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

#[cfg(all(unix, feature = "private-conversation"))]
fn read_conversation_stage(file: File) -> Option<Vec<u8>> {
    // Capture finished and rewound this anonymous file. Read its observed
    // extent into one allocation, not a growing copy next to the decoded fold.
    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    read_stage_extent(file, len)
}

#[cfg(all(unix, feature = "private-conversation"))]
fn read_stage_extent(mut file: File, len: usize) -> Option<Vec<u8>> {
    use std::io::{self, Read};
    if len > CONVERSATION_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    // Limiting the read to exactly the reserved extent avoids zero-filling a
    // temporary input before reading it, even when the stage is near its cap.
    let mut prefix = (&mut file).take(len as u64);
    if prefix.read_to_end(&mut bytes).ok()? != len {
        return None;
    }
    loop {
        match file.read(&mut [0]) {
            Ok(0) => return Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            _ => return None,
        }
    }
}

#[cfg(all(test, unix, feature = "private-conversation"))]
mod conversation_stage_tests {
    use super::*;
    use crate::tests::{Fixture, text};

    #[test]
    fn oversized_private_stage_is_not_loaded() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(CONVERSATION_BYTES as u64 + 1).unwrap();
        assert!(read_conversation_stage(file).is_none());
    }

    #[test]
    fn private_stage_rejects_changed_extent_and_invalid_json() {
        let stage = || {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b"invalid JSON").unwrap();
            file.rewind().unwrap();
            file
        };
        // The supplied size represents the extent observed before reading.
        assert!(read_stage_extent(stage(), 13).is_none()); // shortened
        assert!(read_stage_extent(stage(), 11).is_none()); // grew
        assert_eq!(read_stage_extent(stage(), 12).unwrap(), b"invalid JSON");
        assert!(StagedFold(stage()).decode().is_none());
    }

    #[test]
    fn writer_admission_reads_large_stage_into_one_exact_input_buffer() {
        let mut fixture = Fixture::new(BackendKind::Jsonl);
        let row = text(&"saved line π ".repeat(730_000));
        fixture.append(vec![row.clone()]);
        let (stage, decode, revision) = {
            let mut state = fixture.service.lock_state().unwrap();
            let fold = state.writer_fold(&fixture.lease).unwrap();
            let stage = StagedFold::capture_conversation(fixture.root.path(), fold).unwrap();
            let decode = StagedFold::capture_conversation(fixture.root.path(), fold).unwrap();
            (stage, decode, fold.revision())
        };
        let expected = stage.0.metadata().unwrap().len() as usize;
        let bytes = read_conversation_stage(stage.0).unwrap();
        assert_eq!(bytes.len(), expected);
        let capacity = bytes.capacity();
        eprintln!("admission stage input bytes {expected}; capacity {capacity}");
        drop(bytes);
        let restored = decode.decode().unwrap();
        assert_eq!(restored.revision(), revision);
        assert_eq!(restored.validation.history(), &[row]);
        assert_eq!(capacity, expected, "staged input retained spare capacity");
    }
}

#[cfg(all(test, unix, feature = "nano-standby"))]
mod standby_tests;
