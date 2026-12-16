//! The last materialized working set is independent of the archival payloads.
//! Page zero is a signed boundary. Changes to it and the last journal row are
//! committed together. A reader verifies the state and consumes only the suffix.
use super::*;
use ring::hmac;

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

impl CanonicalWriter {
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
        mut apply: impl FnMut(&mut T, CanonicalRecord<'_>) -> Result<()>,
    ) -> Result<(T, VerifiedTail)> {
        let header = meta(&self.db)?;
        let at = CanonicalRevision {
            session_seq: u64::from_be_bytes(header[..8].try_into()?),
            history_revision: u64::from_be_bytes(header[8..16].try_into()?),
        };
        self.ordinal(at.session_seq)?;
        ensure!(
            at.history_revision <= self.head.history_revision,
            "future working state"
        );
        let mut state = {
            let mut bytes = Vec::new();
            let mut stmt = self.db.prepare(
                "SELECT page,CASE WHEN length(body) BETWEEN 1 AND ?1 THEN body END
                 FROM conversation_working WHERE page>0 ORDER BY page",
            )?;
            let mut rows = stmt.query([PAGE as i64])?;
            while let Some(row) = rows.next()? {
                let page = sqlite_rows::payload_bytes(row, 1)?;
                ensure!(
                    bytes.len() % PAGE == 0
                        && row.get::<_, i64>(0)? == i64::try_from(bytes.len() / PAGE + 1)?
                        && bytes.len() + page.len() <= limit.min(MAX_BODY),
                    "invalid working state pages"
                );
                bytes.extend_from_slice(page);
            }
            let hash = signed(
                &self.binding,
                self.base_session_seq,
                at,
                &header[16..48],
                &bytes,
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
            decode(at, &bytes)?
        };
        visit_rows(
            &self.db,
            &self.binding,
            self.base_session_seq,
            at,
            self.head,
            |row| apply(&mut state, row),
        )?;
        let proof = VerifiedTail {
            binding: self.binding.clone(),
            base: self.base_session_seq,
            head: self.head,
            digest: witness(&self.db, self.base_session_seq, self.head)?,
            working: true,
        };
        Ok((state, proof))
    }
}
