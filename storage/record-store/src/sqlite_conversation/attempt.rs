//! Durable attempt ownership, distinct from the terminal Conversation head.
use super::*;

pub(super) const OPEN_SCHEMA: &str = "CREATE TABLE conversation_open (
    previous_seq INTEGER PRIMARY KEY CHECK(previous_seq>=0),
    opened_id TEXT NOT NULL UNIQUE, execution_id TEXT NOT NULL UNIQUE,
    terminal_id TEXT NOT NULL UNIQUE,
    previous_rev INTEGER NOT NULL CHECK(previous_rev>=0),
    payload BLOB NOT NULL, fact_count INTEGER NOT NULL CHECK(fact_count>=0),
    fact_bytes INTEGER NOT NULL CHECK(fact_bytes>=0)
)";
pub(super) const FACT_SCHEMA: &str = "CREATE TABLE conversation_fact (
    fact_id TEXT NOT NULL UNIQUE, open_seq INTEGER NOT NULL REFERENCES conversation_open(previous_seq),
    ordinal INTEGER NOT NULL CHECK(ordinal>0), payload BLOB NOT NULL,
    PRIMARY KEY(open_seq,ordinal)
)";
const INVALID_UUID_KEY: &str = "invalid Conversation UUID key";
const MAX_FACTS: u64 = 4_096;
const MAX_FACT_BYTES: u64 = 16 << 20;
const OPEN_COLUMNS: &str =
    "previous_seq,opened_id,execution_id,terminal_id,previous_rev,payload,fact_count,fact_bytes";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptOwner {
    pub opened_id: Uuid,
    pub execution_id: Uuid,
    pub terminal_operation_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptReceipt {
    pub owner: AttemptOwner,
    pub previous: Boundary,
    pub fact_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptStatus {
    Unconfirmed(AttemptReceipt),
    Terminal {
        open: AttemptReceipt,
        receipt: TurnReceipt,
    },
}

/// A strict response for one entire selected owner. Absent is not
/// unconfirmed, stale, corruption or permission to dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedTerminalStatus {
    Absent,
    Unconfirmed(AttemptReceipt),
    Committed {
        open: AttemptReceipt,
        receipt: TurnReceipt,
        body: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenOutcome {
    /// Only this response distinguishes first durable admission. An uncertain
    /// or repeated response never authorizes the caller to dispatch again.
    Opened(AttemptReceipt),
    Existing(AttemptStatus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactReceipt {
    pub owner: AttemptOwner,
    pub fact_id: Uuid,
    pub fact_count: u64,
    pub record_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredFact {
    pub receipt: FactReceipt,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredAttempt {
    pub status: AttemptStatus,
    pub opened_body: Vec<u8>,
    pub facts: Vec<RecoveredFact>,
}

#[derive(Debug)]
struct Opening<'a> {
    receipt: AttemptReceipt,
    body: &'a [u8],
    fact_bytes: u64,
}

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(OPEN_SCHEMA)?;
    db.execute_batch(FACT_SCHEMA)?;
    Ok(())
}

// Validate the attempt schema under the same write reservation as each mutation.
fn begin_write(db: &mut Connection) -> Result<Transaction<'_>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    verify_schema_for(&tx, None)?;
    Ok(tx)
}

impl SqliteConversationWriter {
    /// Read exactly one attempt status on this already leased connection.
    /// A deferred read transaction never advances the writer or retries a write.
    pub fn owned_terminal_status(&mut self, owner: AttemptOwner) -> Result<OwnedTerminalStatus> {
        validate_owner(owner)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        owned_terminal_status(&tx, &self.binding, owner)
    }

    /// A fresh logical turn occupies the current predecessor until a terminal
    /// receipt is committed. An abandoned/uncertain attempt is not overwritten.
    pub fn open_attempt(
        &mut self,
        owner: AttemptOwner,
        expected: Boundary,
        body: &[u8],
    ) -> Result<OpenOutcome> {
        validate_owner(owner)?;
        ensure!(
            expected.sequence < i64::MAX as u64
                && expected.history_revision <= i64::MAX as u64
                && !body.is_empty()
                && body.len() <= MAX_BODY,
            "invalid Conversation admission"
        );
        let tx = begin_write(&mut self.db)?;
        let head = read_head(&tx, &self.binding)?;
        if let Some(old) = with_open(&tx, &self.binding, owner.opened_id, |old| {
            ensure!(
                old.receipt.owner == owner && old.receipt.previous == expected && old.body == body,
                "conflicting Conversation admission retry"
            );
            status(&tx, &self.binding, old.receipt, head, None)
        })? {
            return Ok(OpenOutcome::Existing(old));
        }
        ensure!(head == expected, "stale Conversation admission boundary");
        ensure!(
            !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_open WHERE previous_seq=?1)",
                [i64::try_from(expected.sequence)?],
                |row| row.get::<_, bool>(0),
            )?,
            "Conversation predecessor already has an unconfirmed attempt"
        );
        let [opened, execution, terminal] = &mut [Uuid::encode_buffer(); 3];
        let opened: &str = owner.opened_id.hyphenated().encode_lower(opened);
        let execution: &str = owner.execution_id.hyphenated().encode_lower(execution);
        let terminal: &str = owner
            .terminal_operation_id
            .hyphenated()
            .encode_lower(terminal);
        for key in [opened, execution, terminal] {
            ensure!(
                unused(&tx, key)?,
                "Conversation admission identity already reserved"
            );
        }
        let bytes = pack(&self.binding, owner, head, 0, owner.opened_id, body);
        tx.execute(
            "INSERT INTO conversation_open VALUES (?1,?2,?3,?4,?5,?6,0,0)",
            params![
                i64::try_from(head.sequence)?,
                opened,
                execution,
                terminal,
                i64::try_from(head.history_revision)?,
                bytes
            ],
        )?;
        tx.commit()?;
        Ok(OpenOutcome::Opened(AttemptReceipt {
            owner,
            previous: head,
            fact_count: 0,
        }))
    }

    /// Persist one nonterminal fact belonging to the durable opening. An exact
    /// retry acknowledges existing bytes, not another dispatch.
    pub fn append_attempt_fact(
        &mut self,
        owner: AttemptOwner,
        fact_id: Uuid,
        expected_fact_count: u64,
        body: &[u8],
    ) -> Result<FactReceipt> {
        validate_owner(owner)?;
        ensure!(
            !fact_id.is_nil()
                && expected_fact_count < MAX_FACTS
                && !body.is_empty()
                && body.len() as u64 <= MAX_FACT_BYTES - 32,
            "invalid Conversation fact append"
        );
        let tx = begin_write(&mut self.db)?;
        let head = read_head(&tx, &self.binding)?;
        let (open, fact_bytes) = select_owner(&tx, &self.binding, owner)?;
        let ordinal = expected_fact_count + 1;
        let mut buf = Uuid::encode_buffer();
        let fact_key: &str = fact_id.hyphenated().encode_lower(&mut buf);
        {
            let mut query = tx.prepare(
                "SELECT open_seq,ordinal,payload FROM conversation_fact WHERE fact_id=?1",
            )?;
            let mut rows = query.query([fact_key])?;
            if let Some(row) = rows.next()? {
                const CONFLICT: &str = "conflicting Conversation fact retry";
                ensure!(
                    number(row, 0)? == open.previous.sequence
                        && number(row, 1)? == ordinal
                        && ordinal <= open.fact_count,
                    CONFLICT
                );
                let stored = row.get_ref(2)?.as_blob()?;
                let hash =
                    owned_digest(&self.binding, owner, open.previous, ordinal, fact_id, body);
                ensure!(stored.strip_prefix(hash.as_ref()) == Some(body), CONFLICT);
                return Ok(fact_receipt(owner, fact_id, ordinal, stored));
            }
        }
        ensure!(
            open.previous == head && open.fact_count == expected_fact_count,
            "stale or terminal Conversation fact owner"
        );
        ensure!(
            unused(&tx, fact_key)?,
            "Conversation fact identity already reserved"
        );
        let total = fact_bytes
            .checked_add(32 + body.len() as u64)
            .filter(|&n| n <= MAX_FACT_BYTES)
            .context("Conversation attempt fact byte budget")?;
        let bytes = pack(&self.binding, owner, open.previous, ordinal, fact_id, body);
        tx.execute(
            "INSERT INTO conversation_fact VALUES (?1,?2,?3,?4)",
            params![
                fact_key,
                i64::try_from(head.sequence)?,
                i64::try_from(ordinal)?,
                bytes
            ],
        )?;
        ensure!(
            tx.execute(
                "UPDATE conversation_open SET fact_count=?1,fact_bytes=?2
                 WHERE previous_seq=?3 AND fact_count=?4",
                params![
                    i64::try_from(ordinal)?,
                    i64::try_from(total)?,
                    i64::try_from(head.sequence)?,
                    i64::try_from(expected_fact_count)?
                ],
            )? == 1,
            "Conversation attempt moved during fact write"
        );
        tx.commit()?;
        Ok(fact_receipt(owner, fact_id, ordinal, &bytes))
    }

    /// Only the pre-reserved terminal operation can atomically advance the
    /// Conversation head. Same-ID exact retries return the original receipt.
    pub fn finish_attempt(
        &mut self,
        owner: AttemptOwner,
        expected_fact_count: u64,
        request: TurnAppend<'_>,
    ) -> Result<TurnReceipt> {
        validate_owner(owner)?;
        ensure!(
            request.operation_id == owner.terminal_operation_id,
            "terminal operation must belong to durable Conversation admission"
        );
        let tx = begin_write(&mut self.db)?;
        let (open, fact_bytes) = select_owner(&tx, &self.binding, owner)?;
        ensure!(
            open.previous == request.expected && open.fact_count == expected_fact_count,
            "stale Conversation terminal owner or fact boundary"
        );
        verify_facts(
            &mut tx.prepare(FACTS_BY_OPEN)?,
            &self.binding,
            &open,
            fact_bytes,
            None,
        )?;
        let receipt = commit_terminal(&tx, &self.binding, request)?;
        tx.commit()?;
        Ok(receipt)
    }
}

pub fn read_conversation_attempt(
    root: &Path,
    binding: &ConversationBinding,
    opened_id: Uuid,
) -> Result<Option<RecoveredAttempt>> {
    ensure!(!opened_id.is_nil(), "missing Conversation open identity");
    let db = open_read_transaction(root, binding)?;
    let (head, _, opened) = check_prefix_header(&db, binding, Some(opened_id))?;
    let key = opened.map(|open| open.owner.terminal_operation_id);
    // Project only the selected receipt, never the terminal body. A corrupt
    // suffix still fails the full scan before recovery or a verified miss.
    let terminal = verify_terminal_prefix(&db, binding, head, key, |receipt, _| receipt)?;
    with_open(&db, binding, opened_id, |open| {
        let mut facts = Vec::new();
        verify_facts(
            &mut db.prepare(FACTS_BY_OPEN)?,
            binding,
            &open.receipt,
            open.fact_bytes,
            Some(&mut facts),
        )?;
        Ok(RecoveredAttempt {
            status: status(&db, binding, open.receipt, head, terminal)?,
            opened_body: open.body.to_vec(),
            facts,
        })
    })
}

/// Cold, read-only equivalent of the leased status. No lock, creation,
/// correction or automatic redispatch, even when the selected attempt is open.
pub fn read_owned_terminal_status(
    root: &Path,
    binding: &ConversationBinding,
    owner: AttemptOwner,
) -> Result<OwnedTerminalStatus> {
    validate_owner(owner)?;
    let db = open_read_transaction(root, binding)?;
    owned_terminal_status(&db, binding, owner)
}

fn owned_terminal_status(
    db: &Connection,
    binding: &ConversationBinding,
    owner: AttemptOwner,
) -> Result<OwnedTerminalStatus> {
    let (head, _, opened) = check_prefix_header(db, binding, Some(owner.opened_id))?;
    if opened.as_ref().is_some_and(|open| open.owner != owner) {
        return Err(ConversationVerificationError::ForeignOwner.into());
    }
    // No committed body of a different owner is copied. This is one
    // pinned scan even for an earlier operation with a later durable head.
    let terminal = verify_terminal_prefix(
        db,
        binding,
        head,
        opened.as_ref().map(|open| open.owner.terminal_operation_id),
        |receipt, body| (receipt, body.to_vec()),
    )?;
    let Some(open) = opened else {
        for id in [
            owner.opened_id,
            owner.execution_id,
            owner.terminal_operation_id,
        ] {
            if !unused(db, id.hyphenated().encode_lower(&mut Uuid::encode_buffer()))? {
                return Err(ConversationVerificationError::ForeignOwner.into());
            }
        }
        return Ok(OwnedTerminalStatus::Absent);
    };
    match terminal {
        None if open.previous == head => Ok(OwnedTerminalStatus::Unconfirmed(open)),
        Some((receipt, body)) => {
            ensure!(
                receipt.previous == open.previous
                    && receipt.operation_id == open.owner.terminal_operation_id
                    && receipt.current.sequence <= head.sequence
                    && receipt.current.history_revision <= head.history_revision,
                "unowned or out-of-range Conversation terminal"
            );
            Ok(OwnedTerminalStatus::Committed {
                open,
                receipt,
                body,
            })
        }
        None => anyhow::bail!("missing Conversation terminal for selected owner"),
    }
}

// Retain only the selected opening receipt from the full admission scan.
// It is provisional until the terminal stream verifies in this transaction.
pub(super) fn check_prefix_header(
    db: &Connection,
    binding: &ConversationBinding,
    opened_id: Option<Uuid>,
) -> Result<(Boundary, bool, Option<AttemptReceipt>)> {
    verify_schema_for(db, None)?;
    let head = read_head(db, binding)?;
    let mut selected = None;
    let mut stmt = db.prepare(&format!(
        "SELECT {OPEN_COLUMNS} FROM conversation_open ORDER BY previous_seq"
    ))?;
    let mut rows = stmt.query([])?;
    let mut seq = 0;
    let mut rev = binding.base_history_revision;
    let mut all_facts = 0_i64;
    // Reuse SQL within this scan only. Prepare at first use so a bad
    // opening or fact still fails before the next query is considered.
    let mut facts = None;
    let mut header = None;
    while let Some(row) = rows.next()? {
        let item = opening(row, binding)?;
        let open = &item.receipt;
        ensure!(
            open.previous
                == (Boundary {
                    sequence: seq,
                    history_revision: rev
                })
                && seq <= head.sequence,
            "noncontiguous Conversation admission prefix"
        );
        let facts = match &mut facts {
            Some(stmt) => stmt,
            None => facts.insert(db.prepare(FACTS_BY_OPEN)?),
        };
        verify_facts(facts, binding, open, item.fact_bytes, None)?;
        all_facts = all_facts
            .checked_add(i64::try_from(open.fact_count)?)
            .context("fact count overflow")?;
        if seq < head.sequence {
            // The caller's terminal row pass verifies the full body/seal. Here
            // bind the one reserved ID and revision header to this admission.
            const MISSING: &str = "Conversation terminal lacks its reserved admission";
            let header = match &mut header {
                Some(stmt) => stmt,
                None => header.insert(
                    db.prepare(
                        "SELECT record_id,substr(payload,1,16) FROM journal WHERE sequence=?1",
                    )
                    .context(MISSING)?,
                ),
            };
            rev = header
                .query_row([i64::try_from(seq + 1)?], |r| {
                    // Borrow valid columns. Let rusqlite report the original
                    // column name, type and UTF-8 offset on conversion errors.
                    let id: &str = match r.get_ref(0)?.as_str() {
                        Ok(id) => id,
                        Err(_) => &r.get::<_, String>(0)?,
                    };
                    let header: &[u8] = match r.get_ref(1)?.as_blob() {
                        Ok(bytes) => bytes,
                        Err(_) => &r.get::<_, Vec<u8>>(1)?,
                    };
                    if matches_uuid_text(id, open.owner.terminal_operation_id)
                        && header.len() == 16
                        && header[..8] == rev.to_be_bytes()
                    {
                        Ok(u64::from_be_bytes(
                            header[8..].try_into().expect("fixed terminal header"),
                        ))
                    } else {
                        Err(rusqlite::Error::InvalidQuery)
                    }
                })
                .context(MISSING)?;
        }
        if opened_id == Some(open.owner.opened_id) {
            ensure!(selected.is_none(), "duplicate Conversation opening");
            selected = Some(item.receipt);
        }
        seq += 1;
    }
    ensure!(
        (seq == head.sequence || seq == head.sequence + 1)
            && rev == head.history_revision
            && all_facts
                == db.query_row("SELECT count(*) FROM conversation_fact", [], |r| r
                    .get::<_, i64>(0))?,
        "incomplete Conversation admission or fact prefix"
    );
    Ok((head, seq > head.sequence, selected))
}

fn with_open<T>(
    db: &Connection,
    binding: &ConversationBinding,
    id: Uuid,
    project: impl FnOnce(Opening<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let mut stmt = db.prepare(&format!(
        "SELECT {OPEN_COLUMNS} FROM conversation_open WHERE opened_id=?1"
    ))?;
    let mut buf = Uuid::encode_buffer();
    let key: &str = id.hyphenated().encode_lower(&mut buf);
    let mut rows = stmt.query([key])?;
    rows.next()?
        .map(|r| project(opening(r, binding)?))
        .transpose()
}

fn select_owner(
    db: &Connection,
    binding: &ConversationBinding,
    owner: AttemptOwner,
) -> Result<(AttemptReceipt, u64)> {
    with_open(db, binding, owner.opened_id, |item| {
        ensure!(
            item.receipt.owner == owner,
            "foreign Conversation attempt owner"
        );
        Ok((item.receipt, item.fact_bytes))
    })?
    .context("missing durable Conversation attempt")
}

fn opening<'a>(row: &'a rusqlite::Row<'_>, binding: &ConversationBinding) -> Result<Opening<'a>> {
    let owner = AttemptOwner {
        opened_id: uuid_key(row, 1, INVALID_UUID_KEY)?,
        execution_id: uuid_key(row, 2, INVALID_UUID_KEY)?,
        terminal_operation_id: uuid_key(row, 3, INVALID_UUID_KEY)?,
    };
    validate_owner(owner)?;
    let previous = Boundary {
        sequence: number(row, 0)?,
        history_revision: number(row, 4)?,
    };
    let fact_count = number(row, 6)?;
    let fact_bytes = number(row, 7)?;
    ensure!(
        previous.sequence < i64::MAX as u64
            && previous.history_revision >= binding.base_history_revision
            && fact_count <= MAX_FACTS
            && fact_bytes <= MAX_FACT_BYTES,
        "Conversation opening has an invalid boundary"
    );
    let body = unpack(
        binding,
        owner,
        previous,
        0,
        owner.opened_id,
        sqlite_rows::payload_bytes(row, 5)?,
    )?;
    Ok(Opening {
        receipt: AttemptReceipt {
            owner,
            previous,
            fact_count,
        },
        body,
        fact_bytes,
    })
}

const FACTS_BY_OPEN: &str =
    "SELECT fact_id,ordinal,payload FROM conversation_fact WHERE open_seq=?1 ORDER BY ordinal";

fn verify_facts(
    stmt: &mut rusqlite::Statement<'_>,
    binding: &ConversationBinding,
    open: &AttemptReceipt,
    expected_bytes: u64,
    mut recovered: Option<&mut Vec<RecoveredFact>>,
) -> Result<()> {
    let mut rows = stmt.query([i64::try_from(open.previous.sequence)?])?;
    let mut ordinal = 0;
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        ordinal += 1;
        ensure!(
            ordinal <= open.fact_count && number(row, 1)? == ordinal,
            "noncontiguous Conversation fact prefix"
        );
        let id = uuid_key(row, 0, INVALID_UUID_KEY)?;
        let packed = sqlite_rows::payload_bytes(row, 2)?;
        bytes += packed.len() as u64;
        ensure!(
            bytes <= expected_bytes,
            "Conversation fact prefix exceeds declared byte count"
        );
        let body = unpack(binding, open.owner, open.previous, ordinal, id, packed)?;
        // Prefix checks and terminal commits verify every fact, but only
        // recovery needs its owned body and printable receipt.
        if let Some(facts) = &mut recovered {
            facts.push(RecoveredFact {
                receipt: fact_receipt(open.owner, id, ordinal, packed),
                body: body.to_vec(),
            });
        }
    }
    ensure!(
        ordinal == open.fact_count && bytes == expected_bytes,
        "incomplete Conversation fact prefix"
    );
    Ok(())
}

fn status(
    db: &Connection,
    binding: &ConversationBinding,
    open: AttemptReceipt,
    head: Boundary,
    verified: Option<TurnReceipt>,
) -> Result<AttemptStatus> {
    if open.previous == head {
        return Ok(AttemptStatus::Unconfirmed(open));
    }
    ensure!(
        open.previous.sequence < head.sequence,
        "foreign Conversation attempt boundary"
    );
    let seq = open.previous.sequence + 1;
    // Admission retries have not scanned the journal. They must read and
    // authenticate this row; recovery already did so in the same snapshot.
    let receipt = if let Some(receipt) = verified
        .filter(|r| r.operation_id == open.owner.terminal_operation_id && r.current.sequence == seq)
    {
        receipt
    } else {
        let mut stmt = db.prepare("SELECT record_id,payload FROM journal WHERE sequence=?1")?;
        let mut rows = stmt.query([i64::try_from(seq)?])?;
        let row = rows.next()?.context("missing Conversation terminal row")?;
        let id = uuid_key(row, 0, INVALID_UUID_KEY)?;
        ensure!(
            id == open.owner.terminal_operation_id,
            "wrong Conversation terminal operation"
        );
        decode(binding, seq, id, sqlite_rows::payload_bytes(row, 1)?)?
            .0
            .into_receipt()
    };
    ensure!(
        receipt.previous == open.previous,
        "wrong Conversation terminal boundary"
    );
    Ok(AttemptStatus::Terminal { open, receipt })
}

pub(super) fn validate_owner(owner: AttemptOwner) -> Result<()> {
    ensure!(
        !owner.opened_id.is_nil()
            && !owner.execution_id.is_nil()
            && !owner.terminal_operation_id.is_nil()
            && owner.opened_id != owner.execution_id
            && owner.opened_id != owner.terminal_operation_id
            && owner.execution_id != owner.terminal_operation_id,
        "invalid Conversation attempt identity"
    );
    Ok(())
}

fn number(row: &rusqlite::Row<'_>, col: usize) -> Result<u64> {
    Ok(u64::try_from(row.get::<_, i64>(col)?)?)
}

fn unused(db: &Connection, id: &str) -> Result<bool> {
    Ok(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversation_open WHERE opened_id=?1 OR execution_id=?1 OR terminal_id=?1
         UNION ALL SELECT 1 FROM conversation_fact WHERE fact_id=?1)",
        [id], |r| r.get::<_, bool>(0),
    )?)
}

fn fact_receipt(owner: AttemptOwner, fact_id: Uuid, ordinal: u64, packed: &[u8]) -> FactReceipt {
    FactReceipt {
        owner,
        fact_id,
        fact_count: ordinal,
        record_sha256: crate::digest_hex::lower_hex(&packed[..32]),
    }
}

fn pack(
    binding: &ConversationBinding,
    owner: AttemptOwner,
    p: Boundary,
    ordinal: u64,
    id: Uuid,
    body: &[u8],
) -> Vec<u8> {
    let hash = owned_digest(binding, owner, p, ordinal, id, body);
    let mut out = Vec::with_capacity(32 + body.len());
    out.extend_from_slice(hash.as_ref());
    out.extend_from_slice(body);
    out
}

fn unpack<'a>(
    binding: &ConversationBinding,
    owner: AttemptOwner,
    p: Boundary,
    ordinal: u64,
    id: Uuid,
    bytes: &'a [u8],
) -> Result<&'a [u8]> {
    ensure!(
        bytes.len() > 32 && bytes.len() - 32 <= MAX_BODY,
        "invalid Conversation owned record bounds"
    );
    let body = &bytes[32..];
    let checked = owned_digest(binding, owner, p, ordinal, id, body);
    ensure!(
        checked.as_ref() == &bytes[..32],
        "Conversation owned record digest mismatch"
    );
    Ok(body)
}

fn owned_digest(
    binding: &ConversationBinding,
    owner: AttemptOwner,
    p: Boundary,
    ordinal: u64,
    id: Uuid,
    body: &[u8],
) -> digest::Digest {
    let fields = [p.sequence, p.history_revision, ordinal];
    let material = finish_row_digest(binding_digest(FORMAT, binding, id), &fields, body);
    let mut hash = digest::Context::new(&SHA256);
    hash.update(b"ConversationOwned/v1");
    for value in [
        owner.opened_id,
        owner.execution_id,
        owner.terminal_operation_id,
    ] {
        hash.update(value.as_bytes());
    }
    hash.update(material.as_ref());
    hash.finish()
}
