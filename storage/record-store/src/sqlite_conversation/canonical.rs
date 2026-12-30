//! Canonical record continuations of an independently sealed legacy base.
//! One SQLite transaction publishes one record and its logical revision.

use super::*;
pub(super) mod working;

const CANONICAL_FORMAT: &str = "sqlite-conversation-canonical/v1";
const CANONICAL_SCHEMA: &str = "CREATE TABLE conversation_canonical (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    format TEXT NOT NULL,
    base_session_seq INTEGER NOT NULL CHECK(base_session_seq>=0)
)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalRevision {
    pub session_seq: u64,
    pub history_revision: u64,
}

pub struct CanonicalAppend<'a> {
    pub record_id: Uuid,
    pub previous: CanonicalRevision,
    pub current: CanonicalRevision,
    pub body: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalReceipt {
    pub record_id: Uuid,
    pub generation: Uuid,
    pub previous: CanonicalRevision,
    pub current: CanonicalRevision,
    pub record_sha256: String,
}

#[derive(Debug)]
pub struct CanonicalRecord<'a> {
    pub receipt: CanonicalReceipt,
    pub body: &'a [u8],
}

pub struct CanonicalWriter {
    inner: SqliteConversationWriter,
    data_version: i64,
    blocks: chunks::WrittenBlocks,
    base_session_seq: u64,
}

/// Reserve an empty prepared receiver for canonical rows and hold its exclusive
/// lease until drop. The caller owns publication of the new session owner.
/// Retrying an interrupted publication accepts only the same empty genesis.
pub fn reserve_canonical_genesis(
    root: &Path,
    binding: &ConversationBinding,
    base_session_seq: u64,
) -> Result<CanonicalWriter> {
    i64::try_from(base_session_seq).context("canonical base sequence outside SQLite range")?;
    let mut inner = SqliteConversationWriter::open_verified(root, binding, true, |db| {
        verify_genesis(db, binding, base_session_seq).map(drop)
    })?;
    let tx = inner
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !verify_genesis(&tx, binding, base_session_seq)? {
        tx.execute_batch(CANONICAL_SCHEMA)?;
        tx.execute(
            "INSERT INTO conversation_canonical VALUES(1,?1,?2)",
            params![CANONICAL_FORMAT, i64::try_from(base_session_seq)?],
        )?;
    }
    tx.commit()?;
    Ok(CanonicalWriter {
        data_version: data_version(&inner.db)?,
        blocks: Default::default(),
        inner,
        base_session_seq,
    })
}

fn verify_genesis(
    db: &Connection,
    binding: &ConversationBinding,
    base_session_seq: u64,
) -> Result<bool> {
    let canonical = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='conversation_canonical')",
        [],
        |r| r.get::<_, bool>(0),
    )?;
    if canonical {
        let head = read_state(db, binding, base_session_seq)?;
        ensure!(
            head.session_seq == base_session_seq,
            "canonical Conversation genesis already has records"
        );
    } else {
        verify_tip(
            db,
            binding,
            ExpectedTip {
                boundary: Boundary {
                    sequence: 0,
                    history_revision: binding.base_history_revision,
                },
                terminal: None,
            },
        )?;
    }
    Ok(canonical)
}

fn data_version(db: &Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

// A checkpoint covers the exact carrier bytes, sealed donor, head and
// caller-owned typed projection. Its key belongs to the trusted service.
fn checkpoint_digest(
    db: &Connection,
    binding: &ConversationBinding,
    base: u64,
    head: CanonicalRevision,
    body: &[u8],
) -> Result<(digest::Digest, digest::Digest)> {
    let physical = physical_digest(db)?;
    let signed = checkpoint_payload(binding, base, head, &physical, body);
    Ok((physical, signed))
}

fn checkpoint_payload(
    binding: &ConversationBinding,
    base: u64,
    head: CanonicalRevision,
    physical: &digest::Digest,
    body: &[u8],
) -> digest::Digest {
    let mut hash = binding_digest("proteus-writer-checkpoint/v1", binding, Uuid::nil());
    hash.update(physical.as_ref());
    finish_row_digest(hash, &[base, head.session_seq, head.history_revision], body)
}

impl VerifiedTail {
    /// Bind a projection from a complete pinned visit to that exact tail.
    /// Reopening still checks the physical digest under the writer lease.
    pub fn seal_checkpoint(&self, key: &ring::hmac::Key, body: &[u8]) -> ring::hmac::Tag {
        let signed = checkpoint_payload(&self.binding, self.base, self.head, &self.digest, body);
        ring::hmac::sign(key, signed.as_ref())
    }
}

impl CanonicalWriter {
    pub fn seal_checkpoint(
        &self,
        key: &ring::hmac::Key,
        head: CanonicalRevision,
        body: &[u8],
    ) -> Result<ring::hmac::Tag> {
        let tx = self.inner.db.unchecked_transaction()?;
        ensure!(
            read_state(&tx, &self.inner.binding, self.base_session_seq)? == head
                && data_version(&tx)? == self.data_version,
            "external change before checkpoint"
        );
        let (_, digest) =
            checkpoint_digest(&tx, &self.inner.binding, self.base_session_seq, head, body)?;
        Ok(ring::hmac::sign(key, digest.as_ref()))
    }

    /// Admit a new writer only after verifying the full existing tail under
    /// the receiver lease. The caller independently validates the sealed base.
    pub fn open(root: &Path, binding: &ConversationBinding, base_session_seq: u64) -> Result<Self> {
        Ok(Self::open_reusing(root, binding, base_session_seq, None)?.0)
    }

    /// Recheck the evidence under the receiver lease. A complete visit pins all
    /// physical bytes. A working projection pins its own boundary and head.
    /// An external recovery point also rechecks each intervening record.
    pub fn open_reusing(
        root: &Path,
        binding: &ConversationBinding,
        base_session_seq: u64,
        proof: Option<&VerifiedTail>,
    ) -> Result<(Self, bool)> {
        let mut reused = false;
        let inner = SqliteConversationWriter::open_verified(root, binding, true, |db| {
            let head = read_state(db, binding, base_session_seq)?;
            if let Some(proof) = proof
                && proof.binding == *binding
                && proof.base == base_session_seq
                && proof.head == head
                && (match proof.source {
                    TailSource::Full => physical_digest(db)?,
                    TailSource::Working => working::witness(db, base_session_seq, head)?,
                    TailSource::Recovery(at) => {
                        working::recovery_witness(db, binding, base_session_seq, at, head, |_| {
                            Ok(())
                        })?
                    }
                })
                .as_ref()
                    == proof.digest.as_ref()
            {
                reused = true;
                return Ok(());
            }
            let floor = base_revision(binding, base_session_seq);
            visit_rows(db, binding, base_session_seq, floor, head, |_| Ok(()))
        })?;
        Ok((
            Self {
                data_version: data_version(&inner.db)?,
                blocks: Default::default(),
                inner,
                base_session_seq,
            },
            reused,
        ))
    }

    pub fn head(&self) -> Result<CanonicalRevision> {
        let tx = self.inner.db.unchecked_transaction()?;
        read_state(&tx, &self.inner.binding, self.base_session_seq)
    }

    /// Shed idle caches without closing the writer or releasing its lease.
    pub fn release_idle_memory(&mut self) {
        self.blocks = Default::default();
        self.inner.db.flush_prepared_statement_cache();
        // Reclaiming clean pages is best effort, not part of a commit.
        let _ = self.inner.db.release_memory();
    }

    /// The UUID is the durable operation ID. An exact retry returns the
    /// original receipt even after later records have been appended.
    pub fn append(&mut self, append: CanonicalAppend<'_>) -> Result<CanonicalReceipt> {
        self.append_with_state(append, None)
    }

    /// Commit the new materialized state and its boundary in the same transaction.
    pub fn append_with_state(
        &mut self,
        append: CanonicalAppend<'_>,
        state: Option<(&ring::hmac::Key, &[u8])>,
    ) -> Result<CanonicalReceipt> {
        let binding = &self.inner.binding;
        let base = self.base_session_seq;
        ensure!(
            !append.record_id.is_nil()
                && append.previous.session_seq >= base
                && append.current.session_seq <= i64::MAX as u64
                && valid_transition(append.previous, append.current)
                && !append.body.is_empty()
                && append.body.len() <= MAX_BODY,
            "invalid canonical Conversation append"
        );
        let tx = self
            .inner
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let head = read_state(&tx, binding, base)?;
        let mut key_buffer = Uuid::encode_buffer();
        let key = append.record_id.hyphenated().encode_lower(&mut key_buffer);
        let existing = read_one(&tx, binding, base, head, Lookup::RecordId(key), |record| {
            ensure!(
                record.receipt.previous == append.previous
                    && record.receipt.current == append.current
                    && record.body == append.body,
                "conflicting canonical Conversation operation retry"
            );
            Ok(record.receipt)
        })?;
        if let Some(receipt) = existing {
            return Ok(receipt);
        }
        ensure!(
            append.previous == head,
            "stale canonical Conversation revision"
        );

        let hash = append.digest(binding, base);
        let ordinal = append.current.session_seq - base;
        let previous = append.previous.history_revision;
        let current = append.current.history_revision;
        // BEGIN IMMEDIATE excludes external writers until commit. Take the
        // cache out so a rollback cannot leave references to unwritten data.
        let mut blocks = std::mem::take(&mut self.blocks);
        if append.body.len() >= chunks::MIN_BODY && data_version(&tx)? != self.data_version {
            blocks = Default::default();
        }
        let root = (append.body.len() >= chunks::MIN_BODY)
            .then(|| chunks::store(&tx, append.body, &mut blocks))
            .transpose()?;
        let stored = root.as_ref().map_or(append.body, |r| r.as_slice());
        ensure!(
            insert_journal_row(
                &tx,
                ordinal,
                key,
                previous,
                current,
                &hash,
                stored,
                root.is_some()
            )? == 1,
            "canonical Conversation head moved during append"
        );
        if let Some((key, body)) = state {
            ensure!(
                data_version(&tx)? == self.data_version,
                "external change before working state"
            );
            working::store(&tx, binding, base, append.current, &hash, key, body)?;
        }
        tx.commit()?;
        self.blocks = blocks;
        Ok(append.into_receipt(binding, hash))
    }
}

/// An independently pinned receiver tail. A later commit cannot alter its
/// head or rows. Readers verify bodies when consumed.
pub struct CanonicalSnapshot {
    db: Connection,
    binding: ConversationBinding,
    base_session_seq: u64,
    head: CanonicalRevision,
    visited: std::cell::Cell<bool>,
}

impl CanonicalSnapshot {
    pub fn open(root: &Path, binding: &ConversationBinding, base_session_seq: u64) -> Result<Self> {
        let db = open_read_transaction(root, binding)?;
        let head = read_state(&db, binding, base_session_seq)?;
        Ok(Self {
            db,
            binding: binding.clone(),
            base_session_seq,
            head,
            visited: std::cell::Cell::new(false),
        })
    }

    pub fn head(&self) -> CanonicalRevision {
        self.head
    }

    /// Scheduling hint only. Walk a bounded number of headers in the pinned
    /// transaction, never the chunk tree. A hit is not a verified receipt:
    /// the caller must still validate every record and recheck under lease.
    pub fn tail_bytes_at_least(&self, mut budget: usize, max_rows: u32) -> Result<bool> {
        let mut stmt = self.db.prepare_cached(
            "SELECT length(payload), CASE WHEN length(payload)=?1 THEN payload END
             FROM journal ORDER BY sequence DESC LIMIT ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![
            i64::try_from(HEADER + chunks::ROOT)?,
            max_rows
        ])?;
        while let Some(row) = rows.next()? {
            let bytes = logical_body_len(row, 0, 1)?;
            budget = budget.saturating_sub(bytes);
            if budget == 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Drop evictable scan pages without ending the pinned read transaction.
    pub fn release_read_cache(&self) {
        let _ = self.db.release_memory();
    }

    fn ordinal(&self, session_seq: u64) -> Result<i64> {
        ensure!(
            session_seq > self.base_session_seq && session_seq <= self.head.session_seq,
            "canonical Conversation seek outside pinned tail"
        );
        Ok(i64::try_from(session_seq - self.base_session_seq)?)
    }

    fn read_selected<T>(
        &self,
        lookup: Lookup<'_>,
        visit: impl FnOnce(CanonicalRecord<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        read_one(
            &self.db,
            &self.binding,
            self.base_session_seq,
            self.head,
            lookup,
            visit,
        )
    }

    /// A provisional reader can stop before fetching a large BLOB. The length
    /// and authenticated body come from the same pinned read transaction.
    /// None means the body exceeded the caller's budget, never a missing row.
    pub fn read_bounded<T>(
        &self,
        session_seq: u64,
        max_body: usize,
        visit: impl FnOnce(CanonicalRecord<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        self.read_selected(Lookup::Bounded(self.ordinal(session_seq)?, max_body), visit)
    }

    /// Routing hint for a provisional display scan only. An unchanged revision
    /// lets the reader skip a large diagnostic without loading its chunks.
    /// The header alone cannot authenticate a row or confirm a snapshot.
    pub fn preview_changes_history(&self, session_seq: u64, expected: u64) -> Result<bool> {
        let ordinal = self.ordinal(session_seq)?;
        let blob = self
            .db
            .blob_open(rusqlite::MAIN_DB, c"journal", c"payload", ordinal, true)?;
        canonical_body_len(blob.len())?;
        let mut header = [0; 16];
        blob.read_at_exact(&mut header, 0)?;
        blob.close()?;
        let previous = u64::from_be_bytes(header[..8].try_into()?) & !chunks::PACKED;
        let current = u64::from_be_bytes(header[8..].try_into()?);
        ensure!(
            current == expected
                && previous >= self.binding.base_history_revision
                && current <= self.head.history_revision
                && valid_history_step(previous, current),
            "invalid Conversation preview revision"
        );
        Ok(previous != current)
    }

    /// Seek within the already pinned logical extent and authenticate the
    /// selected row. Sequences absent from the tail are rejected.
    pub fn read<T>(
        &self,
        session_seq: u64,
        visit: impl FnOnce(CanonicalRecord<'_>) -> Result<T>,
    ) -> Result<T> {
        self.read_selected(Lookup::Sequence(self.ordinal(session_seq)?), visit)?
            .context("missing canonical Conversation record")
    }

    /// Find a particular durable row by operation ID. Absence is only exposed
    /// after validating the full tail, since a broken row could hide the match.
    pub fn find<T>(
        &self,
        record_id: Uuid,
        visit: impl FnOnce(CanonicalRecord<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        ensure!(!record_id.is_nil(), "missing canonical operation identity");
        let mut key_buffer = Uuid::encode_buffer();
        let key = record_id.hyphenated().encode_lower(&mut key_buffer);
        let result = self.read_selected(Lookup::RecordId(key), visit)?;
        if result.is_none() {
            self.visit_after(self.base_session_seq, |_| Ok(()))?;
        }
        Ok(result)
    }

    /// Visit the complete suffix once, reusing one buffer for shared records. Observations
    /// are provisional until the visit reaches and authenticates the pinned head.
    pub fn visit_after(
        &self,
        after_seq: u64,
        visit: impl FnMut(CanonicalRecord<'_>) -> Result<()>,
    ) -> Result<()> {
        let base = self.base_session_seq;
        ensure!(
            (base..=self.head.session_seq).contains(&after_seq),
            "canonical Conversation seek outside pinned tail"
        );
        let after = if base == after_seq {
            base_revision(&self.binding, base)
        } else {
            self.read(after_seq, |record| Ok(record.receipt.current))?
        };
        visit_rows(&self.db, &self.binding, base, after, self.head, visit)?;
        if after_seq == base {
            self.visited.set(true);
        }
        Ok(())
    }

    /// Project owned rows over the entire already pinned tail. Keep the same
    /// ordered receipt checks as visit_after, but release large raw scratch
    /// before the caller folds each typed result into its answer.
    pub fn visit_owned_rows<T>(
        &self,
        project: impl FnMut(CanonicalRecord<'_>) -> Result<T>,
        visit: impl FnMut(T) -> Result<()>,
    ) -> Result<()> {
        let base = self.base_session_seq;
        visit_rows_projecting(
            &self.db,
            &self.binding,
            base,
            (base_revision(&self.binding, base), self.head),
            chunks::Reader::owned_rows(),
            project,
            visit,
        )?;
        // As in visit_after(base), only a complete, successful visit proves the tail.
        self.visited.set(true);
        Ok(())
    }

    /// The caller must supply the same private service key used at seal time.
    pub fn authenticate_checkpoint(
        &self,
        key: &ring::hmac::Key,
        body: &[u8],
        tag: &[u8],
    ) -> Result<VerifiedTail> {
        let (digest, signed) = checkpoint_digest(
            &self.db,
            &self.binding,
            self.base_session_seq,
            self.head,
            body,
        )?;
        ring::hmac::verify(key, signed.as_ref(), tag)
            .map_err(|_| anyhow::anyhow!("invalid checkpoint"))?;
        Ok(VerifiedTail {
            binding: self.binding.clone(),
            base: self.base_session_seq,
            head: self.head,
            source: TailSource::Full,
            digest,
        })
    }

    pub fn verified_tail(&self) -> Result<VerifiedTail> {
        ensure!(self.visited.get(), "incomplete Conversation visit");
        Ok(VerifiedTail {
            binding: self.binding.clone(),
            base: self.base_session_seq,
            head: self.head,
            source: TailSource::Full,
            digest: physical_digest(&self.db)?,
        })
    }
}

/// Process-private evidence, never accepted from a sidecar or caller bytes.
pub struct VerifiedTail {
    binding: ConversationBinding,
    base: u64,
    head: CanonicalRevision,
    digest: digest::Digest,
    source: TailSource,
}

enum TailSource {
    Full,
    Working,
    Recovery(CanonicalRevision),
}

// Match every input to decode_record, including shared blocks. Length
// framing and strict SQLite types prevent ambiguous row boundaries.
fn physical_digest(db: &Connection) -> Result<digest::Digest> {
    let mut hash = digest::Context::new(&SHA256);
    let mut stmt =
        db.prepare("SELECT sequence,record_id,payload FROM journal ORDER BY sequence")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        hash.update(&[1]);
        hash.update(&row.get::<_, i64>(0)?.to_be_bytes());
        let key = row.get_ref(1)?.as_str()?.as_bytes();
        let data = row.get_ref(2)?.as_blob()?;
        for field in [key, data] {
            hash.update(&(field.len() as u64).to_be_bytes());
            hash.update(field);
        }
    }
    if db.table_exists(Some("main"), "conversation_chunks")? {
        let mut stmt = db.prepare("SELECT key,body FROM conversation_chunks ORDER BY key")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            hash.update(&[2]);
            for col in 0..2 {
                let field = row.get_ref(col)?.as_blob()?;
                hash.update(&(field.len() as u64).to_be_bytes());
                hash.update(field);
            }
        }
    }
    Ok(hash.finish())
}

fn read_state(
    db: &Connection,
    binding: &ConversationBinding,
    base_session_seq: u64,
) -> Result<CanonicalRevision> {
    verify_schema_for(db, Some(CANONICAL_SCHEMA))?;
    ensure!(
        db.query_row(
            "SELECT format=?1 AND base_session_seq=?2
             FROM conversation_canonical WHERE singleton=1",
            params![CANONICAL_FORMAT, i64::try_from(base_session_seq)?],
            |r| r.get::<_, bool>(0),
        )?,
        "foreign canonical Conversation base size"
    );
    ensure!(
        db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM conversation_open)
                 AND NOT EXISTS(SELECT 1 FROM conversation_fact)",
            [],
            |r| r.get::<_, bool>(0),
        )?,
        "canonical Conversation has experimental attempt rows"
    );
    let head = read_head(db, binding)?;
    sqlite_rows::verify_committed_head(db, head.sequence, i64::MAX as u64 - base_session_seq)?;
    let revision = CanonicalRevision {
        session_seq: base_session_seq + head.sequence,
        history_revision: head.history_revision,
    };
    if head.sequence == 0 {
        ensure!(
            revision == base_revision(binding, base_session_seq)
                && db.query_row("SELECT NOT EXISTS(SELECT 1 FROM journal)", [], |r| {
                    r.get::<_, bool>(0)
                })?,
            "canonical Conversation empty head differs from the base"
        );
    }
    Ok(revision)
}

fn base_revision(binding: &ConversationBinding, base_session_seq: u64) -> CanonicalRevision {
    CanonicalRevision {
        session_seq: base_session_seq,
        history_revision: binding.base_history_revision,
    }
}

enum Lookup<'a> {
    Sequence(i64),
    Bounded(i64, usize),
    RecordId(&'a str),
}

fn read_one<T>(
    db: &Connection,
    binding: &ConversationBinding,
    base_session_seq: u64,
    head: CanonicalRevision,
    lookup: Lookup<'_>,
    visit: impl FnOnce(CanonicalRecord<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let mut stmt = db.prepare_cached(match lookup {
        Lookup::Sequence(_) => "SELECT sequence,record_id,payload FROM journal WHERE sequence=?1",
        Lookup::RecordId(_) => "SELECT sequence,record_id,payload FROM journal WHERE record_id=?1",
        // SQLite can inspect BLOB length without materializing the body. Do
        // not fetch the key or body for a skipped or structurally invalid row.
        Lookup::Bounded(..) => {
            "SELECT sequence,
            CASE WHEN length(payload) BETWEEN ?2 AND ?3 THEN record_id END AS record_id,
            CASE WHEN length(payload) BETWEEN ?2 AND ?3 THEN payload END AS payload,
            length(payload) FROM journal WHERE sequence=?1"
        }
    })?;
    let mut rows = match lookup {
        Lookup::Sequence(seq) => stmt.query([seq])?,
        Lookup::RecordId(id) => stmt.query([id])?,
        Lookup::Bounded(seq, budget) => stmt.query([
            seq,
            (HEADER + 1) as i64,
            (HEADER + budget.clamp(chunks::ROOT, MAX_BODY)) as i64,
        ])?,
    };
    let Some(row) = rows.next()? else {
        if matches!(lookup, Lookup::Bounded(..)) {
            return Err(rusqlite::Error::QueryReturnedNoRows.into());
        }
        return Ok(None);
    };
    if let Lookup::Bounded(_, budget) = lookup {
        let logical = logical_body_len(row, 3, 2)?;
        if logical > budget {
            return Ok(None);
        }
    }
    let mut scratch = chunks::Reader::default();
    let record = decode_record(db, binding, base_session_seq, row, &mut scratch)?;
    let current = record.receipt.current;
    ensure!(
        current.session_seq <= head.session_seq
            && current.history_revision <= head.history_revision
            && (current.session_seq != head.session_seq || current == head),
        "canonical Conversation record outside pinned revision"
    );
    let ordinal = current.session_seq - base_session_seq;
    let previous_revision = if ordinal == 1 {
        binding.base_history_revision
    } else {
        predecessor_revision(db, i64::try_from(ordinal - 1)?)?
    };
    ensure!(
        previous_revision == record.receipt.previous.history_revision,
        "canonical Conversation predecessor revision mismatch"
    );
    visit(record).map(Some)
}

fn predecessor_revision(db: &Connection, sequence: i64) -> Result<u64> {
    // substr materializes the entire payload. For a large BLOB, return its rowid
    // instead (the checked schema makes sequence INTEGER PRIMARY KEY). Keep the
    // original short / non-BLOB errors: blob_open also accepts TEXT.
    const CHUNK: usize = 64 * 1024;
    let mut stmt = db.prepare_cached(
        "SELECT CASE WHEN typeof(payload)='blob' AND length(payload)>?2
                THEN sequence ELSE substr(payload,9,8) END FROM journal WHERE sequence=?1",
    )?;
    let mut rows = stmt.query([sequence, CHUNK as i64])?;
    let row = rows
        .next()?
        .context("missing canonical Conversation predecessor")?;
    let rusqlite::types::ValueRef::Integer(rowid) = row.get_ref(0)? else {
        return Ok(u64::from_be_bytes(
            sqlite_rows::payload_bytes(row, 0)?.try_into()?,
        ));
    };

    // Consume every page in the pinned transaction, not just the revision:
    // an unreadable overflow page must still fail before invoking the visitor.
    let blob = db.blob_open(rusqlite::MAIN_DB, c"journal", c"payload", rowid, true)?;
    let mut buf = vec![0; CHUNK];
    blob.read_at_exact(&mut buf, 0)?;
    let revision = u64::from_be_bytes(buf[8..16].try_into()?);
    for offset in (CHUNK..blob.len()).step_by(CHUNK) {
        let n = CHUNK.min(blob.len() - offset);
        blob.read_at_exact(&mut buf[..n], offset)?;
    }
    blob.close()?;
    Ok(revision)
}

fn visit_rows(
    db: &Connection,
    binding: &ConversationBinding,
    base_session_seq: u64,
    at: CanonicalRevision,
    head: CanonicalRevision,
    visit: impl FnMut(CanonicalRecord<'_>) -> Result<()>,
) -> Result<()> {
    visit_rows_projecting(
        db,
        binding,
        base_session_seq,
        (at, head),
        chunks::Reader::sequential(),
        visit,
        |_| Ok(()),
    )
}

fn visit_rows_projecting<T>(
    db: &Connection,
    binding: &ConversationBinding,
    base_session_seq: u64,
    (mut at, head): (CanonicalRevision, CanonicalRevision),
    mut scratch: chunks::Reader,
    mut project: impl FnMut(CanonicalRecord<'_>) -> Result<T>,
    mut visit: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    let mut stmt = db.prepare(if at.session_seq == base_session_seq {
        "SELECT sequence,record_id,payload FROM journal ORDER BY sequence"
    } else {
        "SELECT sequence,record_id,payload FROM journal WHERE sequence>?1 ORDER BY sequence"
    })?;
    let mut rows = if at.session_seq == base_session_seq {
        stmt.query([])?
    } else {
        stmt.query([i64::try_from(at.session_seq - base_session_seq)?])?
    };
    while let Some(row) = rows.next()? {
        let record = decode_record(db, binding, base_session_seq, row, &mut scratch)?;
        ensure!(
            record.receipt.previous == at && record.receipt.current.session_seq <= head.session_seq,
            "discontinuous canonical Conversation tail"
        );
        at = record.receipt.current;
        let owned = project(record)?;
        scratch.finish_projection();
        visit(owned)?;
    }
    ensure!(at == head, "incomplete canonical Conversation tail");
    Ok(())
}

// The query must supply the payload for descriptor-sized records. A literal
// of that length has the same physical size, but does not have the packed bit.
fn logical_body_len(row: &rusqlite::Row<'_>, length: usize, payload: usize) -> Result<usize> {
    let len = canonical_body_len(usize::try_from(row.get::<_, i64>(length)?)?)?;
    if len == chunks::ROOT {
        let bytes = sqlite_rows::payload_bytes(row, payload)?;
        if bytes[0] & 0x80 != 0 {
            return chunks::length(&bytes[HEADER..]);
        }
    }
    Ok(len)
}

fn canonical_body_len(payload_len: usize) -> Result<usize> {
    payload_len
        .checked_sub(HEADER)
        .filter(|len| (1..=MAX_BODY).contains(len))
        .context("invalid canonical Conversation record size")
}

fn decode_record<'a>(
    db: &Connection,
    binding: &ConversationBinding,
    base_session_seq: u64,
    row: &'a rusqlite::Row<'_>,
    scratch: &'a mut chunks::Reader,
) -> Result<CanonicalRecord<'a>> {
    let ordinal = u64::try_from(row.get::<_, i64>(0)?)?;
    let session_seq = ordinal
        .checked_add(base_session_seq)
        .filter(|&seq| ordinal > 0 && seq <= i64::MAX as u64)
        .context("invalid canonical Conversation record ordinal")?;
    let record_id = uuid_key(row, 1, "invalid canonical Conversation record ID")?;
    let payload = sqlite_rows::payload_bytes(row, 2)?;
    canonical_body_len(payload.len())?;
    let previous = CanonicalRevision {
        session_seq: session_seq - 1,
        history_revision: u64::from_be_bytes(payload[..8].try_into()?) & !chunks::PACKED,
    };
    let current = CanonicalRevision {
        session_seq,
        history_revision: u64::from_be_bytes(payload[8..16].try_into()?),
    };
    ensure!(
        previous.history_revision >= binding.base_history_revision
            && valid_transition(previous, current),
        "invalid canonical Conversation record revision"
    );
    let body = if payload[0] & 0x80 != 0 {
        scratch.load(db, &payload[HEADER..])?
    } else {
        &payload[HEADER..]
    };
    let row = CanonicalAppend {
        record_id,
        previous,
        current,
        body,
    };
    let hash = row.digest(binding, base_session_seq);
    ensure!(
        hash.as_ref() == &payload[16..HEADER],
        "canonical Conversation record digest mismatch"
    );
    Ok(CanonicalRecord {
        receipt: row.into_receipt(binding, hash),
        body,
    })
}

fn valid_transition(previous: CanonicalRevision, current: CanonicalRevision) -> bool {
    previous.session_seq.checked_add(1) == Some(current.session_seq)
        && valid_history_step(previous.history_revision, current.history_revision)
}

impl CanonicalAppend<'_> {
    fn digest(&self, binding: &ConversationBinding, base_session_seq: u64) -> digest::Digest {
        finish_row_digest(
            binding_digest(CANONICAL_FORMAT, binding, self.record_id),
            &[
                base_session_seq,
                self.current.session_seq,
                self.previous.history_revision,
                self.current.history_revision,
            ],
            self.body,
        )
    }

    fn into_receipt(self, binding: &ConversationBinding, hash: digest::Digest) -> CanonicalReceipt {
        CanonicalReceipt {
            record_id: self.record_id,
            generation: binding.generation,
            previous: self.previous,
            current: self.current,
            record_sha256: digest_hex(hash),
        }
    }
}
