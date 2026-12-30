//! The stock session service owns canonical facts after a prepared cutover.
//! A single projection consumes the sealed base followed by the pinned tail.

use super::{control::ConversationOwner, prepared, *};
use crate::backend::{PageCursor, RecordSnapshot};
use proteus_contracts::domain::{ModelRequestUsage, SessionUsageSnapshot};
use proteus_session_semantics::UsageProjection;
use record_store::object_io::lower_hex;
use record_store::{
    sqlite_conversation::{
        CanonicalAppend, CanonicalReceipt, CanonicalRecord, CanonicalRevision, CanonicalSnapshot,
        CanonicalWriter,
    },
    sqlite_stage::PinnedStage,
};
use sha2::{Digest, Sha256 as HashContext};
mod checkpoint;
pub(crate) mod repack;
#[cfg(test)]
mod tests;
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

// Source pinning also validates the journal. Keep only a small detached usage
// view when it fits; very large usage ledgers keep the original read path.
const SNAPSHOT_USAGE_BYTES: usize = 16 * 1024;

fn usage_cost(entry: &JournalEntry) -> usize {
    // Both request forms contribute the same metadata to UsageProjection.
    // Prompt bodies are not part of the detached view.
    let (model, effort) = match entry {
        JournalEntry::ModelRequestRecorded(full) => (
            &full.request.model,
            full.request.reasoning.effort.as_deref(),
        ),
        JournalEntry::ModelRequestSummaryRecorded(summary) => {
            (&summary.model, summary.reasoning.effort.as_deref())
        }
        _ => return 0,
    };
    std::mem::size_of::<ModelRequestUsage>()
        + model.provider.len()
        + model.model.len()
        + effort.map_or(0, str::len)
}

// Imports and long tool results can fill many MiB in only a few records.
// A routing miss must not change validation or prevent the normal replay.
pub(super) fn heavyweight_tail(tail: &CanonicalSnapshot) -> bool {
    tail.tail_bytes_at_least(suspended::CONVERSATION_BYTES, 128)
        .unwrap_or(false)
}

// A stale display cache may ask for a plain snapshot immediately before
// acquiring the writer. Preserve that full replay for large conversations.
pub(super) fn validated_snapshot(
    owner: &ConversationOwner,
    id: SessionId,
    admission: Option<&mut Option<Box<Admission>>>,
    observed: Option<&cache::SourceFiles>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Box<dyn RecordSnapshot>, StorageRevision, bool)> {
    validated_snapshot_with_usage_budget(
        owner,
        id,
        admission,
        observed,
        SNAPSHOT_USAGE_BYTES,
        cancelled,
    )
}

fn validated_snapshot_with_usage_budget(
    owner: &ConversationOwner,
    id: SessionId,
    admission: Option<&mut Option<Box<Admission>>>,
    observed: Option<&cache::SourceFiles>,
    mut usage_budget: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Box<dyn RecordSnapshot>, StorageRevision, bool)> {
    let mut full = Fold::default();
    let mut batches = None;
    let mut revision = StorageRevision::default();
    let mut remaining = SESSION_STORAGE_PAGE_BYTE_BUDGET;
    let mut usage = Some(UsageProjection::default());
    let pinned = open_tail(owner)?;
    // The batch validator discards messages. For a heavy import with a free
    // admission slot, keep one paged fold instead of rereading it on send.
    let handoff = admission.is_some() && heavyweight_tail(&pinned);
    let (prefix, tail, hash) = capture(owner, id, Some(pinned), cancelled, |record, head| {
        // Each record can advance the history at most once. A session with
        // one mutation per record has no turn opens or workflow checkpoints.
        // Still check the actual kinds, envelopes, revisions and identities.
        if !handoff && head.session_seq == head.history_revision && head.session_seq > 1 {
            let validator = batches
                .get_or_insert_with(|| proteus_session_semantics::HistoryBatchValidator::new(id));
            if remaining > 0
                && let JournalEntry::HistoryMutated(change) = &record.entry
            {
                remaining = crate::fold::remaining_payload_bytes(&change.messages, remaining);
            }
            revision = StorageRevision {
                session_seq: record.session_seq,
                history_revision: validator.apply(record)?,
            };
        } else {
            let observe = |record: &JournalRecord| {
                if let Some(projection) = &mut usage {
                    if let Some(remaining) = usage_budget.checked_sub(usage_cost(&record.entry)) {
                        usage_budget = remaining;
                        projection.apply(record);
                    } else {
                        usage = None;
                    }
                }
            };
            if handoff || (admission.is_some() && head.session_seq >= 128) {
                full.apply_replayed(id, record.into(), observe)?;
            } else {
                full.apply_owned_projected::<false, false>(id, record.into(), observe)?;
            }
            revision = full.revision();
        }
        Ok(revision)
    })?;
    let large = remaining == 0 || full.payload_at_least(SESSION_STORAGE_PAGE_BYTE_BUDGET);
    let mut snapshot = ConversationSnapshot::new(prefix, tail, id, hash);
    // The pure history-batch path admits only history mutations, so its
    // untouched UsageProjection is also the exact answer.
    snapshot.usage = usage.map(|projection| Box::new(projection.into_snapshot(id)));
    if let Some(slot) = admission
        && batches.is_none()
        && (revision.session_seq >= 128
            || (handoff && full.payload_at_least(suspended::CONVERSATION_BYTES)))
    {
        *slot = snapshot.stage_writer(owner, &mut full, observed);
    }
    if large {
        snapshot.release_scan_caches();
    }
    Ok((Box::new(snapshot), revision, large))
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
        None,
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
    let (prefix, tail, hash, fold) = replay_pinned(owner, id, None, cancelled, apply)?;
    Ok((ConversationSnapshot::new(prefix, tail, id, hash), fold))
}

// Readers finalize the digest; the writer resumes it without opening a read handle.
fn replay_pinned(
    owner: &ConversationOwner,
    id: SessionId,
    tail: Option<CanonicalSnapshot>,
    cancelled: &dyn Fn() -> bool,
    mut apply: impl FnMut(&mut Fold, JournalRecord, StorageRevision) -> Result<()>,
) -> Result<(Arc<VerifiedPrefix>, CanonicalSnapshot, HashContext, Fold)> {
    let mut fold = Fold::default();
    use proteus_contracts::contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES;
    use proteus_contracts::storage::journal::HistoryMutationKind;

    // The size hint only schedules paging. A long tail can contain replacements,
    // so even a hit must never reject a display or bypass verification. Leave
    // short imports on the deferred-display path (up to 16 records).
    let tail = match tail {
        Some(tail) => tail,
        None => open_tail(owner)?,
    };
    let wide = tail.head().session_seq > 16
        && tail
            .tail_bytes_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES, 128)
            .unwrap_or(false);
    let (prefix, tail, hash) = capture(owner, id, Some(tail), cancelled, |record, head| {
        // Keep the normal replay budget for sealed donors and full checkpoints.
        // Batch new bodies at the writer threshold instead of another 32 MiB.
        let append = wide
            && record.session_seq > owner.source_revision.session_seq
            && matches!(&record.entry, JournalEntry::HistoryMutated(m) if m.mutation == HistoryMutationKind::Append);
        apply(&mut fold, record, head)?;
        if append {
            fold.evict_history();
        }
        Ok(fold.revision())
    })?;
    Ok((prefix, tail, hash, fold))
}

fn capture(
    owner: &ConversationOwner,
    id: SessionId,
    tail: Option<CanonicalSnapshot>,
    cancelled: &dyn Fn() -> bool,
    apply: impl FnMut(JournalRecord, StorageRevision) -> Result<StorageRevision>,
) -> Result<(Arc<VerifiedPrefix>, CanonicalSnapshot, HashContext)> {
    let mut hash = HashContext::new();
    let (stage, tail) = replay_rows(owner, id, tail, cancelled, apply, Some(&mut hash))?;
    Ok((VerifiedPrefix::pin(owner, stage), tail, hash))
}

fn replay_rows(
    owner: &ConversationOwner,
    id: SessionId,
    tail: Option<CanonicalSnapshot>,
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
    let tail = match tail {
        Some(tail) => tail,
        None => open_tail(owner)?,
    };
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
    let mut consume = |receipt: CanonicalReceipt, record| -> Result<()> {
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
    let decode_row = |receipt: &CanonicalReceipt, body: &[u8]| {
        decode(
            &owner.root,
            id,
            receipt.current.session_seq,
            receipt.record_id,
            body,
        )
    };
    let tail = if head.session_seq - base.session_seq >= 128 {
        replay_parallel(tail, base.session_seq, fingerprint, decode_row, consume)?
    } else if let Some(hash) = &mut fingerprint
        && base.session_seq == 0
        && head.session_seq > 1
        && head.session_seq == head.history_revision
    {
        // A bulk history import builds a typed fold while reading. Drop the
        // raw row before applying it and avoid caching a second copy of the
        // import's chunks. This is only a scheduling hint: every record still
        // goes through decode and consume before the digest can be used.
        tail.visit_owned_rows(
            |row| {
                let record = decode_row(&row.receipt, row.body)?;
                hash.update(row.body);
                Ok((row.receipt, record))
            },
            |(receipt, record)| consume(receipt, record),
        )?;
        tail
    } else {
        // Keep the shared block cache for repeated checkpoints in mixed tails.
        tail.visit_after(base.session_seq, |row| {
            let record = decode_row(&row.receipt, row.body)?;
            consume(row.receipt, record)?;
            if let Some(hash) = &mut fingerprint {
                hash.update(row.body);
            }
            Ok(())
        })?;
        tail
    };
    ensure!(
        head == current && !cancelled(),
        "Conversation head changed or read was canceled"
    );
    Ok((stage, tail))
}

#[derive(Default)]
struct ReplayBatch {
    // One buffer per group of tiny rows, with the authenticated receipts in
    // the same order and the end offset of each record.
    bytes: Vec<u8>,
    rows: Vec<(CanonicalReceipt, usize)>,
}

enum ReplayBlock {
    Batch(ReplayBatch),
    Single(CanonicalReceipt, Vec<u8>),
}

fn replay_parallel(
    tail: CanonicalSnapshot,
    after: u64,
    fingerprint: Option<&mut HashContext>,
    mut decode: impl FnMut(&CanonicalReceipt, &[u8]) -> Result<JournalRecord>,
    mut consume: impl FnMut(CanonicalReceipt, JournalRecord) -> Result<()>,
) -> Result<CanonicalSnapshot> {
    use std::sync::mpsc::sync_channel;
    const BATCH_BYTES: usize = 16 * 1024;
    const BATCH_ROWS: usize = 32;
    const SMALL: usize = 64 * 1024;
    std::thread::scope(|scope| {
        let (tx, rx) = sync_channel(8);
        let (recycle_batch, spare_batch) = sync_channel(2);
        let (recycle_large, spare_large) = sync_channel(1);
        recycle_large.send(Vec::new()).expect("local replay buffer");
        let reader = std::thread::Builder::new().spawn_scoped(scope, move || -> Result<_> {
            let mut batch = ReplayBatch::default();
            let send = |block| {
                tx.send(block)
                    .map_err(|_| anyhow::anyhow!("Conversation read canceled"))
            };
            let flush = |batch: &mut ReplayBatch| {
                if !batch.rows.is_empty() {
                    let block =
                        std::mem::replace(batch, spare_batch.try_recv().unwrap_or_default());
                    send(ReplayBlock::Batch(block))?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let result = visit_tail(&tail, after, fingerprint, |row| {
                let len = row.body.len();
                if batch.rows.len() == BATCH_ROWS || batch.bytes.len() + len > BATCH_BYTES {
                    flush(&mut batch)?;
                }
                if len <= BATCH_BYTES {
                    // Bound queue bytes and metadata independently of row sizes.
                    if batch.rows.is_empty() {
                        batch.bytes.reserve_exact(BATCH_BYTES);
                        batch.rows.reserve_exact(BATCH_ROWS);
                    }
                    batch.bytes.extend_from_slice(row.body);
                    batch.rows.push((row.receipt, batch.bytes.len()));
                    return Ok(());
                }
                let body = if len > SMALL {
                    // A large body still travels alone, with only one in flight.
                    let mut bytes = spare_large.recv().context("Conversation read canceled")?;
                    bytes.clear();
                    bytes.try_reserve_exact(len)?;
                    bytes.extend_from_slice(row.body);
                    bytes
                } else {
                    row.body.to_vec()
                };
                send(ReplayBlock::Single(row.receipt, body))
            });
            // Forward already authenticated rows before reporting a later
            // reader error, as with one send per row. No unverified row is sent.
            let pending = flush(&mut batch);
            result.and(pending)?;
            Ok(tail)
        })?;
        for block in rx {
            match block {
                ReplayBlock::Batch(mut batch) => {
                    let mut start = 0;
                    for (receipt, end) in batch.rows.drain(..) {
                        let record = decode(&receipt, &batch.bytes[start..end])?;
                        consume(receipt, record)?;
                        start = end;
                    }
                    batch.bytes.clear();
                    let _ = recycle_batch.try_send(batch);
                }
                ReplayBlock::Single(receipt, body) => {
                    let record = decode(&receipt, &body)?;
                    if body.len() > SMALL {
                        // The pinned reader may already have reached the end.
                        let _ = recycle_large.send(body);
                    }
                    consume(receipt, record)?;
                }
            }
        }
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("Conversation reader panicked"))?
    })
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
    const BLOCKS: usize = 8;
    const BATCH: usize = 64 * 1024;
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
        // Digest boundaries are independent of journal rows. Batch short
        // records in order instead of waking the worker for each one.
        let acquire = || pool.recv().context("Conversation fingerprint stopped");
        let send = |buf| {
            submit
                .send(buf)
                .map_err(|_| anyhow::anyhow!("Conversation fingerprint stopped"))
        };
        let mut buf = acquire()?;
        let result = tail.visit_after(after, |row| {
            for part in row.body.chunks(BLOCK) {
                if buf.len() + part.len() > BLOCK {
                    send(std::mem::take(&mut buf))?;
                    buf = acquire()?;
                }
                let capacity = (buf.len() + part.len()).max(BATCH);
                buf.reserve_exact(capacity - buf.len());
                buf.extend_from_slice(part);
                if buf.len() >= BATCH {
                    send(std::mem::take(&mut buf))?;
                    buf = acquire()?;
                }
            }
            visit(row)
        });
        let result = result.and_then(|()| if buf.is_empty() { Ok(()) } else { send(buf) });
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

impl VerifiedPrefix {
    fn pin(owner: &ConversationOwner, stage: PinnedStage) -> Arc<Self> {
        Arc::new(Self {
            stage: StageMutex::new(stage),
            root: Box::from(owner.root.as_path()),
            rows: owner.source_revision.session_seq,
        })
    }
}

pub(super) struct ConversationSnapshot {
    prefix: Arc<VerifiedPrefix>,
    tail: CanonicalSnapshot,
    id: SessionId,
    fingerprint: String,
    hash: HashContext,
    cursor: PageCursor,
    usage: Option<Box<SessionUsageSnapshot>>,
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
            usage: None,
        }
    }

    pub(super) fn revision(&self) -> StorageRevision {
        revision(self.tail.head())
    }

    pub(super) fn release_scan_caches(&mut self) {
        // Each snapshot owns its tail transaction independently of the base.
        self.tail.release_read_cache();
        // A writer can lend its verified prefix to canonical snapshots. Never
        // evict the cache of a shared prefix on behalf of one handle.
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

    fn verified_prefix_matches(&self, prefix: &StorageSnapshot) -> Result<Option<bool>> {
        let cut = prefix.revision.session_seq;
        if cut <= self.prefix.rows || cut >= self.extent() {
            return Ok(None);
        }
        // The signed working state authenticates the full digest, not a byte
        // offset supplied by the caller. Check that digest on the same pinned
        // transaction as the cut. No JSON decode or second semantic fold.
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        for seq in 1..=self.prefix.rows {
            Self::visit_row(&self.prefix, &self.tail, seq, |_, body| {
                crate::diagnostics::fingerprint(body.len());
                hash.update(body);
                Ok(())
            })?;
        }
        let mut matches = false;
        self.tail.visit_after(self.prefix.rows, |row| {
            crate::diagnostics::fingerprint(row.body.len());
            hash.update(row.body);
            if row.receipt.current.session_seq == cut {
                matches = revision(row.receipt.current) == prefix.revision
                    && crate::io::digest_hex(hash.clone().finish()) == prefix.content_sha256;
            }
            Ok(())
        })?;
        ensure!(
            crate::io::digest_hex(hash.finish()) == self.fingerprint,
            "Conversation snapshot fingerprint mismatch"
        );
        Ok(Some(matches))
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

    fn try_visit_rows(
        &mut self,
        cut: Option<u64>,
        visit: &mut crate::backend::SequentialRowVisitor<'_>,
    ) -> Result<bool> {
        let base = self.prefix.rows;
        if cut.is_some() || self.cursor.position != 0 || base == self.extent() {
            return Ok(false);
        }
        // The sealed donor and the live tail remain independent sources.
        // Read the donor exactly as for a point read, then give the whole
        // pinned tail to the contiguous reader. It checks every receipt and
        // shares verified chunks only within this one scan.
        while self.cursor.position < base {
            let record = self
                .next()?
                .context("incomplete sealed Conversation base")?;
            visit(record, None)?;
        }
        let root = self.prefix.root.as_ref();
        let id = self.id;
        let cursor = &mut self.cursor;
        self.tail.visit_owned_rows(
            |row| {
                let seq = row.receipt.current.session_seq;
                let record = decode(root, id, seq, row.receipt.record_id, row.body)?;
                cursor.hash.update(row.body);
                cursor.position = seq;
                Ok(record)
            },
            |record| visit(record, None),
        )?;
        Ok(true)
    }

    fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn projected_usage(&self) -> Result<Option<std::borrow::Cow<'_, SessionUsageSnapshot>>> {
        // Populated only by exhaustive validation of this immutable read
        // transaction and sealed prefix, never by writer metadata alone.
        Ok(self.usage.as_deref().map(std::borrow::Cow::Borrowed))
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

// A display replay can hand off one checkpoint or a paged fold. The writer
// rechecks the sealed base and the complete physical tail under its lease.
enum SavedFold {
    Replayed(Box<Fold>),
    Anonymous(suspended::StagedFold),
    // A verified, oversized replay cannot be staged as checkpoint JSON. Keep
    // the same single admission slot and recheck the source before reuse.
    Paged(Box<Fold>, cache::SourceFiles, Arc<VerifiedPrefix>),
    // A detached copy has no SQLite boundary until the writer repairs it.
    Working(
        Box<Fold>,
        cache::SourceFiles,
        Option<StorageRevision>,
        Option<Arc<VerifiedPrefix>>,
    ),
}

pub(super) struct Admission {
    owner: ConversationOwner,
    fold: SavedFold,
    hash: HashContext,
    proof: record_store::sqlite_conversation::VerifiedTail,
}

impl Admission {
    pub(super) fn oversized_display(&self, owner: &ConversationOwner) -> bool {
        use proteus_contracts::contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES;
        matches!(&self.fold, SavedFold::Paged(fold, ..) | SavedFold::Working(fold, ..)
            if fold.payload_at_least(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES))
            && self.snapshot(owner).is_some()
    }

    pub(super) fn snapshot(&self, owner: &ConversationOwner) -> Option<ConversationSnapshot> {
        let (fold, files, prefix) = match &self.fold {
            SavedFold::Paged(fold, files, prefix)
            | SavedFold::Working(fold, files, _, Some(prefix)) => (fold, files, prefix),
            _ => return None,
        };
        if self.owner != *owner || cache::SourceFiles::observe(owner).as_ref() != Some(files) {
            return None;
        }
        let tail = open_tail(owner).ok()?;
        if revision(tail.head()) != fold.revision()
            || cache::SourceFiles::observe(owner).as_ref() != Some(files)
        {
            return None;
        }
        Some(ConversationSnapshot::new(
            prefix.clone(),
            tail,
            owner.launch.binding.session_id,
            self.hash.clone(),
        ))
    }

    pub(super) fn page_history(&mut self, snapshot: &mut ConversationSnapshot) {
        if let SavedFold::Replayed(fold) | SavedFold::Working(fold, ..) = &mut self.fold {
            fold.evict_history();
        }
        if let SavedFold::Working(fold, _, _, pin) = &mut self.fold
            && fold.can_keep_paged()
        {
            snapshot.release_scan_caches();
            *pin = Some(snapshot.prefix.clone());
        }
    }

    pub(super) fn matching_fold(&self, snapshot: &StorageSnapshot) -> Option<&Fold> {
        let fold = match &self.fold {
            SavedFold::Replayed(fold)
            | SavedFold::Working(fold, ..)
            | SavedFold::Paged(fold, ..) => fold,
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
        &mut self,
        owner: &ConversationOwner,
        fold: &mut Fold,
        observed: Option<&cache::SourceFiles>,
    ) -> Option<Box<Admission>> {
        use proteus_contracts::contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES;
        // Only consume the fold when the display path also refused its state.
        let oversized = suspended::CONVERSATION_BYTES.max(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES);
        let (fold, proof) = if fold.payload_at_least(oversized) {
            fold.evict_history();
            if !fold.can_keep_paged() {
                return None;
            }
            let files = cache::SourceFiles::observe(owner)?;
            if Some(&files) != observed {
                return None;
            }
            let proof = self.tail.verified_tail().ok()?;
            self.release_scan_caches();
            (
                SavedFold::Paged(Box::new(std::mem::take(fold)), files, self.prefix.clone()),
                proof,
            )
        } else {
            let staged = suspended::StagedFold::capture_conversation(&owner.root, fold)?;
            (
                SavedFold::Anonymous(staged),
                self.tail.verified_tail().ok()?,
            )
        };
        Some(Box::new(Admission {
            owner: owner.clone(),
            fold,
            hash: self.hash.clone(),
            proof,
        }))
    }
}

pub(super) fn working_catalog(owner: &ConversationOwner) -> Option<catalog::SessionListFacts> {
    let (_, saved) = load_checkpoint(owner)?;
    let fold = match saved.fold {
        SavedFold::Replayed(fold) | SavedFold::Working(fold, ..) | SavedFold::Paged(fold, ..) => {
            fold
        }
        SavedFold::Anonymous(_) => return None,
    };
    Some(catalog::SessionListFacts::from_writer(&fold))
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
    working_at: Option<StorageRevision>,
    verified: Option<(Arc<VerifiedPrefix>, Box<WriterTip>)>,
}

// The content digest and the optional file witness describe the same
// revision. A suspended writer moves them into the bounded checkpoint.
pub(super) struct WriterTip {
    revision: StorageRevision,
    hash: HashContext,
    files: Option<cache::SourceFiles>,
    last_snapshot: Option<(StorageRevision, String)>,
}

impl WriterTip {
    fn verified_files(&self, owner: &ConversationOwner) -> bool {
        self.files.is_some() && self.files == cache::SourceFiles::observe(owner)
    }
}

impl WriterBackend {
    // A cold writer used to unpack the entire tail to check its receipts,
    // then unpack it again to rebuild the typed state. Collect both in one
    // pinned visit. The lease still verifies the physical rows and chunks.
    fn cold_admission(owner: &ConversationOwner) -> Result<Option<Box<Admission>>> {
        // Continue with the same pinned tail used for admission sizing.
        let tail = open_tail(owner)?;
        if tail.head().session_seq < 128 && !heavyweight_tail(&tail) {
            return Ok(None);
        }
        let id = owner.launch.binding.session_id;
        let (_, tail, hash, fold) =
            replay_pinned(owner, id, Some(tail), &|| false, |fold, record, _| {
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
        let (_, tip) = self.verified.as_ref().context("unverified Conversation")?;
        ensure!(
            tip.revision == fold.revision() && self.verified_files(),
            "stale working projection"
        );
        let (key, body) = checkpoint::working_bytes(&self.owner, &tip.hash, fold)?;
        self.writer
            .materialize_working_state(position(tip.revision), &key, &body)?;
        self.working_at = Some(tip.revision);
        self.verified.as_mut().unwrap().1.files = cache::SourceFiles::observe(&self.owner);
        Ok(())
    }

    pub(super) fn open(
        owner: ConversationOwner,
        slot: &mut Option<Box<Admission>>,
    ) -> Result<(Box<Self>, Option<Fold>)> {
        let binding = prepared::carrier(&owner.launch);
        let candidate = slot
            .take_if(|saved| saved.owner == owner)
            .filter(|saved| match &saved.fold {
                SavedFold::Working(_, files, ..) | SavedFold::Paged(_, files, _) => {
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
            working_at: None,
        };
        let fold = candidate.filter(|_| reused).and_then(|saved| {
            // A detached recovery already authenticated this copy. Replace
            // only after a miss (legacy/full replay) or the normal interval.
            let replace_backup = !matches!(saved.fold, SavedFold::Working(..));
            let fold = match saved.fold {
                SavedFold::Replayed(fold) | SavedFold::Paged(fold, ..) => *fold,
                SavedFold::Working(fold, files, at, _) => {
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
            let tip = Box::new(WriterTip {
                revision: fold.revision(),
                hash: saved.hash,
                files: cache::SourceFiles::observe(&backend.owner),
                last_snapshot: None,
            });
            if !backend.restore_checkpoint(tip, &fold) {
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

    pub(super) fn root(&self) -> &Path {
        &self.owner.root
    }

    pub(super) fn has_working_state(&self) -> bool {
        self.working_at.is_some()
            && self.working_at == self.verified.as_ref().map(|(_, tip)| tip.revision)
    }

    pub(super) fn checkpoint_conversation(&self, file: &std::fs::File) {
        let _ = checkpoint::save(self, file);
    }

    pub(super) fn verified_files(&self) -> bool {
        self.verified
            .as_ref()
            .is_some_and(|(_, tip)| tip.verified_files(&self.owner))
    }

    pub(super) fn verified_owner(&self, owner: &ConversationOwner) -> bool {
        self.owner == *owner && self.verified_files()
    }

    // A verified, uninterrupted append lineage already authenticated this
    // cut. Never derive it from a caller's old handle or a cache descriptor.
    pub(super) fn remember_snapshot(&mut self, digest: &str) -> Option<(StorageRevision, String)> {
        let (_, tip) = self.verified.as_mut()?;
        if tip
            .last_snapshot
            .as_ref()
            .is_some_and(|(at, _)| *at == tip.revision)
        {
            return None;
        }
        tip.last_snapshot.replace((tip.revision, digest.to_owned()))
    }

    pub(super) fn matches_tip(&self, source: &StorageSnapshot) -> bool {
        self.verified.as_ref().is_some_and(|(_, tip)| {
            source.session.session_id == self.owner.launch.binding.session_id
                && source.revision == tip.revision
                && source.content_sha256 == lower_hex(&tip.hash.clone().finalize())
        })
    }

    // Unlike hibernation, standby keeps the writer's own verified stage and
    // tip. Reopening the stage on every model response scans the sealed donor.
    #[cfg(feature = "nano-standby")]
    pub(super) fn release_caches(&mut self) {
        self.writer.release_idle_memory();
    }

    #[cfg(feature = "nano-standby")]
    pub(super) fn recover_parked(
        &mut self,
        dir: &Path,
        id: SessionId,
        parked: crate::fold::Parked,
    ) -> Result<Fold> {
        let revision = parked.revision();
        let recovered = parked.thaw().filter(|fold| {
            fold.revision() == revision
                && self.verified.as_ref().is_some_and(|(_, tip)| {
                    tip.revision == revision && tip.verified_files(&self.owner)
                })
        });
        let fold = match recovered {
            Some(fold) => fold,
            None => {
                self.verified = None;
                self.restore_fold(id)?
            }
        };
        // A scratch read or canonical replay can overlap an external change.
        // Check the owner and physical head after either path, under the lease.
        ensure!(
            owner(dir)?.as_ref() == Some(&self.owner)
                && fold.revision() == revision
                && self.writer.head()? == position(revision)
                && self.verified_files(),
            "Conversation changed during standby"
        );
        Ok(fold)
    }

    pub(super) fn suspend(&mut self) -> Option<Box<WriterTip>> {
        // Pinned snapshots can outlive the writer's own stage.
        let tip = self.verified.take().map(|(_, tip)| tip);
        self.writer.release_idle_memory();
        tip
    }

    pub(super) fn restore_checkpoint(&mut self, tip: Box<WriterTip>, fold: &Fold) -> bool {
        if tip.revision != fold.revision()
            || !tip.verified_files(&self.owner)
            || self.writer.head().map(revision).ok() != Some(tip.revision)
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
        if !tip.verified_files(&self.owner) {
            return false;
        }
        self.verified = Some((VerifiedPrefix::pin(&self.owner, stage), tip));
        true
    }

    pub(super) fn snapshot(&mut self, id: SessionId) -> Result<Box<dyn RecordSnapshot>> {
        if let Some((prefix, tip)) = &self.verified {
            let tail = open_tail(&self.owner)?;
            ensure!(
                revision(tail.head()) == tip.revision,
                "Conversation head differs from the current writer"
            );
            return Ok(Box::new(ConversationSnapshot::new(
                prefix.clone(),
                tail,
                id,
                tip.hash.clone(),
            )));
        }
        Ok(validated_snapshot(&self.owner, id, None, None, &|| false)?.0)
    }

    pub(super) fn restore_fold(&mut self, id: SessionId) -> Result<Fold> {
        self.working_at = None;
        if let Ok((snapshot, saved)) = checkpoint::working(&self.owner)
            && let SavedFold::Working(fold, files, at, _) = saved.fold
            && position(fold.revision()) == self.writer.head()?
        {
            self.working_at = at;
            self.verified = Some((
                snapshot.prefix,
                Box::new(WriterTip {
                    revision: fold.revision(),
                    hash: saved.hash,
                    files: Some(files),
                    last_snapshot: None,
                }),
            ));
            return Ok(*fold);
        }
        let observed = cache::SourceFiles::observe(&self.owner);
        let (prefix, _tail, hash, fold) =
            replay_pinned(&self.owner, id, None, &|| false, |fold, record, _| {
                fold.apply_replayed(id, record.into(), |_| {})
            })?;
        let files = observed
            .filter(|files| Some(files) == cache::SourceFiles::observe(&self.owner).as_ref());
        self.verified = Some((
            prefix,
            Box::new(WriterTip {
                revision: fold.revision(),
                hash,
                files,
                last_snapshot: None,
            }),
        ));
        Ok(fold)
    }

    pub(super) fn append(&mut self, record: &JournalRecord, fold: &Fold) -> Result<()> {
        let bytes = serde_json::to_vec(record)?;
        let current = position(fold.revision());
        ensure!(
            current.session_seq == record.session_seq,
            "Conversation append revision mismatch"
        );
        let (prefix, mut tip) = self
            .verified
            .take()
            .context("Conversation writer was not validated")?;
        // Only carry a verified display witness over this writer's own commits.
        let unchanged = tip.verified_files(&self.owner);
        tip.hash.update(&bytes);
        // A settled turn is the normal restart boundary. Also bound recovery
        // for long tool loops which do not settle for hours.
        let state = if unchanged
            && (matches!(record.entry, JournalEntry::TurnSettled(_))
                || (record.session_seq.is_multiple_of(128) && record.turn_id.is_some()))
        {
            checkpoint::working_bytes(&self.owner, &tip.hash, fold).ok()
        } else {
            None
        };
        self.writer.append_with_state(
            CanonicalAppend {
                record_id: record.record_id,
                previous: position(tip.revision),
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
        tip.files = if unchanged {
            cache::SourceFiles::observe(&self.owner)
        } else {
            None
        };
        tip.revision = fold.revision();
        self.verified = Some((prefix, tip));
        let _ = checkpoint::backup(self, false);
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn batched_tail_preserves_the_fingerprint_across_record_boundaries() {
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
    let base = previous.session_seq;
    let mut writer = CanonicalWriter::open(&owner.root, &binding, base).unwrap();
    let mut expected = HashContext::new();
    expected.update(b"prefix");
    for size in [17, 5, 64 * 1024, 7, 1024 * 1024 + 3, 19] {
        let body = vec![size as u8; size];
        expected.update(&body);
        let current = CanonicalRevision {
            session_seq: previous.session_seq + 1,
            ..previous
        };
        writer
            .append(CanonicalAppend {
                previous,
                current,
                record_id: Uuid::new_v4(),
                body: &body,
            })
            .unwrap();
        previous = current;
    }
    drop(writer);
    let mut actual = HashContext::new();
    actual.update(b"prefix");
    let tail = open_tail(&owner).unwrap();
    visit_tail(&tail, base, Some(&mut actual), |_| Ok(())).unwrap();
    assert_eq!(actual.finalize(), expected.finalize());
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
    let (mut backend, _) = WriterBackend::open(owner, &mut None).unwrap();
    let revision = backend.restore_fold(id).unwrap().revision();
    let old_stage = Arc::downgrade(&backend.verified.as_ref().unwrap().0);
    let pinned = backend.snapshot(id).unwrap();

    drop(backend.suspend());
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
    assert_eq!(backend.restore_fold(id).unwrap().revision(), revision);
    assert_eq!(backend.snapshot(id).unwrap().fingerprint(), digest);
}
