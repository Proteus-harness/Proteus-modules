//! Revision-bound SQLite projections. The journal and these tables commit together.
use super::*;
use crate::snapshot::Fold;
use proteus_contracts::{
    contracts::{StorageRevision, session_storage::SESSION_STORAGE_MAX_RECORD_BYTES},
    domain::SessionUsageSnapshot,
    storage::journal::{HistoryMutationKind, JournalEntry, JournalKind},
};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256, digest::common::hazmat::SerializableState};

const FOLD_LIMIT: usize = 16 * 1024 * 1024;
const CHECKPOINT_INTERVAL: u64 = 128;
const CHECKPOINT_SUFFIX_BYTES: usize = 8 * 1024 * 1024;
const FORMAT: u32 = 1;
const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS storage_head (
        id INTEGER PRIMARY KEY CHECK (id=1),
        format INTEGER NOT NULL, seq INTEGER NOT NULL, revision INTEGER NOT NULL,
        fingerprint TEXT NOT NULL, hash_state BLOB NOT NULL, suffix_bytes INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS storage_checkpoint (
        id INTEGER PRIMARY KEY CHECK (id=1),
        seq INTEGER NOT NULL, fold BLOB NOT NULL, usage BLOB NOT NULL,
        fold_checksum TEXT NOT NULL, usage_checksum TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS storage_display (
        seq INTEGER PRIMARY KEY, history INTEGER NOT NULL
    );";
const INVALIDATORS: [(&str, &str); 3] = [
    (
        "storage_head_insert",
        "CREATE TRIGGER storage_head_insert AFTER INSERT ON journal BEGIN DELETE FROM storage_head; END",
    ),
    (
        "storage_head_update",
        "CREATE TRIGGER storage_head_update AFTER UPDATE ON journal BEGIN DELETE FROM storage_head; END",
    ),
    (
        "storage_head_delete",
        "CREATE TRIGGER storage_head_delete AFTER DELETE ON journal BEGIN DELETE FROM storage_head; END",
    ),
];

// A pinned reader needs only the verified replay range for projected usage.
pub(super) struct Head {
    pub revision: StorageRevision,
    pub checkpoint_seq: u64,
}

pub(super) struct Index {
    pub head: Head,
    pub fingerprint: String,
    hash: Sha256,
    suffix_bytes: usize,
}

fn has_invalidation_triggers(conn: &Connection) -> Result<bool> {
    let mut query =
        conn.prepare_cached("SELECT sql FROM sqlite_schema WHERE type='trigger' AND name=?1")?;
    for (name, expected) in INVALIDATORS {
        let matches = query
            .query_row([name], |row| match row.get_ref(0)?.as_str() {
                Ok(sql) => Ok(sql == expected),
                Err(_) => Ok(row.get::<_, String>(0)? == expected),
            })
            .optional()?;
        if matches != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn read_head(conn: &Connection, end: u64) -> Result<Option<Index>> {
    if !is_writer_journal(conn) {
        return Ok(None);
    }
    read_writer_head(conn, end)
}

/// A foreign journal has no projection requirement. Once the immediate append
/// transaction recognizes the writer schema, its previous head is mandatory.
pub(super) fn read_append_head(
    tx: &rusqlite::Transaction<'_>,
    next_seq: u64,
) -> Result<Option<Index>> {
    if !is_writer_journal(tx) {
        return Ok(None);
    }
    Ok(Some(read_writer_head(tx, next_seq - 1)?.context(
        "SQLite projection head changed before append; recover the writer",
    )?))
}

fn read_writer_head(conn: &Connection, end: u64) -> Result<Option<Index>> {
    if !has_invalidation_triggers(conn)? {
        return Ok(None);
    }
    let Some((history_revision, fingerprint, hash, suffix_bytes, checkpoint_seq)) = conn
        .query_row(
            "SELECT revision, fingerprint, hash_state, suffix_bytes, (
                 SELECT seq FROM storage_checkpoint WHERE id=1
             ) FROM storage_head WHERE id=1 AND seq=?1 AND format=?2",
            params![i64::try_from(end)?, FORMAT],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, StoredHash>(2)?.0,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let Some(hash) = hash else {
        return Ok(None);
    };
    let Ok(history_revision) = u64::try_from(history_revision) else {
        return Ok(None);
    };
    let Ok(checkpoint_seq) = u64::try_from(checkpoint_seq.unwrap_or(0)) else {
        return Ok(None);
    };
    let Ok(suffix_bytes) = usize::try_from(suffix_bytes) else {
        return Ok(None);
    };
    if history_revision > end
        || checkpoint_seq > end
        || !crate::io::lower_hex_matches(&hash.clone().finalize(), &fingerprint)
    {
        return Ok(None);
    }
    let revision = StorageRevision {
        session_seq: end,
        history_revision,
    };
    Ok(Some(Index {
        head: Head {
            revision,
            checkpoint_seq,
        },
        fingerprint,
        hash,
        suffix_bytes,
    }))
}

// Decode the fixed-width SHA state while SQLite still owns the blob. FromSql
// preserves Row::get's ordinary column/type errors for non-blob values.
struct StoredHash(Option<Sha256>);

impl rusqlite::types::FromSql for StoredHash {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        Ok(Self(
            value
                .as_blob()?
                .try_into()
                .ok()
                .and_then(|raw| Sha256::deserialize(&raw).ok()),
        ))
    }
}

fn fingerprint_hex(hash: &Sha256) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in hash.clone().finalize() {
        write!(&mut hex, "{byte:02x}").expect("writing to String");
    }
    hex
}

fn save_head(
    conn: &Connection,
    revision: StorageRevision,
    hash: &Sha256,
    suffix_bytes: usize,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO storage_head (id,format,seq,revision,fingerprint,hash_state,suffix_bytes)
         VALUES (1,?1,?2,?3,?4,?5,?6)",
        params![
            FORMAT,
            i64::try_from(revision.session_seq)?,
            i64::try_from(revision.history_revision)?,
            fingerprint_hex(hash),
            &hash.serialize()[..],
            i64::try_from(suffix_bytes)?
        ],
    )?;
    Ok(())
}

fn save_checkpoint(conn: &Connection, id: SessionId, fold: &Fold) -> Result<()> {
    // Leave a usage report and current attempt boundary even when the writer
    // is too large to checkpoint. Other commits can still use the indexes.
    let bytes = bounded_json(fold)?.unwrap_or_default();
    let usage = serde_json::to_vec(&fold.usage.snapshot(id))?;
    conn.execute(
        "INSERT OR REPLACE INTO storage_checkpoint VALUES (1,?1,?2,?3,?4,?5)",
        params![
            i64::try_from(fold.session_seq)?,
            bytes,
            usage,
            crate::io::digest_hex(checkpoint_digest(id, fold.session_seq, &bytes)),
            crate::io::digest_hex(checkpoint_digest(id, fold.session_seq, &usage))
        ],
    )?;
    Ok(())
}

fn checkpoint_digest(id: SessionId, seq: u64, bytes: &[u8]) -> ring::digest::Digest {
    let mut hash = HashContext::new(&SHA256);
    hash.update(id.as_bytes());
    hash.update(&seq.to_le_bytes());
    hash.update(bytes);
    hash.finish()
}

fn decode_checkpoint<T: serde::de::DeserializeOwned>(
    id: SessionId,
    head: &Head,
    seq: u64,
    bytes: &[u8],
    checksum: rusqlite::types::ValueRef<'_>,
) -> rusqlite::Result<Option<T>> {
    let matches = |expected| crate::io::digest_matches(checkpoint_digest(id, seq, bytes), expected);
    if seq != head.checkpoint_seq || !matches(checksum.as_str()?) {
        return Ok(None);
    }
    Ok(serde_json::from_slice(bytes).ok())
}

fn bounded_json(fold: &Fold) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    // A fold that cannot possibly fit still goes through the same serializer
    // and limit. Preserve prior field errors without buffering doomed bytes.
    // A shorter future encoding can still fall through and store its real bytes.
    if fold.history_json_exceeds_limit(FOLD_LIMIT) && !write_bounded_fold(std::io::sink(), fold)? {
        return Ok(None);
    }
    Ok(write_bounded_fold(CheckpointBuffer(&mut bytes), fold)?.then_some(bytes))
}

// A large string can set a non-power-of-two capacity just below the
// checkpoint limit. A closing quote must not double that buffer. The
// outer limited_writer has already checked the entire incoming chunk.
struct CheckpointBuffer<'a>(&'a mut Vec<u8>);

impl std::io::Write for CheckpointBuffer<'_> {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        let capacity = self.0.capacity();
        if chunk.len() > capacity - self.0.len() && capacity > FOLD_LIMIT / 2 {
            self.0.reserve_exact(FOLD_LIMIT - self.0.len());
        }
        self.0.write(chunk)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn write_bounded_fold(writer: impl std::io::Write, fold: &Fold) -> Result<bool> {
    let out = crate::io::limited_writer(
        writer,
        FOLD_LIMIT,
        "SQLite writer checkpoint exceeds its byte budget",
    );
    match serde_json::to_writer(out, fold) {
        Ok(()) => Ok(true),
        Err(error) if error.is_io() => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn restore(conn: &Connection, id: SessionId, head: &Head) -> Result<Option<Fold>> {
    let Some(mut fold) = conn
        .query_row(
            "SELECT seq, fold, fold_checksum FROM storage_checkpoint
             WHERE id=1 AND length(fold) BETWEEN 1 AND ?1",
            [FOLD_LIMIT as i64],
            |row| {
                let seq = row.get::<_, i64>(0)? as u64;
                let bytes = payload_bytes(row, 1)?;
                let checksum = row.get_ref(2)?;
                let fold = decode_checkpoint::<Fold>(id, head, seq, bytes, checksum)?;
                Ok(fold.filter(|fold| fold.session_seq == seq))
            },
        )
        .optional()?
        .flatten()
    else {
        return Ok(None);
    };
    let mut query = conn.prepare(
        "SELECT sequence,payload FROM journal WHERE sequence>?1 AND sequence<=?2 ORDER BY sequence",
    )?;
    let mut rows = query.query(params![
        i64::try_from(head.checkpoint_seq)?,
        i64::try_from(head.revision.session_seq)?
    ])?;
    while let Some(row) = rows.next()? {
        fold.apply_replayed(
            id,
            record::decode_for_session(
                id,
                u64::try_from(row.get::<_, i64>(0)?)?,
                payload_bytes(row, 1)?,
            )?
            .into(),
        )?;
    }
    Ok((fold.revision() == head.revision).then_some(fold))
}

pub(super) fn usage(
    conn: &Connection,
    id: SessionId,
    head: &Head,
) -> Result<Option<SessionUsageSnapshot>> {
    if head.revision.session_seq != head.checkpoint_seq {
        return Ok(restore(conn, id, head)?.map(|fold| fold.usage.into_snapshot(id)));
    }
    conn.query_row(
        "SELECT seq, usage, usage_checksum FROM storage_checkpoint
         WHERE id=1 AND length(usage)<=?1",
        [FOLD_LIMIT as i64],
        |row| {
            let bytes = payload_bytes(row, 1)?;
            let checksum = row.get_ref(2)?;
            let seq = row.get::<_, i64>(0)? as u64;
            let usage = decode_checkpoint::<SessionUsageSnapshot>(id, head, seq, bytes, checksum)?;
            Ok(usage.filter(|usage| usage.session_id == id))
        },
    )
    .optional()
    .map(Option::flatten)
    .map_err(Into::into)
}

pub(super) fn stage_display(
    conn: &Connection,
    id: SessionId,
    revision: StorageRevision,
    budget: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<crate::display::DisplayRecords>> {
    let mut stage = crate::display::DisplayWriter::new(budget);
    if stage.is_none() {
        return Ok(None);
    }
    // With a constrained budget keep the normal early write-failure path.
    let mut sole_candidate = revision.session_seq == 1
        && revision.history_revision == 1
        && budget > SESSION_STORAGE_MAX_RECORD_BYTES as u64;
    let mut statement = conn.prepare_cached(
        "SELECT display.seq, journal.payload
         FROM storage_display AS display JOIN journal ON journal.sequence=display.seq
         WHERE display.seq<=?1 ORDER BY display.seq",
    )?;
    let mut rows = statement.query([i64::try_from(revision.session_seq)?])?;
    let mut expected = Some(1_u64);
    let mut next_row = rows.next()?;
    while let Some(row) = next_row {
        ensure!(!cancelled(), "display snapshot capture canceled");
        let bytes = payload_bytes(row, 1)?;
        let record = record::decode_for_session(id, u64::try_from(row.get::<_, i64>(0)?)?, bytes)?;
        ensure!(
            record.entry.kind().is_display_record(),
            "SQLite display index does not match its record"
        );
        let at_end = record.session_seq == revision.session_seq;
        let contiguous = expected == Some(record.session_seq);
        expected = contiguous.then(|| record.session_seq + 1);
        let mut lookahead = None;
        // finish_projection drops a one-record history once the staged
        // page is full. Text alone is a lower bound (no earlier checkpoint
        // to elide). Still drain and validate the query through EOF.
        if sole_candidate
            && at_end
            && let JournalEntry::HistoryMutated(change) = &record.entry
            && crate::snapshot::history_text_at_least(
                &change.messages,
                SESSION_STORAGE_PAGE_BYTE_BUDGET,
            )
        {
            stage = None;
        } else if let Some(writer) = &mut stage {
            if at_end
                && contiguous
                && revision.session_seq > 1
                && revision.history_revision == revision.session_seq
                && writer.can_discard_indexed_append(&record)
            {
                // Only EOF proves this is the final row. On an extra row
                // or a cursor error, preserve the original write precedence.
                let next = rows.next();
                if matches!(next, Ok(None)) {
                    return Ok(None);
                }
                lookahead = Some(next);
            }
            if writer.push_owned(record, at_end).is_err() {
                return Ok(None);
            }
        }
        sole_candidate = false;
        next_row = match lookahead {
            Some(next) => next?,
            None => rows.next()?,
        };
    }
    Ok(stage.and_then(|writer| writer.finish_projection(revision)))
}

pub(super) fn display_tail(
    conn: &Connection,
    id: SessionId,
    end: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<JournalRecord>> {
    // Cap provisional decoding independently of the wider wire frame.
    const BUDGET: usize = 512 * 1024;
    const LIMIT: usize =
        proteus_contracts::contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS;
    let mut stmt = conn.prepare_cached(
        "SELECT display.seq, display.history,
                CASE WHEN length(journal.payload)<=?2 THEN journal.payload END
         FROM storage_display AS display JOIN journal ON journal.sequence=display.seq
         WHERE display.seq<=?1 ORDER BY display.seq DESC LIMIT ?3",
    )?;
    let mut rows = stmt.query(params![i64::try_from(end)?, BUDGET as i64, LIMIT as i64])?;
    let mut remaining = BUDGET;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(!cancelled(), "display tail read canceled");
        let history: bool = row.get(1)?;
        let value = row.get_ref(2)?;
        let bytes = value
            .as_blob_or_null()?
            .filter(|bytes| bytes.len() <= remaining);
        let Some(bytes) = bytes else {
            // A missing mutation could have replaced the conversation.
            if history {
                break;
            }
            continue;
        };
        let record = record::decode_for_session(id, u64::try_from(row.get::<_, i64>(0)?)?, bytes)?;
        let baseline = matches!(&record.entry,
            JournalEntry::HistoryMutated(change) if change.mutation != HistoryMutationKind::Append);
        remaining -= bytes.len();
        records.push(record);
        if baseline {
            break;
        }
    }
    records.reverse();
    Ok(records)
}

pub(super) fn seed(
    conn: &mut Connection,
    id: SessionId,
    fold: &Fold,
    expected: &str,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !is_writer_journal(&tx) {
        return Ok(());
    }
    tx.execute_batch(TABLES)?;
    for (name, body) in INVALIDATORS {
        tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {name}; {body};"))?;
    }
    tx.execute("DELETE FROM storage_display", [])?;
    let mut hash = Sha256::new();
    let mut index = tx.prepare("INSERT INTO storage_display VALUES (?1,?2)")?;
    let seq = fold.session_seq;
    ensure!(
        encoded_rows::max_sequence(&tx)? == seq,
        "SQLite journal advanced after validation"
    );
    let mut query = tx.prepare(
        "SELECT sequence, payload, json_extract(CAST(payload AS TEXT),'$.entry.kind')
         FROM journal ORDER BY sequence",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        hash.update(payload_bytes(row, 1)?);
        let name = row.get_ref(2)?.as_str()?;
        if let Some(history) = stored_kind(name).and_then(display_history_flag) {
            index.execute(params![row.get::<_, i64>(0)?, history])?;
        }
    }
    drop(rows);
    drop(query);
    drop(index);
    ensure!(
        crate::io::lower_hex_matches(&hash.clone().finalize(), expected),
        "SQLite journal changed after validation"
    );
    save_checkpoint(&tx, id, fold)?;
    save_head(&tx, fold.revision(), &hash, 0)?;
    tx.commit()?;
    Ok(())
}

// Decode just the stored discriminator, not the payload. An unknown string
// has no row in the disposable display index, as on older builds.
fn stored_kind(name: &str) -> Option<JournalKind> {
    use serde::de::{self, Deserialize, value::StrDeserializer};
    use std::fmt;

    // The caller only needs Some/None. Do not format an unrecognized stored
    // name (potentially very long) into a heap-allocated error to discard.
    #[derive(Debug)]
    struct Unknown;
    impl fmt::Display for Unknown {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unknown journal kind")
        }
    }
    impl std::error::Error for Unknown {}
    impl de::Error for Unknown {
        fn custom<T: fmt::Display>(_: T) -> Self {
            Self
        }
    }

    JournalKind::deserialize(StrDeserializer::<Unknown>::new(name)).ok()
}

// None omits the row; true marks a history mutation for bounded tail reads.
fn display_history_flag(kind: JournalKind) -> Option<bool> {
    kind.is_display_record()
        .then_some(kind == JournalKind::HistoryMutated)
}

pub(super) fn advance(
    conn: &Connection,
    index: Index,
    record: &JournalRecord,
    bytes: &[u8],
    fold: &Fold,
) -> Result<()> {
    if let Some(history) = display_history_flag(record.entry.kind()) {
        conn.execute(
            "INSERT INTO storage_display VALUES (?1,?2)",
            params![i64::try_from(record.session_seq)?, history],
        )?;
    }
    let mut suffix_bytes = index.suffix_bytes.saturating_add(bytes.len());
    if record.session_seq.saturating_sub(index.head.checkpoint_seq) >= CHECKPOINT_INTERVAL
        || suffix_bytes >= CHECKPOINT_SUFFIX_BYTES
        || matches!(record.entry, JournalEntry::TurnSettled(_))
    {
        save_checkpoint(conn, record.session_id, fold)?;
        suffix_bytes = 0;
    }
    let mut hash = index.hash;
    hash.update(bytes);
    save_head(conn, fold.revision(), &hash, suffix_bytes)
}
