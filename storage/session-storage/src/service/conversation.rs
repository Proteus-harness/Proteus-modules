//! The stock session service owns canonical facts after a prepared cutover.
//! A single projection consumes the sealed base followed by the pinned tail.

use super::{control::ConversationOwner, prepared, *};
use crate::backend::{Append, PageCursor, RecordSnapshot};
use record_store::object_io::lower_hex;
use record_store::{
    sqlite_conversation::{
        CanonicalAppend, CanonicalRecord, CanonicalRevision, CanonicalSnapshot, CanonicalWriter,
    },
    sqlite_stage::PinnedStage,
};
use sha2::{Digest, Sha256 as HashContext};
mod checkpoint;
pub(crate) mod repack;
use std::sync::{Arc, Mutex as StageMutex};

/// Companion of the canonical journal, not of the archived legacy stage.
pub(super) fn wal_path(journal: &Path) -> PathBuf {
    journal.with_file_name("conversation.sqlite-wal")
}

pub(super) fn owner(path: &Path) -> Result<Option<ConversationOwner>> {
    let state = control::load_locator_state(path)?;
    Ok(state.conversation.filter(|_| !state.deleted))
}

// The owner fixes the live carrier and its sealed donor boundary.
pub(super) fn open_tail(owner: &ConversationOwner) -> Result<CanonicalSnapshot> {
    CanonicalSnapshot::open(
        &owner.root,
        &prepared::carrier(&owner.launch),
        owner.source_revision.session_seq,
    )
}

fn revision(value: CanonicalRevision) -> StorageRevision {
    StorageRevision {
        session_seq: value.session_seq,
        history_revision: value.history_revision,
    }
}

fn position(value: StorageRevision) -> CanonicalRevision {
    CanonicalRevision {
        session_seq: value.session_seq,
        history_revision: value.history_revision,
    }
}

pub(super) fn decode(
    root: &Path,
    id: SessionId,
    sequence: u64,
    key: Uuid,
    body: &[u8],
) -> Result<JournalRecord> {
    crate::diagnostics::decoded();
    let mut record: JournalRecord = serde_json::from_slice(body)?;
    ensure!(
        record.schema_version == JOURNAL_SCHEMA_VERSION
            && record.session_id == id
            && record.session_seq == sequence
            && record.record_id == key,
        "Conversation journal row identity mismatch"
    );
    attachments::bind_image_paths(root, &mut record.entry)?;
    Ok(record)
}

// A stale display cache may ask for a plain snapshot immediately before
// acquiring the writer. Preserve that full replay for large conversations.
pub(super) fn validated_snapshot(
    owner: &ConversationOwner,
    id: SessionId,
    admission: Option<&mut Option<Box<Admission>>>,
) -> Result<(Box<dyn RecordSnapshot>, StorageRevision, bool)> {
    let mut full = Fold::default();
    let mut batches = None;
    let mut revision = StorageRevision::default();
    let mut remaining = SESSION_STORAGE_PAGE_BYTE_BUDGET;
    let (prefix, tail, hash) = capture(owner, id, &|| false, |record, head| {
        // Each record can advance the history at most once. A session with
        // one mutation per record has no turn opens or workflow checkpoints.
        // Still check the actual kinds, envelopes, revisions and identities.
        if head.session_seq == head.history_revision && head.session_seq > 1 {
            let validator = batches
                .get_or_insert_with(|| proteus_session_semantics::HistoryBatchValidator::new(id));
            if remaining > 0
                && let JournalEntry::HistoryMutated(change) = &record.entry
            {
                remaining = crate::fold::remaining_text_bytes(&change.messages, remaining);
            }
            revision = StorageRevision {
                session_seq: record.session_seq,
                history_revision: validator.apply(record)?,
            };
        } else {
            if admission.is_some() && head.session_seq >= 128 {
                full.apply_replayed(id, record.into(), |_| {})?;
            } else {
                full.apply_validated_owned(id, record)?;
            }
            revision = full.revision();
        }
        Ok(revision)
    })?;
    let large = remaining == 0
        || crate::fold::history_text_at_least(
            full.validation.history(),
            SESSION_STORAGE_PAGE_BYTE_BUDGET,
        );
    let source = ConversationSnapshot::new(prefix, tail, id, hash);
    if let Some(slot) = admission
        && batches.is_none()
        && revision.session_seq >= 128
    {
        *slot = source.stage_writer(owner, &full);
    }
    Ok((Box::new(source), revision, large))
}

// Catalog and commit lookup consume the validated fold, not a readable
// snapshot. The stage seal and tail row digests are checked by the stores
// in both paths; only the snapshot needs the aggregate content fingerprint.
pub(super) fn replay_fold(
    owner: &ConversationOwner,
    id: SessionId,
    cancelled: &dyn Fn() -> bool,
    mut apply: impl FnMut(&mut Fold, JournalRecord) -> Result<()>,
) -> Result<Fold> {
    let mut fold = Fold::default();
    replay_rows(
        owner,
        id,
        cancelled,
        |record, _| {
            apply(&mut fold, record)?;
            Ok(fold.revision())
        },
        None,
    )?;
    Ok(fold)
}

pub(super) fn replay(
    owner: &ConversationOwner,
    id: SessionId,
    cancelled: &dyn Fn() -> bool,
    apply: impl FnMut(&mut Fold, JournalRecord, StorageRevision) -> Result<()>,
) -> Result<(ConversationSnapshot, Fold)> {
    let (prefix, tail, hash, fold) = replay_pinned(owner, id, cancelled, apply)?;
    Ok((ConversationSnapshot::new(prefix, tail, id, hash), fold))
}

// Readers finalize the digest; the writer resumes it without opening a read handle.
fn replay_pinned(
    owner: &ConversationOwner,
    id: SessionId,
    cancelled: &dyn Fn() -> bool,
    mut apply: impl FnMut(&mut Fold, JournalRecord, StorageRevision) -> Result<()>,
) -> Result<(Arc<VerifiedPrefix>, CanonicalSnapshot, HashContext, Fold)> {
    let mut fold = Fold::default();
    let (prefix, tail, hash) = capture(owner, id, cancelled, |record, head| {
        apply(&mut fold, record, head)?;
        Ok(fold.revision())
    })?;
    Ok((prefix, tail, hash, fold))
}

fn capture(
    owner: &ConversationOwner,
    id: SessionId,
    cancelled: &dyn Fn() -> bool,
    apply: impl FnMut(JournalRecord, StorageRevision) -> Result<StorageRevision>,
) -> Result<(Arc<VerifiedPrefix>, CanonicalSnapshot, HashContext)> {
    let mut hash = HashContext::new();
    let (stage, tail) = replay_rows(owner, id, cancelled, apply, Some(&mut hash))?;
    let prefix = Arc::new(VerifiedPrefix {
        stage: StageMutex::new(stage),
        root: Box::from(owner.root.as_path()),
        rows: owner.source_revision.session_seq,
    });
    Ok((prefix, tail, hash))
}

fn replay_rows(
    owner: &ConversationOwner,
    id: SessionId,
    cancelled: &dyn Fn() -> bool,
    mut apply: impl FnMut(JournalRecord, StorageRevision) -> Result<StorageRevision>,
    mut fingerprint: Option<&mut HashContext>,
) -> Result<(PinnedStage, CanonicalSnapshot)> {
    ensure!(
        owner.launch.binding.session_id == id,
        "Conversation owner session mismatch"
    );
    let artifact = prepared::load_prepared(&owner.root)?;
    ensure!(
        artifact.prepared.launch == owner.launch
            && artifact.prepared.source_revision == owner.source_revision,
        "Conversation prepared identity differs from the published owner"
    );
    let base = owner.source_revision;
    let tail = open_tail(owner)?;
    let head = revision(tail.head());
    let mut current = StorageRevision::default();
    let stage = artifact.open_stage(|sequence, key, body| {
        ensure!(!cancelled(), "Conversation read canceled");
        current = apply(
            decode(&owner.root, id, sequence, Uuid::parse_str(key)?, body)?,
            head,
        )?;
        if let Some(hash) = &mut fingerprint {
            hash.update(body);
        }
        Ok(())
    })?;
    ensure!(
        stage.rows() == base.session_seq && current == base,
        "Conversation base revision differs from the sealed history"
    );
    let mut consume =
        |receipt: record_store::sqlite_conversation::CanonicalReceipt, record| -> Result<()> {
            ensure!(!cancelled(), "Conversation read canceled");
            ensure!(
                revision(receipt.previous) == current,
                "Conversation row preceding revision differs from the journal"
            );
            current = apply(record, head)?;
            ensure!(
                revision(receipt.current) == current,
                "Conversation row resulting revision differs from the journal"
            );
            Ok(())
        };
    // Keep short scans inline, including empty writer admission.
    let tail = if head.session_seq - base.session_seq < 128 {
        tail.visit_after(base.session_seq, |row| {
            let record = decode(
                &owner.root,
                id,
                row.receipt.current.session_seq,
                row.receipt.record_id,
                row.body,
            )?;
            consume(row.receipt, record)?;
            if let Some(hash) = &mut fingerprint {
                hash.update(row.body);
            }
            Ok(())
        })?;
        tail
    } else {
        // Keep the pinned reader authenticating the next checkpoint while this
        // thread decodes and applies the previous one. Let short lifecycle rows
        // pass through between them, but allow only one large body in flight.
        use std::sync::mpsc::sync_channel;
        const SMALL: usize = 64 * 1024;
        std::thread::scope(|scope| -> Result<_> {
            let (tx, rx) = sync_channel(16);
            let (recycle, pool) = sync_channel(1);
            recycle.send(Vec::new()).expect("local replay buffer");
            let reader =
                std::thread::Builder::new().spawn_scoped(scope, move || -> Result<_> {
                    visit_tail(&tail, base.session_seq, fingerprint, |row| {
                        let body = if row.body.len() <= SMALL {
                            row.body.to_vec()
                        } else {
                            let mut buf = pool.recv().context("Conversation read canceled")?;
                            buf.clear();
                            buf.try_reserve_exact(row.body.len())?;
                            buf.extend_from_slice(row.body);
                            buf
                        };
                        tx.send((row.receipt, body))
                            .map_err(|_| anyhow::anyhow!("Conversation read canceled"))
                    })?;
                    Ok(tail)
                })?;
            for (receipt, body) in rx {
                let record = decode(
                    &owner.root,
                    id,
                    receipt.current.session_seq,
                    receipt.record_id,
                    &body,
                )?;
                if body.len() > SMALL {
                    // The reader may already have finished the pinned suffix.
                    let _ = recycle.send(body);
                }
                consume(receipt, record)?;
            }
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("Conversation reader panicked"))?
        })?
    };
    ensure!(
        head == current && !cancelled(),
        "Conversation head changed or read was canceled"
    );
    Ok((stage, tail))
}

// The digest covers the exact logical byte stream, including repeated data in
// older checkpoints. Hash it in order alongside authenticated reads and JSON
// decoding. A fixed pool bounds the extra payload even for multi-MiB records.
fn visit_tail(
    tail: &CanonicalSnapshot,
    after: u64,
    fingerprint: Option<&mut HashContext>,
    mut visit: impl FnMut(CanonicalRecord<'_>) -> Result<()>,
) -> Result<()> {
    use std::sync::mpsc::sync_channel;
    const BLOCK: usize = 512 * 1024;
    const BLOCKS: usize = 24;
    let Some(hash) = fingerprint else {
        return tail.visit_after(after, visit);
    };

    std::thread::scope(|scope| {
        let (submit, jobs) = sync_channel::<Vec<u8>>(BLOCKS);
        let (recycle, pool) = sync_channel(BLOCKS);
        for _ in 0..BLOCKS {
            recycle.send(Vec::new()).expect("local buffer pool");
        }
        let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
            for mut bytes in jobs {
                hash.update(&bytes);
                bytes.clear();
                if recycle.send(bytes).is_err() {
                    break;
                }
            }
        })?;
        let result = tail.visit_after(after, |row| {
            for part in row.body.chunks(BLOCK) {
                let mut buf = pool.recv().context("Conversation fingerprint stopped")?;
                buf.reserve_exact(part.len());
                buf.extend_from_slice(part);
                submit
                    .send(buf)
                    .map_err(|_| anyhow::anyhow!("Conversation fingerprint stopped"))?;
            }
            visit(row)
        });
        drop(submit);
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("Conversation fingerprint panicked"))?;
        result
    })
}

// The sealed stage, its image root and its row boundary travel together.
struct VerifiedPrefix {
    stage: StageMutex<PinnedStage>,
    root: Box<Path>,
    rows: u64,
}

pub(super) struct ConversationSnapshot {
    prefix: Arc<VerifiedPrefix>,
    tail: CanonicalSnapshot,
    id: SessionId,
    fingerprint: String,
    hash: HashContext,
    cursor: PageCursor,
}

impl ConversationSnapshot {
    fn new(
        prefix: Arc<VerifiedPrefix>,
        tail: CanonicalSnapshot,
        id: SessionId,
        hash: HashContext,
    ) -> Self {
        let fingerprint = lower_hex(&hash.clone().finalize());
        Self {
            prefix,
            tail,
            id,
            fingerprint,
            hash,
            cursor: PageCursor::fresh(0),
        }
    }

    pub(super) fn revision(&self) -> StorageRevision {
        revision(self.tail.head())
    }

    pub(super) fn release_exclusive_stage_cache(&mut self) {
        // A writer can lend its verified prefix to canonical snapshots. Never
        // evict the cache of a shared prefix on behalf of one display handle.
        if let Some(prefix) = Arc::get_mut(&mut self.prefix)
            && let Ok(stage) = prefix.stage.get_mut()
        {
            stage.release_read_cache();
        }
    }

    fn visit_row<T>(
        prefix: &VerifiedPrefix,
        tail: &CanonicalSnapshot,
        sequence: u64,
        read: impl FnOnce(Uuid, &[u8]) -> Result<T>,
    ) -> Result<T> {
        if sequence <= prefix.rows {
            prefix
                .stage
                .lock()
                .map_err(|_| anyhow::anyhow!("Conversation stage lock poisoned"))?
                .read(sequence, |key, body| read(Uuid::parse_str(key)?, body))
        } else {
            tail.read(sequence, |row| read(row.receipt.record_id, row.body))
        }
    }
}

impl RecordSnapshot for ConversationSnapshot {
    fn page_cursor(&self) -> PageCursor {
        self.cursor.clone()
    }

    fn at_pinned_end(&self) -> bool {
        self.cursor.position == self.extent()
    }

    fn restore_page_cursor(&mut self, cursor: PageCursor) -> Result<()> {
        ensure!(
            cursor.position <= self.extent(),
            "invalid Conversation cursor"
        );
        self.cursor = cursor;
        Ok(())
    }

    fn reset_for_page(&mut self, after: u64) -> Result<()> {
        self.restore_page_cursor(PageCursor::fresh(after))
    }

    fn confirm_verified_data(&self) -> Result<bool> {
        Ok(true)
    }

    fn next(&mut self) -> Result<Option<JournalRecord>> {
        if self.at_pinned_end() {
            return Ok(None);
        }
        let sequence = self.cursor.position + 1;
        let record = Self::visit_row(&self.prefix, &self.tail, sequence, |key, body| {
            let record = decode(&self.prefix.root, self.id, sequence, key, body)?;
            // Both pinned readers return the visitor's result without another fallible step.
            self.cursor.hash.update(body);
            Ok(record)
        })?;
        self.cursor.position = sequence;
        Ok(Some(record))
    }

    fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn extent(&self) -> u64 {
        self.tail.head().session_seq
    }

    fn prefix_fingerprint(&mut self, sequence: u64) -> Result<Option<String>> {
        if sequence > self.extent() {
            return Ok(None);
        }
        if sequence == self.extent() {
            return Ok(Some(self.fingerprint.clone()));
        }
        let mut hash = HashContext::new();
        for position in 1..=sequence {
            Self::visit_row(&self.prefix, &self.tail, position, |_, body| {
                hash.update(body);
                Ok(())
            })?;
        }
        Ok(Some(lower_hex(&hash.finalize())))
    }
}

// Checkpointing the last WAL connection can touch the database long after
// its last append. Keep a cheap, advisory timestamp outside SQLite. A
// directory has no mutable contents and cannot be hard-linked to another file.
const ACTIVITY: &str = ".last-append";

pub(super) fn last_append(owner: &ConversationOwner) -> Option<std::time::SystemTime> {
    let meta = std::fs::symlink_metadata(owner.root.join(ACTIVITY)).ok()?;
    if !meta.is_dir() {
        return None;
    }
    meta.modified().ok()
}

fn activity_handle(root: &Path) -> std::io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, open};
    let path = root.join(ACTIVITY);
    match std::fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let fd = open(
        &path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(fd.into())
}

// A display replay can hand off one bounded, anonymous fold. The writer
// rechecks the sealed base and the complete physical tail under its lease.
enum SavedFold {
    Replayed(Box<Fold>),
    Anonymous(suspended::StagedFold),
    // A detached copy has no SQLite boundary until the writer repairs it.
    Working(Box<Fold>, cache::SourceFiles, Option<StorageRevision>),
}

pub(super) struct Admission {
    owner: ConversationOwner,
    fold: SavedFold,
    hash: HashContext,
    proof: record_store::sqlite_conversation::VerifiedTail,
}

impl Admission {
    pub(super) fn matching_fold(&self, snapshot: &StorageSnapshot) -> Option<&Fold> {
        let fold = match &self.fold {
            SavedFold::Replayed(fold) | SavedFold::Working(fold, ..) => fold,
            SavedFold::Anonymous(_) => return None,
        };
        (self.owner.launch.binding.session_id == snapshot.session.session_id
            && fold.revision() == snapshot.revision
            && lower_hex(&self.hash.clone().finalize()) == snapshot.content_sha256
            && owner(&checked_path(&snapshot.session).ok()?).ok()?.as_ref() == Some(&self.owner))
        .then_some(fold)
    }

    pub(super) fn seed_checkpoint(&self) {
        let _ = checkpoint::seed(self);
    }
}

impl ConversationSnapshot {
    pub(super) fn stage_writer(
        &self,
        owner: &ConversationOwner,
        fold: &Fold,
    ) -> Option<Box<Admission>> {
        Some(Box::new(Admission {
            owner: owner.clone(),
            fold: SavedFold::Anonymous(suspended::StagedFold::capture_conversation(
                &owner.root,
                fold,
            )?),
            hash: self.hash.clone(),
            proof: self.tail.verified_tail().ok()?,
        }))
    }
}

pub(super) fn working_catalog(owner: &ConversationOwner) -> Option<catalog::SessionListFacts> {
    let (_, saved) = load_checkpoint(owner)?;
    let fold = match saved.fold {
        SavedFold::Replayed(fold) | SavedFold::Working(fold, ..) => fold,
        SavedFold::Anonymous(_) => return None,
    };
    Some(catalog::SessionListFacts::from_history(
        fold.validation.history(),
    ))
}

pub(super) fn load_checkpoint(
    owner: &ConversationOwner,
) -> Option<(ConversationSnapshot, Box<Admission>)> {
    checkpoint::working(owner)
        .or_else(|_| checkpoint::load(owner))
        .ok()
}

pub(super) struct WriterBackend {
    owner: ConversationOwner,
    writer: CanonicalWriter,
    activity: std::sync::OnceLock<Option<std::fs::File>>,
    verified: Option<(Arc<VerifiedPrefix>, StorageRevision, HashContext)>,
    files: Option<cache::SourceFiles>,
    idle_tip: Option<(StorageRevision, HashContext)>,
    working_at: Option<StorageRevision>,
}

impl WriterBackend {
    // A cold writer used to unpack the entire tail to check its receipts,
    // then unpack it again to rebuild the typed state. Collect both in one
    // pinned visit. The lease still verifies the physical rows and chunks.
    fn cold_admission(owner: &ConversationOwner) -> Result<Option<Box<Admission>>> {
        if open_tail(owner)?.head().session_seq < 128 {
            return Ok(None);
        }
        let id = owner.launch.binding.session_id;
        let (_, tail, hash, fold) = replay_pinned(owner, id, &|| false, |fold, record, _| {
            fold.apply_replayed(id, record.into(), |_| {})
        })?;
        Ok(Some(Box::new(Admission {
            owner: owner.clone(),
            fold: SavedFold::Replayed(Box::new(fold)),
            proof: tail.verified_tail()?,
            hash,
        })))
    }

    // Migrate only an authenticated, rechecked boundary. Old sessions can
    // have a signed sidecar but no SQLite working state until their next turn.
    fn materialize(&mut self, fold: &Fold) -> Result<()> {
        let (_, revision, hash) = self.verified.as_ref().context("unverified Conversation")?;
        ensure!(
            *revision == fold.revision() && self.verified_conversation_files(),
            "stale working projection"
        );
        let (key, body) = checkpoint::working_bytes(&self.owner, hash, fold)?;
        self.writer
            .materialize_working_state(position(*revision), &key, &body)?;
        self.working_at = Some(*revision);
        self.files = cache::SourceFiles::observe(&self.owner);
        Ok(())
    }

    pub(super) fn open(
        owner: ConversationOwner,
        slot: &mut Option<Box<Admission>>,
    ) -> Result<(Box<dyn JournalBackend>, Option<Fold>)> {
        let binding = prepared::carrier(&owner.launch);
        let candidate = slot
            .take_if(|saved| saved.owner == owner)
            .filter(|saved| match &saved.fold {
                SavedFold::Working(_, files, _) => {
                    cache::SourceFiles::observe(&owner).as_ref() == Some(files)
                }
                _ => true,
            })
            .or_else(|| load_checkpoint(&owner).map(|(_, saved)| saved));
        let candidate = match candidate {
            Some(saved) => Some(saved),
            None => Self::cold_admission(&owner)?,
        };
        let (writer, reused) = CanonicalWriter::open_reusing(
            &owner.root,
            &binding,
            owner.source_revision.session_seq,
            candidate.as_ref().map(|saved| &saved.proof),
        )?;
        let mut backend = Self {
            owner,
            writer,
            activity: Default::default(),
            verified: None,
            files: None,
            idle_tip: None,
            working_at: None,
        };
        let fold = candidate.filter(|_| reused).and_then(|saved| {
            // A detached recovery already authenticated this copy. Replace
            // only after a miss (legacy/full replay) or the normal interval.
            let replace_backup = !matches!(saved.fold, SavedFold::Working(..));
            let fold = match saved.fold {
                SavedFold::Replayed(fold) => *fold,
                SavedFold::Working(fold, files, at) => {
                    if cache::SourceFiles::observe(&backend.owner).as_ref() != Some(&files) {
                        return None;
                    }
                    // Move an existing cache-only signing key into durable state
                    // even if the resumed turn is immediately cancelled.
                    let _ = checkpoint::key(true);
                    backend.working_at = at;
                    *fold
                }
                SavedFold::Anonymous(file) => file.decode()?,
            };
            backend.files = cache::SourceFiles::observe(&backend.owner);
            backend.idle_tip = Some((fold.revision(), saved.hash));
            if !backend.restore_suspended_fold(&fold) {
                return None;
            }
            // A cancelled first turn may never append. Keep the recovered
            // boundary without writing a turn or modifying the journal.
            let repair = backend.working_at.is_none();
            if repair && fold.revision().session_seq >= 128 && backend.materialize(&fold).is_err() {
                // A sealed base without a receiver row has no SQLite anchor yet.
                let _ = checkpoint::save_recovered(&backend, &fold);
            }
            let _ = checkpoint::backup(&backend, replace_backup);
            Some(fold)
        });
        Ok((Box::new(backend), fold))
    }
}

impl JournalBackend for WriterBackend {
    fn conversation_root(&self) -> Option<&Path> {
        Some(&self.owner.root)
    }

    fn has_working_state(&self) -> bool {
        self.working_at.is_some()
            && self.working_at == self.verified.as_ref().map(|(_, head, _)| *head)
    }

    fn checkpoint_conversation(&self, file: &std::fs::File) {
        let _ = checkpoint::save(self, file);
    }

    fn verified_conversation_files(&self) -> bool {
        self.files.is_some() && self.files == cache::SourceFiles::observe(&self.owner)
    }

    fn matches_conversation_tip(&self, source: &StorageSnapshot) -> bool {
        self.verified.as_ref().is_some_and(|(_, revision, hash)| {
            source.session.session_id == self.owner.launch.binding.session_id
                && source.revision == *revision
                && source.content_sha256 == lower_hex(&hash.clone().finalize())
        })
    }

    fn snapshot(&mut self, _: &Path, id: SessionId) -> Result<Box<dyn RecordSnapshot>> {
        if let Some((prefix, previous, hash)) = &self.verified {
            let tail = open_tail(&self.owner)?;
            ensure!(
                revision(tail.head()) == *previous,
                "Conversation head differs from the current writer"
            );
            return Ok(Box::new(ConversationSnapshot::new(
                prefix.clone(),
                tail,
                id,
                hash.clone(),
            )));
        }
        Ok(validated_snapshot(&self.owner, id, None)?.0)
    }

    fn recover(&mut self, _: &Path, _: SessionId) -> Result<()> {
        // SQLite reopens the atomic head and rows. Fold recovery runs below.
        Ok(())
    }

    fn discard_fold_projection(&mut self) {
        // Keep the digest, never the pinned stage or decoded messages.
        if let Some((_, revision, hash)) = self.verified.take() {
            self.idle_tip = Some((revision, hash));
        }
        self.writer.release_idle_memory();
    }

    fn restore_suspended_fold(&mut self, fold: &Fold) -> bool {
        let Some((saved, hash)) = self.idle_tip.take() else {
            return false;
        };
        if saved != fold.revision()
            || !self.verified_conversation_files()
            || self.writer.head().map(revision).ok() != Some(saved)
        {
            return false;
        }
        let Ok(artifact) = prepared::load_prepared(&self.owner.root) else {
            return false;
        };
        if artifact.prepared.launch != self.owner.launch
            || artifact.prepared.source_revision != self.owner.source_revision
        {
            return false;
        }
        let Ok(stage) = artifact.open_stage(|_, _, _| Ok(())) else {
            return false;
        };
        if !self.verified_conversation_files() {
            return false;
        }
        let prefix = Arc::new(VerifiedPrefix {
            stage: StageMutex::new(stage),
            root: Box::from(self.owner.root.as_path()),
            rows: self.owner.source_revision.session_seq,
        });
        self.verified = Some((prefix, saved, hash));
        true
    }

    fn restore_fold(&mut self, id: SessionId) -> Result<Option<Fold>> {
        self.idle_tip = None;
        if let Ok((snapshot, saved)) = checkpoint::working(&self.owner)
            && let SavedFold::Working(fold, files, at) = saved.fold
            && position(fold.revision()) == self.writer.head()?
        {
            self.files = Some(files);
            self.working_at = at;
            self.verified = Some((snapshot.prefix, fold.revision(), saved.hash));
            return Ok(Some(*fold));
        }
        let observed = cache::SourceFiles::observe(&self.owner);
        let (prefix, _tail, hash, fold) =
            replay_pinned(&self.owner, id, &|| false, |fold, record, _| {
                fold.apply_replayed(id, record.into(), |_| {})
            })?;
        self.files = observed
            .filter(|files| Some(files) == cache::SourceFiles::observe(&self.owner).as_ref());
        self.verified = Some((prefix, fold.revision(), hash));
        Ok(Some(fold))
    }

    fn append(&mut self, _: &Path, record: &JournalRecord, fold: Option<&Fold>) -> Result<Append> {
        let Some(fold) = fold else {
            bail!("Conversation append requires canonical validation")
        };
        let bytes = serde_json::to_vec(record)?;
        let current = position(fold.revision());
        ensure!(
            current.session_seq == record.session_seq,
            "Conversation append revision mismatch"
        );
        let (prefix, checked, mut hash) = self
            .verified
            .take()
            .context("Conversation writer was not validated")?;
        // Only carry a verified display witness over this writer's own commits.
        let unchanged = self.verified_conversation_files();
        hash.update(&bytes);
        // A settled turn is the normal restart boundary. Also bound recovery
        // for long tool loops which do not settle for hours.
        let state = if unchanged
            && (matches!(record.entry, JournalEntry::TurnSettled(_))
                || (record.session_seq.is_multiple_of(128) && record.turn_id.is_some()))
        {
            checkpoint::working_bytes(&self.owner, &hash, fold).ok()
        } else {
            None
        };
        self.writer.append_with_state(
            CanonicalAppend {
                record_id: record.record_id,
                previous: position(checked),
                current,
                body: &bytes,
            },
            state.as_ref().map(|(key, body)| (key, body.as_slice())),
        )?;
        self.working_at = state.map(|_| fold.revision());
        // Never change the outcome of an already durable commit on a failed
        // hint. Older sessions with no hint retain the DB/WAL fallback.
        if let Some(handle) = self
            .activity
            .get_or_init(|| activity_handle(&self.owner.root).ok())
        {
            let _ = handle.set_modified(std::time::SystemTime::now());
        }
        self.files = if unchanged {
            cache::SourceFiles::observe(&self.owner)
        } else {
            None
        };
        self.verified = Some((prefix, fold.revision(), hash));
        let _ = checkpoint::backup(self, false);
        Ok(Append {
            extent: current.session_seq,
            bytes,
            blobs: Vec::new(),
        })
    }
}

#[cfg(test)]
#[test]
fn invalid_large_record_stops_the_pinned_reader_even_with_another_waiting() {
    use crate::tests::Fixture;

    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![crate::tests::text("base")]);
    let path = f.descriptor.local_path.as_ref().unwrap();
    let id = f.descriptor.session.session_id;
    f.service
        .execute(SessionStorageRequest::ReleaseWriter { lease: f.lease })
        .unwrap();
    activate_conversation(path, id).unwrap();
    let owner = owner(path).unwrap().unwrap();
    let binding = prepared::carrier(&owner.launch);
    let mut previous = position(owner.source_revision);
    let mut writer = CanonicalWriter::open(&owner.root, &binding, previous.session_seq).unwrap();
    // Valid physical receipts, invalid journal JSON. The consumer exits
    // without returning the first large buffer to the reader.
    let invalid = vec![b' '; 128 * 1024];
    for i in 0..128 {
        let current = CanonicalRevision {
            session_seq: previous.session_seq + 1,
            ..previous
        };
        writer
            .append(CanonicalAppend {
                previous,
                current,
                record_id: Uuid::new_v4(),
                body: if i < 2 { &invalid } else { b"{}" },
            })
            .unwrap();
        previous = current;
    }
    drop(writer);
    let Err(error) = WriterBackend::cold_admission(&owner) else {
        panic!("malformed Conversation must not produce admission");
    };
    assert!(error.downcast_ref::<serde_json::Error>().unwrap().is_eof());
}

#[cfg(test)]
#[test]
fn live_writer_pins_each_revision_without_decoding_the_base_again() {
    use crate::{diagnostics, tests::Fixture};
    use SessionStorageRequest::*;

    let mut fixture = Fixture::new(BackendKind::Jsonl);
    for index in 0..64 {
        fixture.append(vec![crate::tests::text(&format!("Donor message {index}"))]);
    }
    let path = fixture.descriptor.local_path.clone().unwrap();
    fixture
        .service
        .execute(ReleaseWriter {
            lease: fixture.lease.clone(),
        })
        .unwrap();
    activate_conversation(&path, fixture.descriptor.session.session_id).unwrap();
    let SessionStorageResponse::Session { descriptor } =
        fixture.service.execute(Open { path }).unwrap()
    else {
        panic!("missing migrated locator");
    };
    let session = descriptor.session;
    let SessionStorageResponse::Writer { lease, .. } = fixture
        .service
        .execute(AcquireWriter {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("missing migrated writer");
    };
    fixture.lease = lease;
    let read_snapshot = |service: &StorageService| {
        let SessionStorageResponse::Snapshot { snapshot } = service
            .execute(OpenSnapshot {
                session: session.clone(),
            })
            .unwrap()
        else {
            panic!("missing pinned snapshot");
        };
        snapshot
    };
    diagnostics::reset();
    let base = read_snapshot(&fixture.service);
    for index in 0..8 {
        fixture.append(vec![crate::tests::text(&format!(
            "Receiver message {index}"
        ))]);
        let new = read_snapshot(&fixture.service);
        assert_eq!(
            new.revision.session_seq,
            base.revision.session_seq + index + 1
        );
        assert_ne!(new.content_sha256, base.content_sha256);
        fixture
            .service
            .execute(ReleaseSnapshot { snapshot: new })
            .unwrap();
    }
    let warm = read_snapshot(&fixture.service);
    assert_eq!(diagnostics::get().decoded, 0);
    let independent = read_snapshot(&StorageService::new(BackendKind::Jsonl));
    assert_eq!(warm.revision, independent.revision);
    assert_eq!(warm.content_sha256, independent.content_sha256);
    assert_eq!(diagnostics::get().decoded, independent.revision.session_seq);
    let after_seq = base.revision.session_seq - 1;
    let SessionStorageResponse::Records { page } = fixture
        .service
        .execute(ReadRecords {
            snapshot: base,
            after_seq,
            limit: 2,
        })
        .unwrap()
    else {
        panic!("missing pinned donor page");
    };
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].session_seq, after_seq + 1);
    assert_eq!(page.next_after_seq, None);
}

#[cfg(test)]
#[test]
fn suspending_a_writer_releases_only_its_own_verified_stage() {
    use crate::tests::Fixture;
    use SessionStorageRequest::*;

    let mut f = Fixture::new(BackendKind::Jsonl);
    f.append(vec![crate::tests::text("pinned row")]);
    let path = f.descriptor.local_path.as_ref().unwrap();
    let id = f.descriptor.session.session_id;
    f.service
        .execute(ReleaseWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    activate_conversation(path, id).unwrap();
    let owner = owner(path).unwrap().unwrap();
    let binding = prepared::carrier(&owner.launch);
    let writer =
        CanonicalWriter::open(&owner.root, &binding, owner.source_revision.session_seq).unwrap();
    let mut backend = WriterBackend {
        files: None,
        idle_tip: None,
        working_at: None,
        activity: Default::default(),
        owner,
        writer,
        verified: None,
    };
    let revision = backend.restore_fold(id).unwrap().unwrap().revision();
    let old_stage = Arc::downgrade(&backend.verified.as_ref().unwrap().0);
    let pinned = backend.snapshot(path, id).unwrap();

    backend.discard_fold_projection();
    assert!(
        old_stage.upgrade().is_some(),
        "the pinned snapshot still owns its original stage"
    );
    let digest = pinned.fingerprint().to_owned();
    drop(pinned);
    assert!(
        old_stage.upgrade().is_none(),
        "an idle writer must not keep that stage alive"
    );
    assert_eq!(
        backend.restore_fold(id).unwrap().unwrap().revision(),
        revision
    );
    assert_eq!(backend.snapshot(path, id).unwrap().fingerprint(), digest);
}
