//! The last materialized working set is independent of the archival payloads.
//! Page zero is a signed boundary. Changes to it and the last journal row are
//! committed together. A reader verifies the state and consumes only the suffix.
use super::*;
use ring::hmac;
use std::io::Write;

pub(in crate::sqlite_conversation) const SCHEMA: &str = "CREATE TABLE conversation_working (
    page INTEGER PRIMARY KEY CHECK(page>=0), body BLOB NOT NULL
)";
const PAGE: usize = 64 * 1024;
const META: usize = 8 + 8 + 32 + 32;

fn signed(
    binding: &ConversationBinding,
    base: u64,
    at: CanonicalRevision,
    anchor: &[u8],
    body: &[u8],
) -> digest::Digest {
    let mut hash = binding_digest("conversation-working/v1", binding, Uuid::nil());
    hash.update(anchor);
    finish_row_digest(hash, &[base, at.session_seq, at.history_revision], body)
}

pub(super) fn store(
    tx: &Transaction<'_>,
    binding: &ConversationBinding,
    base: u64,
    at: CanonicalRevision,
    anchor: &digest::Digest,
    key: &hmac::Key,
    body: &[u8],
) -> Result<()> {
    ensure!(
        !body.is_empty() && body.len() <= MAX_BODY,
        "invalid working state size"
    );
    if !tx.table_exists(Some("main"), "conversation_working")? {
        tx.execute_batch(SCHEMA)?;
    }
    let tag = hmac::sign(
        key,
        signed(binding, base, at, anchor.as_ref(), body).as_ref(),
    );
    let mut header = Vec::with_capacity(META);
    header.extend_from_slice(&at.session_seq.to_be_bytes());
    header.extend_from_slice(&at.history_revision.to_be_bytes());
    header.extend_from_slice(anchor.as_ref());
    header.extend_from_slice(tag.as_ref());
    // Reuse unchanged pages, and release the suffix after compaction.
    let mut put = tx.prepare_cached(
        "INSERT INTO conversation_working(page,body) VALUES(?1,?2)
        ON CONFLICT(page) DO UPDATE SET body=excluded.body WHERE body<>excluded.body",
    )?;
    for (page, bytes) in std::iter::once(header.as_slice())
        .chain(body.chunks(PAGE))
        .enumerate()
    {
        put.execute(params![i64::try_from(page)?, bytes])?;
    }
    tx.execute(
        "DELETE FROM conversation_working WHERE page>?1",
        [i64::try_from(body.len().div_ceil(PAGE))?],
    )?;
    Ok(())
}

fn meta(db: &Connection) -> Result<Vec<u8>> {
    Ok(db.query_row(
        "SELECT body FROM conversation_working WHERE page=0 AND length(body)=?1",
        [META as i64],
        |r| r.get(0),
    )?)
}

// Re-check the signed boundary and exact terminal identity under the write lease.
// The typed caller separately compares its file observations across admission.
pub(super) fn witness(
    db: &Connection,
    base: u64,
    head: CanonicalRevision,
) -> Result<digest::Digest> {
    let mut hash = digest::Context::new(&SHA256);
    hash.update(&meta(db)?);
    let seq = i64::try_from(
        head.session_seq
            .checked_sub(base)
            .context("invalid working head")?,
    )?;
    let row: Vec<u8> = db.query_row(
        "SELECT substr(payload,1,?1) FROM journal WHERE sequence=?2",
        params![HEADER as i64, seq],
        |r| r.get(0),
    )?;
    ensure!(row.len() == HEADER, "missing terminal row");
    hash.update(&row);
    Ok(hash.finish())
}

// Copy only the signed working pages. No archive rows are loaded and no
// additional full-sized buffer is required when exporting to a file.
fn copy_body(db: &Connection, limit: usize, mut out: impl Write) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT page,CASE WHEN length(body) BETWEEN 1 AND ?1 THEN body END
         FROM conversation_working WHERE page>0 ORDER BY page",
    )?;
    let mut rows = stmt.query([PAGE as i64])?;
    let mut len = 0;
    while let Some(row) = rows.next()? {
        let page = sqlite_rows::payload_bytes(row, 1)?;
        ensure!(
            len % PAGE == 0
                && row.get::<_, i64>(0)? == i64::try_from(len / PAGE + 1)?
                && len + page.len() <= limit.min(MAX_BODY),
            "invalid working state pages"
        );
        out.write_all(page)?;
        len += page.len();
    }
    ensure!(len > 0, "missing working state pages");
    Ok(())
}

// An indexed last-page lookup sizes a single allocation. This is only a
// hint: copy_body still verifies every page, its order and the byte limit.
fn read_body(db: &Connection, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let budget = limit.min(MAX_BODY);
    if let Ok((page, bytes)) = db.query_row(
        "SELECT page,length(body) FROM conversation_working WHERE page>0 ORDER BY page DESC LIMIT 1",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    ) && (1..=budget.div_ceil(PAGE) as i64).contains(&page)
        && (1..=PAGE as i64).contains(&bytes)
    {
        let hint = (page as usize - 1) * PAGE + bytes as usize;
        if hint <= budget {
            let _ = body.try_reserve_exact(hint);
        }
    }
    copy_body(db, limit, &mut body)?;
    Ok(body)
}

#[cfg(test)]
#[test]
fn working_body_reserves_exact_pages_but_still_rejects_gaps_and_oversize() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();
    db.execute(
        "INSERT INTO conversation_working VALUES(1,zeroblob(?1)),(2,zeroblob(?1)),(3,zeroblob(19))",
        [PAGE as i64],
    )
    .unwrap();
    let size = 2 * PAGE + 19;
    let body = read_body(&db, size).unwrap();
    assert_eq!(body.len(), size);
    assert_eq!(body.capacity(), size);
    assert!(read_body(&db, size - 1).is_err());
    db.execute("DELETE FROM conversation_working WHERE page=2", [])
        .unwrap();
    assert!(read_body(&db, size).is_err());
}

// The external file is disposable once authenticated. Pin the actual anchor
// and every subsequent logical receipt instead of depending on SQLite page 0.
pub(super) fn recovery_witness(
    db: &Connection,
    binding: &ConversationBinding,
    base: u64,
    at: CanonicalRevision,
    head: CanonicalRevision,
    mut apply: impl FnMut(CanonicalRecord<'_>) -> Result<()>,
) -> Result<digest::Digest> {
    let mut hash = digest::Context::new(&SHA256);
    let ordinal = i64::try_from(at.session_seq - base)?;
    read_one(db, binding, base, head, Lookup::Sequence(ordinal), |row| {
        ensure!(row.receipt.current == at, "changed recovery boundary");
        hash.update(row.receipt.record_sha256.as_bytes());
        Ok(())
    })?
    .context("missing recovery boundary")?;
    visit_rows(db, binding, base, at, head, |row| {
        hash.update(row.receipt.record_sha256.as_bytes());
        apply(row)
    })?;
    Ok(hash.finish())
}

impl CanonicalWriter {
    /// Stream the existing signed boundary to a private temporary file.
    /// The first eight bytes are a big-endian sequence hint only. A consumer
    /// must authenticate the entire file before trusting any of its contents.
    pub fn copy_working_state(&self, limit: usize, mut out: impl Write) -> Result<()> {
        let tx = self.inner.db.unchecked_transaction()?;
        ensure!(
            data_version(&tx)? == self.data_version,
            "changed working source"
        );
        let budget = limit
            .checked_sub(META)
            .context("recovery limit below header")?;
        out.write_all(&meta(&tx)?)?;
        copy_body(&tx, budget, out)
    }

    /// Install a previously verified projection without appending a synthetic
    /// event. The writer lease and the transaction must still see its exact tip.
    pub fn materialize_working_state(
        &mut self,
        at: CanonicalRevision,
        key: &hmac::Key,
        body: &[u8],
    ) -> Result<()> {
        let binding = &self.inner.binding;
        let base = self.base_session_seq;
        let tx = self
            .inner
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            at.session_seq > base
                && data_version(&tx)? == self.data_version
                && read_state(&tx, binding, base)? == at,
            "Conversation changed before materialization"
        );
        let ordinal = i64::try_from(at.session_seq - base)?;
        let anchor = read_one(&tx, binding, base, at, Lookup::Sequence(ordinal), |row| {
            let append = CanonicalAppend {
                record_id: row.receipt.record_id,
                previous: row.receipt.previous,
                current: row.receipt.current,
                body: row.body,
            };
            Ok(append.digest(binding, base))
        })?
        .context("missing working boundary")?;
        store(&tx, binding, base, at, &anchor, key, body)?;
        tx.commit()?;
        Ok(())
    }
}

impl CanonicalSnapshot {
    /// Scheduling hint only. Admission always authenticates the actual state.
    pub fn has_working_state(&self) -> bool {
        self.db
            .table_exists(Some("main"), "conversation_working")
            .unwrap_or(false)
    }

    /// A working projection is suitable for execution, never a full archive audit.
    /// The callback must validate each subsequent typed row against its predecessor.
    pub fn working_state<T>(
        &self,
        key: &hmac::Key,
        limit: usize,
        decode: impl FnOnce(CanonicalRevision, &[u8]) -> Result<T>,
        apply: impl FnMut(&mut T, CanonicalRecord<'_>) -> Result<()>,
    ) -> Result<(T, VerifiedTail)> {
        self.restore_working_state(key, limit, None, decode, apply)
    }

    /// Accept a detached copy only with the same signature, binding, anchor
    /// and typed suffix checks as the SQLite working projection.
    pub fn restore_working_state<T>(
        &self,
        key: &hmac::Key,
        limit: usize,
        backup: Option<Vec<u8>>,
        decode: impl FnOnce(CanonicalRevision, &[u8]) -> Result<T>,
        mut apply: impl FnMut(&mut T, CanonicalRecord<'_>) -> Result<()>,
    ) -> Result<(T, VerifiedTail)> {
        let detached = backup.is_some();
        let (at, mut state) = {
            let stored_header;
            let stored_body;
            let (header, bytes) = if let Some(copy) = backup.as_deref() {
                copy.split_at_checked(META)
                    .context("missing recovery header")?
            } else {
                stored_header = meta(&self.db)?;
                stored_body = read_body(&self.db, limit)?;
                (stored_header.as_slice(), stored_body.as_slice())
            };
            ensure!(
                !bytes.is_empty() && bytes.len() <= limit.min(MAX_BODY),
                "invalid working size"
            );
            let at = CanonicalRevision {
                session_seq: u64::from_be_bytes(header[..8].try_into()?),
                history_revision: u64::from_be_bytes(header[8..16].try_into()?),
            };
            self.ordinal(at.session_seq)?;
            ensure!(
                at.history_revision <= self.head.history_revision,
                "future working state"
            );
            let hash = signed(
                &self.binding,
                self.base_session_seq,
                at,
                &header[16..48],
                bytes,
            );
            hmac::verify(key, hash.as_ref(), &header[48..])
                .map_err(|_| anyhow::anyhow!("invalid working state signature"))?;
            self.read(at.session_seq, |row| {
                ensure!(
                    row.receipt.current == at
                        && crate::digest_hex::lower_hex_matches(
                            &header[16..48],
                            &row.receipt.record_sha256
                        ),
                    "working boundary mismatch"
                );
                Ok(())
            })?;
            (at, decode(at, bytes)?)
        };
        drop(backup);
        let visit = |row: CanonicalRecord<'_>| apply(&mut state, row);
        let base = self.base_session_seq;
        let (source, digest) = if detached {
            let digest = recovery_witness(&self.db, &self.binding, base, at, self.head, visit)?;
            (TailSource::Recovery(at), digest)
        } else {
            visit_rows(&self.db, &self.binding, base, at, self.head, visit)?;
            (TailSource::Working, witness(&self.db, base, self.head)?)
        };
        let proof = VerifiedTail {
            binding: self.binding.clone(),
            base: self.base_session_seq,
            head: self.head,
            digest,
            source,
        };
        Ok((state, proof))
    }
}
