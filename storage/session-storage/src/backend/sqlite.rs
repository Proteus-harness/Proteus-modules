//! SQLite is the canonical journal here, not a cache of JSONL.
use super::*;
use ::record_store::sqlite_rows::{
    self as encoded_rows, PrefixRows, PrefixStatus, is_writer_journal, payload_bytes,
};
use anyhow::{Context, ensure};
use ring::digest::{Context as HashContext, SHA256};
use rusqlite::{Connection, params};
mod record;
#[cfg(test)]
mod record_store_proof;

#[derive(Default)]
pub(crate) struct Sqlite {
    writer: Option<Connection>,
}

fn open_read(dir: &Path) -> Result<Option<Connection>> {
    ensure!(
        !dir.join(JSONL_JOURNAL_FILE).try_exists()?,
        "session contains a JSONL journal; select its storage implementation or explicitly migrate it"
    );
    let path = dir.join(SQLITE_JOURNAL_FILE);
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(encoded_rows::open_pinned(&path)?))
}

fn validate_identity(conn: &Connection, expected: &str) -> Result<()> {
    let (schema, session): (u32, String) = conn.query_row(
        "SELECT schema_version, session_id FROM journal_identity WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ensure!(
        schema == JOURNAL_SCHEMA_VERSION && session == expected,
        "SQLite journal identity/schema mismatch"
    );
    Ok(())
}

fn open_source(dir: &Path, id: SessionId) -> Result<(Option<Connection>, u64)> {
    let conn = open_read(dir)?;
    let end = if let Some(conn) = &conn {
        validate_identity(
            conn,
            id.hyphenated()
                .encode_lower(&mut uuid::Uuid::encode_buffer()),
        )?;
        encoded_rows::max_sequence(conn)?
    } else {
        0
    };
    Ok((conn, end))
}

fn snapshot_source(
    conn: Option<Connection>,
    id: SessionId,
    mut end: u64,
    hint: Option<&PrefixHint>,
) -> Result<SqliteSnapshot> {
    let mut hash = HashContext::new(&SHA256);
    if let Some(conn) = &conn {
        if let Some(hint) = hint {
            ensure!(
                end >= hint.extent,
                "SQLite journal shortened below cached prefix"
            );
            end = hint.extent;
        } else {
            let mut stmt =
                conn.prepare("SELECT payload FROM journal WHERE sequence<=?1 ORDER BY sequence")?;
            let mut rows = stmt.query([i64::try_from(end)?])?;
            while let Some(row) = rows.next()? {
                let bytes = payload_bytes(row, 0)?;
                crate::diagnostics::fingerprint(bytes.len());
                hash.update(bytes);
            }
        }
    }
    let fingerprint = if let Some(hint) = hint {
        hint.fingerprint.clone()
    } else {
        crate::io::digest_hex(hash.finish())
    };
    Ok(SqliteSnapshot {
        conn,
        end,
        after: 0,
        id,
        fingerprint,
        current_hash: HashContext::new(&SHA256),
    })
}

impl Sqlite {
    pub(crate) fn replay_snapshot_owned<T>(
        dir: &Path,
        id: SessionId,
        cut: Option<u64>,
        initialize: impl Fn() -> T,
        apply: impl Fn(&mut T, JournalRecord, Option<String>) -> Result<()>,
    ) -> Result<(Box<dyn RecordSnapshot>, T)> {
        let (conn, end) = open_source(dir, id)?;
        if let Some(tx) = &conn
            && end > 0
            && !tx.is_autocommit()
            && is_writer_journal(tx)
        {
            let mut folded = initialize();
            // Use the complete stock fingerprint range. Any failure discards
            // this attempt and lets the legacy path preserve error precedence.
            let scanned = scan_display_rows(
                tx,
                end,
                cut,
                true,
                |sequence, bytes| record::decode_for_session(id, sequence, bytes),
                |record, boundary| apply(&mut folded, record, boundary),
            );
            if let Ok((hash, after)) = scanned {
                let fingerprint = crate::io::digest_hex(hash.clone().finish());
                return Ok((
                    Box::new(SqliteSnapshot {
                        conn,
                        end,
                        id,
                        after,
                        fingerprint,
                        current_hash: hash,
                    }),
                    folded,
                ));
            }
        }

        let mut source = snapshot_source(conn, id, end, None)?;
        let mut folded = initialize();
        if !source.try_visit_rows(cut, &mut |record, boundary| {
            apply(&mut folded, record, boundary)
        })? {
            while let Some(record) = source.next()? {
                let boundary =
                    (cut == Some(record.session_seq)).then(|| source.consumed_fingerprint());
                apply(&mut folded, record, boundary)?;
            }
        }
        Ok((Box::new(source), folded))
    }

    /// Cold catalog only. Hand back proof after every ordered row has passed
    /// the visitor and EOF is reached, without exposing an unverified snapshot.
    pub(crate) fn replay_catalog<T: Default>(
        dir: &Path,
        id: SessionId,
        apply: impl Fn(&mut T, JournalRecord) -> Result<()>,
    ) -> Result<(T, PrefixHint)> {
        let (conn, end) = open_source(dir, id)?;
        if let Some(replayed) = replay_catalog_rows(conn.as_ref(), id, end, &apply)? {
            return Ok(replayed);
        }

        // Unexpected ordering falls back on the same pinned transaction.
        // Start a new fold: no partial result can escape the cursor path.
        let mut source = snapshot_source(conn, id, end, None)?;
        let mut folded = T::default();
        while let Some(record) = source.next()? {
            apply(&mut folded, record)?;
        }
        Ok((
            folded,
            PrefixHint {
                extent: source.end,
                fingerprint: source.fingerprint,
            },
        ))
    }
}

fn replay_catalog_rows<T: Default>(
    conn: Option<&Connection>,
    id: SessionId,
    end: u64,
    apply: impl Fn(&mut T, JournalRecord) -> Result<()>,
) -> Result<Option<(T, PrefixHint)>> {
    let mut folded = T::default();
    let mut hash = HashContext::new(&SHA256);
    if let Some(conn) = conn {
        let ordinary_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                           WHERE type='table' AND name='journal' AND rootpage>0)",
            [],
            |row| row.get(0),
        )?;
        if !ordinary_table {
            return Ok(None);
        }
        let mut stmt = conn
            .prepare("SELECT sequence,payload FROM journal WHERE sequence<=?1 ORDER BY sequence")?;
        let mut rows = stmt.query([i64::try_from(end)?])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            seen += 1;
            // The legacy seek cursor visits positive, distinct sequences.
            // Do not assume an arbitrary existing table enforces the writer DDL.
            let sequence = match row.get::<_, i64>(0) {
                Ok(sequence) if u64::try_from(sequence) == Ok(seen) => seen,
                Ok(_) | Err(rusqlite::Error::InvalidColumnType(..)) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let bytes = payload_bytes(row, 1)?;
            hash.update(bytes);
            apply(
                &mut folded,
                record::decode_for_session(id, sequence, bytes)?,
            )?;
        }
        if seen != end {
            return Ok(None);
        }
    }
    Ok(Some((
        folded,
        PrefixHint {
            extent: end,
            fingerprint: crate::io::digest_hex(hash.finish()),
        },
    )))
}

impl JournalBackend for Sqlite {
    fn snapshot(&mut self, dir: &Path, id: SessionId) -> Result<Box<dyn RecordSnapshot>> {
        let (conn, end) = open_source(dir, id)?;
        Ok(Box::new(snapshot_source(conn, id, end, None)?))
    }
    fn snapshot_warm(
        &mut self,
        dir: &Path,
        id: SessionId,
        hint: &PrefixHint,
    ) -> Result<Box<dyn RecordSnapshot>> {
        let (conn, end) = open_source(dir, id)?;
        Ok(Box::new(snapshot_source(conn, id, end, Some(hint))?))
    }
    fn recover(&mut self, dir: &Path, id: SessionId) -> Result<()> {
        ensure!(
            !dir.join(JSONL_JOURNAL_FILE).try_exists()?,
            "session contains a JSONL journal; storage implementations cannot silently replace it"
        );
        if self.writer.is_none() {
            let conn = Connection::open(dir.join(SQLITE_JOURNAL_FILE))?;
            encoded_rows::configure_writer(&conn)?;
            conn.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS journal_identity (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1), schema_version INTEGER NOT NULL, session_id TEXT NOT NULL
            ); {}",
                encoded_rows::WRITER_JOURNAL_SCHEMA_IF_ABSENT,
            ))?;
            let mut session_buf = uuid::Uuid::encode_buffer();
            let session_id: &str = id.hyphenated().encode_lower(&mut session_buf);
            conn.execute("INSERT OR IGNORE INTO journal_identity(singleton,schema_version,session_id) VALUES(1,?1,?2)",
                params![JOURNAL_SCHEMA_VERSION, session_id])?;
            validate_identity(&conn, session_id)?;
            self.writer = Some(conn);
        }
        let conn = self.writer.as_ref().expect("writer opened");
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(
            check == "ok",
            "SQLite journal integrity check failed: {check}"
        );
        Ok(())
    }
    fn append(&mut self, _dir: &Path, record: &JournalRecord) -> Result<Append> {
        let conn = self
            .writer
            .as_mut()
            .context("SQLite writer must recover before append")?;
        let payload = record::encode(record)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Reuse the same canonical SQLite TEXT spelling for insert and check.
        let mut session_buf = uuid::Uuid::encode_buffer();
        let session_id: &str = record
            .session_id
            .hyphenated()
            .encode_lower(&mut session_buf);
        tx.execute("INSERT OR IGNORE INTO journal_identity(singleton,schema_version,session_id) VALUES(1,?1,?2)",
            params![JOURNAL_SCHEMA_VERSION, session_id])?;
        validate_identity(&tx, session_id)?;
        let mut record_buf = uuid::Uuid::encode_buffer();
        let record_id: &str = record.record_id.hyphenated().encode_lower(&mut record_buf);
        encoded_rows::insert_next(&tx, record.session_seq, record_id, &payload)?;
        tx.commit()?;
        Ok(Append {
            extent: record.session_seq,
            bytes: payload,
            blobs: Vec::new(),
        })
    }
}

struct SqliteSnapshot {
    conn: Option<Connection>,
    end: u64,
    after: u64,
    id: SessionId,
    fingerprint: String,
    current_hash: HashContext,
}
impl SqliteSnapshot {
    // The public fingerprint stays lowercase hexadecimal. Compare the final
    // digest directly when the caller does not need another string.
    fn verify_consumed_fingerprint(&self) -> Result<()> {
        ensure!(
            crate::io::digest_matches(self.current_hash.clone().finish(), &self.fingerprint),
            "SQLite snapshot prefix changed"
        );
        Ok(())
    }
}

impl RecordSnapshot for SqliteSnapshot {
    fn page_cursor(&self) -> super::PageCursor {
        super::PageCursor {
            position: self.after,
            hash: self.current_hash.clone(),
        }
    }
    fn restore_page_cursor(&mut self, cursor: super::PageCursor) -> Result<()> {
        self.after = cursor.position;
        self.current_hash = cursor.hash;
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.after = 0;
        self.current_hash = HashContext::new(&SHA256);
        Ok(())
    }
    fn next(&mut self) -> Result<Option<JournalRecord>> {
        let Some(conn) = &self.conn else {
            return Ok(None);
        };
        let mut stmt = conn.prepare_cached(
            "SELECT sequence,payload FROM journal WHERE sequence>?1 AND sequence<=?2 ORDER BY sequence LIMIT 1",
        )?;
        let mut rows = stmt.query(params![
            i64::try_from(self.after)?,
            i64::try_from(self.end)?
        ])?;
        let Some(row) = rows.next()? else {
            self.verify_consumed_fingerprint()?;
            return Ok(None);
        };
        let sequence: i64 = row.get(0)?;
        let bytes = payload_bytes(row, 1)?;
        self.current_hash.update(bytes);
        let sequence = u64::try_from(sequence)?;
        let record = record::decode_for_session(self.id, sequence, bytes)?;
        self.after = sequence;
        Ok(Some(record))
    }
    fn try_visit_rows(
        &mut self,
        cut: Option<u64>,
        visit: &mut SequentialRowVisitor<'_>,
    ) -> Result<bool> {
        let Some(conn) = &self.conn else {
            return Ok(false);
        };
        if conn.is_autocommit() || self.after != 0 || !is_writer_journal(conn) {
            return Ok(false);
        }

        let id = self.id;
        let (hash, after) = scan_display_rows(
            conn,
            self.end,
            cut,
            false,
            |sequence, bytes| record::decode_for_session(id, sequence, bytes),
            visit,
        )?;
        self.current_hash = hash;
        self.after = after;
        self.verify_consumed_fingerprint()?;
        Ok(true)
    }
    fn consumed_fingerprint(&self) -> String {
        crate::io::digest_hex(self.current_hash.clone().finish())
    }
    fn confirm_verified_data(&self) -> Result<bool> {
        // The open read transaction pins both the payloads and their order.
        Ok(true)
    }
    fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    fn read_hash(&self) -> HashContext {
        self.current_hash.clone()
    }
    fn extent(&self) -> u64 {
        self.end
    }
    fn prefix_fingerprint(&mut self, sequence: u64) -> Result<Option<String>> {
        if sequence > self.end {
            return Ok(None);
        }
        let mut hash = HashContext::new(&SHA256);
        if let Some(conn) = &self.conn {
            let mut stmt =
                conn.prepare("SELECT payload FROM journal WHERE sequence<=?1 ORDER BY sequence")?;
            let mut rows = stmt.query([i64::try_from(sequence)?])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                hash.update(payload_bytes(row, 0)?);
                count += 1;
            }
            ensure!(
                count == sequence,
                "SQLite journal prefix has a sequence gap"
            );
        }
        Ok(Some(crate::io::digest_hex(hash.finish())))
    }
}

fn scan_display_rows(
    conn: &Connection,
    end: u64,
    cut: Option<u64>,
    full_range: bool,
    decode: impl Fn(u64, &[u8]) -> Result<JournalRecord>,
    mut visit: impl FnMut(JournalRecord, Option<String>) -> Result<()>,
) -> Result<(HashContext, u64)> {
    // Hash the literal BLOB and let the Session codec bind it to the
    // physical sequence, carrying only the requested cut fingerprint.
    let mut hash = HashContext::new(&SHA256);
    let mut apply = |sequence, row: &rusqlite::Row<'_>| {
        let bytes = payload_bytes(row, 1)?;
        hash.update(bytes);
        let record = decode(sequence, bytes)?;
        let boundary =
            (cut == Some(sequence)).then(|| crate::io::digest_hex(hash.clone().finish()));
        visit(record, boundary)
    };
    if full_range {
        ensure!(
            encoded_rows::visit_strict_prefix(conn, end, PrefixRows::PayloadThroughHead, apply)?
                == PrefixStatus::Complete,
            "unexpected SQLite sequence"
        );
        return Ok((hash, end));
    }

    // Preserve the compatibility cursor's bounds and error precedence.
    let mut stmt = conn.prepare(
        "SELECT sequence,payload FROM journal WHERE sequence>0 AND sequence<=?1 ORDER BY sequence",
    )?;
    let mut rows = stmt.query([i64::try_from(end)?])?;
    let mut after = 0_u64;
    while let Some(row) = rows.next()? {
        let sequence = u64::try_from(row.get::<_, i64>(0)?)?;
        apply(sequence, row)?;
        after = sequence;
    }
    Ok((hash, after))
}

#[cfg(test)]
#[test]
fn payload_bytes_matches_owned_blob_reads_and_errors_for_both_projections() {
    let conn = Connection::open_in_memory().unwrap();
    for (columns, index) in [("payload", 0), ("1 AS sequence, payload", 1)] {
        let sql = format!(
            "SELECT {columns} FROM (SELECT x'00ff' AS payload UNION ALL SELECT x'' \
             UNION ALL SELECT 'text' UNION ALL SELECT 1 UNION ALL SELECT 1.5 UNION ALL SELECT NULL)"
        );
        let mut stmt = conn.prepare(&sql).unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            assert_eq!(
                payload_bytes(row, index).map(<[u8]>::to_vec),
                row.get::<_, Vec<u8>>(index)
            );
        }
    }
}
