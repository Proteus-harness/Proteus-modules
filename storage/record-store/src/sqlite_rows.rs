//! Physical ordered SQLite rows. Adapters own identity and payload validation.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, Rows, Transaction, params};
use std::path::Path;

// Both creation paths must normalize to the exact schema recognized below.
macro_rules! journal_ddl {
    ($modifier:literal, $end:literal) => {
        concat!(
            "CREATE TABLE ",
            $modifier,
            "journal (
                sequence INTEGER PRIMARY KEY CHECK(sequence>0), record_id TEXT UNIQUE NOT NULL, payload BLOB NOT NULL
            )",
            $end
        )
    };
}

/// Exact physical schema of the built-in journal writer (SQLite drops IF NOT EXISTS).
pub const WRITER_JOURNAL_SCHEMA: &str = journal_ddl!("", "");

/// Physical journal creation during stock recovery. Existing tables are kept.
pub const WRITER_JOURNAL_SCHEMA_IF_ABSENT: &str = journal_ddl!("IF NOT EXISTS ", ";");

/// Whether unqualified reads see the exact built-in journal table. A failed probe is not proof.
pub fn is_writer_journal(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                       WHERE type='table' AND name='journal' AND rootpage>0 AND sql=?1)
             AND NOT EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE name='journal')",
        [WRITER_JOURNAL_SCHEMA],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Columns and range supported by the two ordered physical scans.
#[derive(Clone, Copy)]
pub enum PrefixRows {
    /// sequence, payload; retain only the caller-selected prefix.
    PayloadThroughHead,
    /// sequence, record_id, payload; inspect all rows even after a match.
    AllWithKey,
}

#[derive(PartialEq, Eq, Debug)]
pub enum PrefixStatus {
    Complete,
    InvalidSequence,
    Incomplete,
}

/// Visit an exact contiguous prefix under the caller's existing transaction.
/// The callback may accumulate a provisional fold; use it only on Complete.
/// Metadata, payload interpretation, and error policy belong to the caller.
pub fn visit_strict_prefix(
    conn: &Connection,
    head: u64,
    projection: PrefixRows,
    visit: impl FnMut(u64, &rusqlite::Row<'_>) -> Result<()>,
) -> Result<PrefixStatus> {
    ensure!(
        !conn.is_autocommit(),
        "SQLite ordered prefix requires a transaction"
    );
    let mut stmt = conn.prepare(match projection {
        PrefixRows::PayloadThroughHead => {
            "SELECT sequence,payload FROM journal WHERE sequence<=?1 ORDER BY sequence"
        }
        PrefixRows::AllWithKey => {
            "SELECT sequence,record_id,payload FROM journal ORDER BY sequence"
        }
    })?;
    let rows = match projection {
        PrefixRows::PayloadThroughHead => stmt.query([i64::try_from(head)?])?,
        PrefixRows::AllWithKey => stmt.query([])?,
    };
    visit_ordered(rows, 0, head, visit)
}

fn visit_ordered(
    mut rows: Rows<'_>,
    mut seen: u64,
    head: u64,
    mut visit: impl FnMut(u64, &rusqlite::Row<'_>) -> Result<()>,
) -> Result<PrefixStatus> {
    while let Some(row) = rows.next()? {
        let sequence = u64::try_from(row.get::<_, i64>(0)?)?;
        if seen.checked_add(1) != Some(sequence) || sequence > head {
            return Ok(PrefixStatus::InvalidSequence);
        }
        visit(sequence, row)?;
        seen = sequence;
    }
    Ok(if seen == head {
        PrefixStatus::Complete
    } else {
        PrefixStatus::Incomplete
    })
}

/// Borrow the literal stored BLOB without extending the lifetime of the row.
pub fn payload_bytes<'r>(row: &'r rusqlite::Row<'_>, column: usize) -> rusqlite::Result<&'r [u8]> {
    let value = row.get_ref(column)?;
    value.as_blob().map_err(|_| {
        rusqlite::Error::InvalidColumnType(column, "payload".into(), value.data_type())
    })
}

pub fn open_pinned(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute_batch("BEGIN DEFERRED;")?;
    Ok(conn)
}

/// The staged-base and Conversation tail readers share this opening policy.
#[cfg(all(unix, feature = "object-io"))]
pub(super) fn open_untrusted_pinned(path: &Path) -> Result<Connection> {
    let db = open_pinned(path)?;
    db.execute_batch("PRAGMA trusted_schema=OFF;")?;
    Ok(db)
}

pub fn configure_writer(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
    )?;
    Ok(())
}

#[cfg(all(unix, feature = "object-io"))]
pub(super) fn reserve_fresh(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

pub fn max_sequence(conn: &Connection) -> Result<u64> {
    Ok(u64::try_from(conn.query_row(
        "SELECT coalesce(max(sequence),0) FROM journal",
        [],
        |r| r.get::<_, i64>(0),
    )?)?)
}

/// Bind stored metadata to the real head under the existing transaction.
pub fn verify_committed_head(conn: &Connection, declared: u64, limit: u64) -> Result<u64> {
    ensure!(
        !conn.is_autocommit(),
        "SQLite ordered prefix requires a transaction"
    );
    ensure!(
        max_sequence(conn)? == declared,
        "RecordStore committed head differs from journal"
    );
    ensure!(
        declared <= limit,
        "RecordStore log exceeds admitted row limit"
    );
    Ok(declared)
}

/// Exclusive owner of a keyed read cursor. Neither the transaction nor its
/// progress can be supplied by the caller after opening the readonly view.
pub struct PinnedKeyedPrefix {
    db: Connection,
    head: u64,
    seen: u64,
}

/// Produced only after covering the pinned sequence range in its read transaction.
pub struct VerifiedSqliteHead(u64);

impl VerifiedSqliteHead {
    pub fn sequence(self) -> u64 {
        self.0
    }
}

impl PinnedKeyedPrefix {
    pub fn open(
        path: &Path,
        limit: u64,
        read_declared_head: impl FnOnce(&Connection) -> Result<u64>,
    ) -> Result<Self> {
        let db = open_pinned(path)?;
        // BEGIN DEFERRED is not itself a snapshot. Identity and max pin
        // this SQLite view before any page is read.
        let declared = read_declared_head(&db)?;
        let head = verify_committed_head(&db, declared, limit)?;
        Ok(Self { db, head, seen: 0 })
    }

    pub fn position(&self) -> (u64, u64) {
        (self.head, self.seen)
    }

    pub fn page(
        mut self,
        limit: u64,
        visit: impl FnMut(u64, &rusqlite::Row<'_>) -> Result<()>,
    ) -> Result<Self> {
        let page_len = limit.min(self.head - self.seen);
        if page_len != 0 {
            let target = self.seen + page_len;
            // The first page must also notice any invalid non-positive row.
            let mut stmt = self.db.prepare(if self.seen == 0 {
                "SELECT sequence,record_id,payload FROM journal ORDER BY sequence LIMIT ?1"
            } else {
                "SELECT sequence,record_id,payload FROM journal WHERE sequence>?2 ORDER BY sequence LIMIT ?1"
            })?;
            let rows = if self.seen == 0 {
                stmt.query([i64::try_from(page_len)?])?
            } else {
                stmt.query(params![i64::try_from(page_len)?, i64::try_from(self.seen)?])?
            };
            match visit_ordered(rows, self.seen, target, visit)? {
                PrefixStatus::Complete => self.seen = target,
                PrefixStatus::InvalidSequence => anyhow::bail!("RecordStore sequence is invalid"),
                PrefixStatus::Incomplete => anyhow::bail!("incomplete RecordStore prefix"),
            }
        }
        Ok(self)
    }

    pub fn finish(self) -> Result<VerifiedSqliteHead> {
        ensure!(self.seen == self.head, "incomplete RecordStore prefix");
        Ok(VerifiedSqliteHead(self.head))
    }
}

const INSERT_ROW: &str = "INSERT INTO journal(sequence,record_id,payload) VALUES(?1,?2,?3)";

/// Only a newly created journal can use SQLite's generated rowid as the
/// next physical ordinal. Keep that fast path tied to the creating transaction.
#[cfg(all(unix, feature = "object-io"))]
pub(super) fn create_stage_journal<'a>(
    tx: &'a Transaction<'_>,
) -> Result<impl Fn(u64, &str, &[u8]) -> Result<()> + Copy + 'a> {
    tx.execute_batch(WRITER_JOURNAL_SCHEMA)?;
    Ok(move |sequence: u64, key: &str, body: &[u8]| {
        let row = params![rusqlite::types::Null, key, body];
        let ordinal = tx.prepare_cached(INSERT_ROW)?.insert(row)?;
        let expected = i64::try_from(sequence)?;
        ensure!(ordinal == expected, "SQLite append sequence conflict");
        Ok(())
    })
}

/// Check and insert in the same write transaction, without interpreting the
/// BLOB or committing. The caller admits the identity and owns commit/rollback.
pub fn insert_next(
    tx: &Transaction<'_>,
    sequence: u64,
    record_id: &str,
    payload: &[u8],
) -> Result<()> {
    let actual = max_sequence(tx)?;
    ensure!(sequence == actual + 1, "SQLite append sequence conflict");
    tx.execute(
        INSERT_ROW,
        params![i64::try_from(sequence)?, record_id, payload],
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn writer_schema_requires_exact_main_table_without_temp_shadow() {
    let db = Connection::open_in_memory().unwrap();
    assert!(!is_writer_journal(&db));
    db.execute_batch(WRITER_JOURNAL_SCHEMA).unwrap();
    assert!(is_writer_journal(&db));
    db.execute_batch("CREATE TEMP VIEW journal AS SELECT * FROM main.journal")
        .unwrap();
    assert!(!is_writer_journal(&db));
    db.execute_batch("DROP VIEW temp.journal").unwrap();
    assert!(is_writer_journal(&db));
    db.execute_batch("ALTER TABLE journal RENAME TO old_journal;
        CREATE TABLE journal(sequence INTEGER PRIMARY KEY, record_id TEXT UNIQUE NOT NULL, payload BLOB NOT NULL)")
        .unwrap();
    assert!(!is_writer_journal(&db));
}

#[cfg(test)]
#[test]
fn strict_prefix_preserves_columns_and_distinguishes_incomplete_or_invalid_order() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(WRITER_JOURNAL_SCHEMA).unwrap();
    assert!(visit_strict_prefix(&conn, 0, PrefixRows::PayloadThroughHead, |_, _| Ok(())).is_err());
    let tx = conn.transaction().unwrap();
    insert_next(&tx, 1, "first", b"one").unwrap();
    insert_next(&tx, 2, "second", b"two").unwrap();

    let mut bounded = Vec::new();
    assert_eq!(
        visit_strict_prefix(&tx, 1, PrefixRows::PayloadThroughHead, |seq, row| {
            bounded.push((seq, payload_bytes(row, 1)?.to_vec()));
            assert!(matches!(
                row.get_ref(2),
                Err(rusqlite::Error::InvalidColumnIndex(2))
            ));
            Ok(())
        })
        .unwrap(),
        PrefixStatus::Complete
    );
    assert_eq!(bounded, vec![(1, b"one".to_vec())]);

    let mut all = Vec::new();
    assert_eq!(
        visit_strict_prefix(&tx, 2, PrefixRows::AllWithKey, |seq, row| {
            all.push((
                seq,
                row.get::<_, String>(1)?,
                payload_bytes(row, 2)?.to_vec(),
            ));
            Ok(())
        })
        .unwrap(),
        PrefixStatus::Complete
    );
    assert_eq!(
        all,
        vec![
            (1, "first".to_owned(), b"one".to_vec()),
            (2, "second".to_owned(), b"two".to_vec()),
        ]
    );
    assert_eq!(
        visit_strict_prefix(&tx, 1, PrefixRows::AllWithKey, |_, _| Ok(())).unwrap(),
        PrefixStatus::InvalidSequence
    );
    for projection in [PrefixRows::PayloadThroughHead, PrefixRows::AllWithKey] {
        assert_eq!(
            visit_strict_prefix(&tx, 3, projection, |_, _| Ok(())).unwrap(),
            PrefixStatus::Incomplete
        );
    }

    tx.execute("DELETE FROM journal WHERE sequence=1", [])
        .unwrap();
    for projection in [PrefixRows::PayloadThroughHead, PrefixRows::AllWithKey] {
        assert_eq!(
            visit_strict_prefix(&tx, 2, projection, |_, _| panic!("visited past gap")).unwrap(),
            PrefixStatus::InvalidSequence
        );
    }
}
