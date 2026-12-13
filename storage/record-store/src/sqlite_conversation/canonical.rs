//! Canonical record continuations of an independently sealed legacy base.
//! One SQLite transaction publishes one record and its logical revision.

use super::*;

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
    base_session_seq: u64,
}

/// Physical location for export and diagnostics only. This does not admit a
/// session or provide a verified read transaction.
pub fn canonical_path(root: &Path, binding: &ConversationBinding) -> Result<PathBuf> {
    let (scope, slot) = paths(root, binding)?;
    canonical_directory(&scope)?;
    existing_database(&slot)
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

impl CanonicalWriter {
    /// Admit a new writer only after verifying the full existing tail under
    /// the receiver lease. The caller independently validates the sealed base.
    pub fn open(root: &Path, binding: &ConversationBinding, base_session_seq: u64) -> Result<Self> {
        let inner = SqliteConversationWriter::open_verified(root, binding, true, |db| {
            let head = read_state(db, binding, base_session_seq)?;
            let floor = base_revision(binding, base_session_seq);
            visit_rows(db, binding, base_session_seq, floor, head, |_| Ok(()))
        })?;
        Ok(Self {
            inner,
            base_session_seq,
        })
    }

    pub fn head(&self) -> Result<CanonicalRevision> {
        let tx = self.inner.db.unchecked_transaction()?;
        read_state(&tx, &self.inner.binding, self.base_session_seq)
    }

    /// Shed idle caches without closing the writer or releasing its lease.
    pub fn release_idle_memory(&mut self) {
        self.inner.db.flush_prepared_statement_cache();
        // Reclaiming clean pages is best effort, not part of a commit.
        let _ = self.inner.db.release_memory();
    }

    /// The UUID is the durable operation ID. An exact retry returns the
    /// original receipt even after later records have been appended.
    pub fn append(&mut self, append: CanonicalAppend<'_>) -> Result<CanonicalReceipt> {
        let binding = &self.inner.binding;
        let base = self.base_session_seq;
        ensure!(
            !append.record_id.is_nil()
                && append.previous.session_seq >= base
                && append.current.session_seq <= i64::MAX as u64
                && append.current.history_revision <= i64::MAX as u64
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

        let hash = canonical_digest(
            binding,
            base,
            append.record_id,
            append.previous,
            append.current,
            append.body,
        );
        let ordinal = append.current.session_seq - base;
        let mut payload = Vec::with_capacity(HEADER + append.body.len());
        payload.extend_from_slice(&append.previous.history_revision.to_be_bytes());
        payload.extend_from_slice(&append.current.history_revision.to_be_bytes());
        payload.extend_from_slice(hash.as_ref());
        payload.extend_from_slice(append.body);
        sqlite_rows::insert_next(&tx, ordinal, key, &payload)?;
        ensure!(
            tx.execute(
                "UPDATE conversation_head SET sequence=?1,history_revision=?2
                 WHERE singleton=1 AND sequence=?3 AND history_revision=?4",
                params![
                    i64::try_from(ordinal)?,
                    i64::try_from(append.current.history_revision)?,
                    i64::try_from(head.session_seq - base)?,
                    i64::try_from(head.history_revision)?,
                ],
            )? == 1,
            "canonical Conversation head moved during append"
        );
        tx.commit()?;
        Ok(CanonicalReceipt {
            record_id: append.record_id,
            generation: binding.generation,
            previous: append.previous,
            current: append.current,
            record_sha256: digest_hex(hash),
        })
    }
}

/// An independently pinned receiver tail. A later commit cannot alter its
/// head or rows. Readers verify bodies when consumed.
pub struct CanonicalSnapshot {
    db: Connection,
    binding: ConversationBinding,
    base_session_seq: u64,
    head: CanonicalRevision,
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
        })
    }

    pub fn head(&self) -> CanonicalRevision {
        self.head
    }

    fn ordinal(&self, session_seq: u64) -> Result<i64> {
        ensure!(
            session_seq > self.base_session_seq && session_seq <= self.head.session_seq,
            "canonical Conversation seek outside pinned tail"
        );
        Ok(i64::try_from(session_seq - self.base_session_seq)?)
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
        let ordinal = self.ordinal(session_seq)?;
        let bytes: i64 = self
            .db
            .prepare_cached("SELECT length(payload) FROM journal WHERE sequence=?1")?
            .query_row([ordinal], |row| row.get(0))?;
        let bytes = usize::try_from(bytes)?;
        ensure!(
            bytes > HEADER && bytes - HEADER <= MAX_BODY,
            "invalid canonical Conversation record size"
        );
        if bytes - HEADER > max_body {
            return Ok(None);
        }
        self.read(session_seq, visit).map(Some)
    }

    /// Seek within the already pinned logical extent and authenticate the
    /// selected row. Sequences absent from the tail are rejected.
    pub fn read<T>(
        &self,
        session_seq: u64,
        visit: impl FnOnce(CanonicalRecord<'_>) -> Result<T>,
    ) -> Result<T> {
        read_one(
            &self.db,
            &self.binding,
            self.base_session_seq,
            self.head,
            Lookup::Sequence(self.ordinal(session_seq)?),
            visit,
        )?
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
        let result = read_one(
            &self.db,
            &self.binding,
            self.base_session_seq,
            self.head,
            Lookup::RecordId(
                record_id
                    .hyphenated()
                    .encode_lower(&mut Uuid::encode_buffer()),
            ),
            visit,
        )?;
        if result.is_none() {
            self.visit_after(self.base_session_seq, |_| Ok(()))?;
        }
        Ok(result)
    }

    /// Visit the complete suffix once, without copying row bodies. Observations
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
        visit_rows(&self.db, &self.binding, base, after, self.head, visit)
    }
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
    })?;
    let mut rows = match lookup {
        Lookup::Sequence(seq) => stmt.query([seq])?,
        Lookup::RecordId(id) => stmt.query([id])?,
    };
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let record = decode_record(binding, base_session_seq, row)?;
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
        let mut stmt =
            db.prepare_cached("SELECT substr(payload,9,8) FROM journal WHERE sequence=?1")?;
        let mut rows = stmt.query([i64::try_from(ordinal - 1)?])?;
        let row = rows
            .next()?
            .context("missing canonical Conversation predecessor")?;
        u64::from_be_bytes(sqlite_rows::payload_bytes(row, 0)?.try_into()?)
    };
    ensure!(
        previous_revision == record.receipt.previous.history_revision,
        "canonical Conversation predecessor revision mismatch"
    );
    visit(record).map(Some)
}

fn visit_rows(
    db: &Connection,
    binding: &ConversationBinding,
    base_session_seq: u64,
    mut at: CanonicalRevision,
    head: CanonicalRevision,
    mut visit: impl FnMut(CanonicalRecord<'_>) -> Result<()>,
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
        let record = decode_record(binding, base_session_seq, row)?;
        ensure!(
            record.receipt.previous == at && record.receipt.current.session_seq <= head.session_seq,
            "discontinuous canonical Conversation tail"
        );
        at = record.receipt.current;
        visit(record)?;
    }
    ensure!(at == head, "incomplete canonical Conversation tail");
    Ok(())
}

fn decode_record<'a>(
    binding: &ConversationBinding,
    base_session_seq: u64,
    row: &'a rusqlite::Row<'_>,
) -> Result<CanonicalRecord<'a>> {
    let ordinal = u64::try_from(row.get::<_, i64>(0)?)?;
    let session_seq = ordinal
        .checked_add(base_session_seq)
        .filter(|&seq| ordinal > 0 && seq <= i64::MAX as u64)
        .context("invalid canonical Conversation record ordinal")?;
    let raw = row.get_ref(1)?.as_str()?;
    let record_id = Uuid::parse_str(raw)?;
    ensure!(
        !record_id.is_nil() && matches_uuid_text(raw, record_id),
        "invalid canonical Conversation record ID"
    );
    let payload = sqlite_rows::payload_bytes(row, 2)?;
    ensure!(
        payload.len() > HEADER && payload.len() - HEADER <= MAX_BODY,
        "invalid canonical Conversation record size"
    );
    let previous = CanonicalRevision {
        session_seq: session_seq - 1,
        history_revision: u64::from_be_bytes(payload[..8].try_into()?),
    };
    let current = CanonicalRevision {
        session_seq,
        history_revision: u64::from_be_bytes(payload[8..16].try_into()?),
    };
    ensure!(
        previous.history_revision >= binding.base_history_revision
            && current.history_revision <= i64::MAX as u64
            && valid_transition(previous, current),
        "invalid canonical Conversation record revision"
    );
    let body = &payload[HEADER..];
    let hash = canonical_digest(
        binding,
        base_session_seq,
        record_id,
        previous,
        current,
        body,
    );
    ensure!(
        hash.as_ref() == &payload[16..HEADER],
        "canonical Conversation record digest mismatch"
    );
    Ok(CanonicalRecord {
        receipt: CanonicalReceipt {
            record_id,
            generation: binding.generation,
            previous,
            current,
            record_sha256: digest_hex(hash),
        },
        body,
    })
}

fn valid_transition(previous: CanonicalRevision, current: CanonicalRevision) -> bool {
    previous.session_seq.checked_add(1) == Some(current.session_seq)
        && current
            .history_revision
            .checked_sub(previous.history_revision)
            .is_some_and(|advance| advance <= 1)
}

fn canonical_digest(
    binding: &ConversationBinding,
    base_session_seq: u64,
    id: Uuid,
    previous: CanonicalRevision,
    current: CanonicalRevision,
    body: &[u8],
) -> digest::Digest {
    let mut hash = binding_digest(CANONICAL_FORMAT, binding, id);
    for value in [
        base_session_seq,
        current.session_seq,
        previous.history_revision,
        current.history_revision,
    ] {
        hash.update(&value.to_be_bytes());
    }
    hash.update(body);
    hash.finish()
}
