//! Private SQLite carrier for one accepted Conversation turn per operation.
//! Bodies remain opaque here. A typed caller owns meaning, authorization and
//! history semantics, and must verify the external base seal before binding.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use ring::digest::{self, SHA256};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use crate::{
    SlotWriterLease, create_dir_all_durable,
    object_io::digest_hex,
    ownership_path,
    sqlite_rows::{self, PrefixRows, PrefixStatus},
    sync_directory,
};

const FORMAT: &str = "sqlite-conversation-attempt/v1";

mod attempt;
mod canonical;
pub use attempt::{
    AttemptOwner, AttemptReceipt, AttemptStatus, FactReceipt, OpenOutcome, OwnedTerminalStatus,
    RecoveredAttempt, RecoveredFact, read_conversation_attempt, read_owned_terminal_status,
};
pub use canonical::{
    CanonicalAppend, CanonicalReceipt, CanonicalRecord, CanonicalRevision, CanonicalSnapshot,
    CanonicalWriter, canonical_path, reserve_canonical_genesis,
};
const FILE_NAME: &str = "conversation.sqlite";
const MAX_BODY: usize = 65 << 20;
const HEADER: usize = 48; // two u64 revisions followed by the checked row digest
const HEAD_SCHEMA: &str = "CREATE TABLE conversation_head (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    format TEXT NOT NULL, scope TEXT NOT NULL, log_id TEXT NOT NULL,
    session_id TEXT NOT NULL, generation TEXT NOT NULL,
    base_history_revision INTEGER NOT NULL CHECK(base_history_revision>=0),
    base_seal_sha256 TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK(sequence>=0),
    history_revision INTEGER NOT NULL CHECK(history_revision>=base_history_revision)
)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationBinding {
    pub scope: Uuid,
    pub log_id: Uuid,
    pub session_id: Uuid,
    pub generation: Uuid,
    pub base_history_revision: u64,
    pub base_seal_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boundary {
    /// Dense accepted-turn ordinal, not a source journal row number.
    pub sequence: u64,
    pub history_revision: u64,
}

/// Expected quiescent state selected by a caller that already verified
/// the external birth. A nonzero tip also pins the exact terminal owner and
/// storage digest, which binds the original body and both boundaries.
#[derive(Debug, Clone, Copy)]
pub struct ExpectedTip<'a> {
    pub boundary: Boundary,
    pub terminal: Option<TerminalPin<'a>>,
}

#[derive(Debug, Clone, Copy)]
pub struct TerminalPin<'a> {
    pub owner: AttemptOwner,
    pub record_sha256: &'a str,
}

/// Typed rejections of a requested admission/status. Invalid schema, physical
/// corruption, unavailable storage and lease/SQL failures remain errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationVerificationError {
    InvalidTip,
    StaleHead {
        expected: Boundary,
        actual: Boundary,
    },
    PendingAttempt,
    TerminalPinMismatch,
    ForeignOwner,
}

impl fmt::Display for ConversationVerificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTip => f.write_str("invalid Conversation tip witness"),
            Self::StaleHead { expected, actual } => {
                write!(
                    f,
                    "stale Conversation tip: expected {expected:?}, found {actual:?}"
                )
            }
            Self::PendingAttempt => f.write_str("Conversation tip has an unconfirmed attempt"),
            Self::TerminalPinMismatch => {
                f.write_str("Conversation terminal does not match pinned tip")
            }
            Self::ForeignOwner => f.write_str("foreign Conversation attempt owner"),
        }
    }
}

impl std::error::Error for ConversationVerificationError {}

pub struct TurnAppend<'a> {
    pub operation_id: Uuid,
    pub expected: Boundary,
    pub history_revision: u64,
    pub body: &'a [u8],
}

/// A physical commit receipt. It does not assert valid domain output or any
/// concrete effect, and cannot be used as a writer authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnReceipt {
    pub operation_id: Uuid,
    pub generation: Uuid,
    pub previous: Boundary,
    pub current: Boundary,
    pub record_sha256: String,
}

pub struct SqliteConversationWriter {
    // Close the connection before releasing the stable logical-slot lease.
    db: Connection,
    _lease: SlotWriterLease,
    binding: ConversationBinding,
}

impl SqliteConversationWriter {
    /// Reserve a new destination, never adopt an earlier partial creation.
    pub fn create(root: &Path, binding: &ConversationBinding) -> Result<Self> {
        let (scope, slot) = paths(root, binding)?;
        create_dir_all_durable(&scope)?;
        canonical_directory(&scope)?;
        let lease = lock_slot(&slot)?;
        fs::create_dir(&slot)?;
        sync_directory(&scope)?;
        let path = slot.join(FILE_NAME);
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        sqlite_rows::configure_writer(&db)?;
        db.execute_batch("PRAGMA trusted_schema=OFF;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(sqlite_rows::WRITER_JOURNAL_SCHEMA)?;
        tx.execute_batch(HEAD_SCHEMA)?;
        attempt::create_tables(&tx)?;
        tx.execute(
            "INSERT INTO conversation_head VALUES (1,?1,?2,?3,?4,?5,?6,?7,0,?6)",
            params![
                FORMAT,
                binding.scope.to_string(),
                binding.log_id.to_string(),
                binding.session_id.to_string(),
                binding.generation.to_string(),
                i64::try_from(binding.base_history_revision)?,
                binding.base_seal_sha256
            ],
        )?;
        tx.commit()?;
        file.sync_all()?;
        sync_directory(&slot)?;
        Ok(Self {
            db,
            _lease: lease,
            binding: binding.clone(),
        })
    }

    /// Establish the exact durable prefix once under the exclusive lease.
    /// No write connection is opened for an unverified or foreign identity.
    pub fn open(root: &Path, binding: &ConversationBinding) -> Result<Self> {
        Self::open_verified(root, binding, false, |read| {
            verify_prefix(read, binding, None, |_, _| ()).map(drop)
        })
    }

    /// Open the independently selected existing tip, before an invocation
    /// may have side effects. A pending attempt is not selectable as a writer.
    /// Verification and exposure of the connection share the stable slot lease.
    pub fn open_quiescent(
        root: &Path,
        binding: &ConversationBinding,
        expected: ExpectedTip<'_>,
    ) -> Result<Self> {
        validate_tip(binding, expected)?;
        Self::open_verified(root, binding, true, |read| {
            verify_tip(read, binding, expected)
        })
    }

    fn open_verified(
        root: &Path,
        binding: &ConversationBinding,
        require_existing: bool,
        verify: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Self> {
        let (scope, slot) = paths(root, binding)?;
        canonical_directory(&scope)?;
        if require_existing {
            // Do not introduce a lock file for a missing destination. An
            // authorized actor never removes an existing stable lock inode.
            existing_database(&slot)?;
            regular(&ownership_path(&slot)?)?;
        }
        let lease = lock_slot(&slot)?;
        let path = existing_database(&slot)?;
        {
            let read = sqlite_rows::open_pinned(&path)?;
            read.execute_batch("PRAGMA trusted_schema=OFF;")?;
            verify(&read)?;
        }
        let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        sqlite_rows::configure_writer(&db)?;
        db.execute_batch("PRAGMA trusted_schema=OFF;")?;
        Ok(Self {
            db,
            _lease: lease,
            binding: binding.clone(),
        })
    }
}

// Both formats store physical ordinals, not the canonical session sequence.
// The caller owns admission, digest format, retries, commit and acknowledgement.
fn insert_journal_row(
    tx: &Transaction<'_>,
    ordinal: u64,
    key: &str,
    previous: u64,
    current: u64,
    hash: &digest::Digest,
    body: &[u8],
) -> Result<usize> {
    let mut bytes = Vec::with_capacity(HEADER + body.len());
    bytes.extend_from_slice(&previous.to_be_bytes());
    bytes.extend_from_slice(&current.to_be_bytes());
    bytes.extend_from_slice(hash.as_ref());
    bytes.extend_from_slice(body);
    sqlite_rows::insert_next(tx, ordinal, key, &bytes)?;
    // insert_next verified that this ordinal follows the physical tail.
    let ordinal = i64::try_from(ordinal)?;
    let current = i64::try_from(current)?;
    let previous = i64::try_from(previous)?;
    Ok(tx.execute(
        "UPDATE conversation_head SET sequence=?1,history_revision=?2
         WHERE singleton=1 AND sequence=?3 AND history_revision=?4",
        [ordinal, current, ordinal - 1, previous],
    )?)
}

fn commit_terminal(
    tx: &Transaction<'_>,
    binding: &ConversationBinding,
    request: TurnAppend<'_>,
) -> Result<TurnReceipt> {
    validate_append(&request)?;
    let head = read_head(tx, binding)?;
    let key = request.operation_id.to_string();
    {
        let mut stmt = tx.prepare("SELECT sequence,payload FROM journal WHERE record_id=?1")?;
        let mut rows = stmt.query([&key])?;
        if let Some(row) = rows.next()? {
            let sequence = u64::try_from(row.get::<_, i64>(0)?)
                .context("negative Conversation row sequence")?;
            let (old, body) = decode(
                binding,
                sequence,
                request.operation_id,
                sqlite_rows::payload_bytes(row, 1)?,
            )?;
            ensure!(
                old.current.sequence <= head.sequence
                    && old.current.history_revision <= head.history_revision
                    && old.previous == request.expected
                    && old.current.history_revision == request.history_revision
                    && body == request.body,
                "conflicting Conversation operation retry"
            );
            return Ok(old.into_receipt());
        }
    }
    ensure!(
        head == request.expected,
        "stale Conversation expected boundary"
    );
    let sequence = head.sequence + 1;
    let operation_id = request.operation_id;
    let previous = head.history_revision;
    let current = request.history_revision;
    let body = request.body;
    let hash = row_digest(binding, sequence, operation_id, previous, current, body);
    ensure!(
        insert_journal_row(tx, sequence, &key, previous, current, &hash, body)? == 1,
        "Conversation head changed during commit"
    );
    Ok(CheckedTurn {
        operation_id,
        generation: binding.generation,
        previous: head,
        current: Boundary {
            sequence,
            history_revision: current,
        },
        hash,
    }
    .into_receipt())
}

/// A read-only cold status. Missing/foreign/invalid/truncated stores fail;
/// absence is reported only after the whole pinned prefix has been checked.
pub fn read_conversation_status(
    root: &Path,
    binding: &ConversationBinding,
    operation_id: Uuid,
) -> Result<Option<TurnReceipt>> {
    read_selected(root, binding, operation_id, |receipt, _| receipt)
}

/// Recover the opaque canonical body alongside its physical receipt. Only
/// the selected body is copied provisionally; no result escapes unless the
/// pinned prefix verifies through the persisted head.
pub fn read_conversation_turn(
    root: &Path,
    binding: &ConversationBinding,
    operation_id: Uuid,
) -> Result<Option<(TurnReceipt, Vec<u8>)>> {
    read_selected(root, binding, operation_id, |receipt, body| {
        (receipt, body.to_vec())
    })
}

fn read_selected<T>(
    root: &Path,
    binding: &ConversationBinding,
    operation_id: Uuid,
    project: impl FnOnce(TurnReceipt, &[u8]) -> T,
) -> Result<Option<T>> {
    ensure!(
        !operation_id.is_nil(),
        "missing Conversation operation identity"
    );
    let db = open_read_transaction(root, binding)?;
    verify_prefix(&db, binding, Some(operation_id), project)
}

/// Verify an independently selected quiescent tip in one pinned read-only
/// transaction. The result describes that snapshot and grants no writer lease.
pub fn verify_quiescent(
    root: &Path,
    binding: &ConversationBinding,
    expected: ExpectedTip<'_>,
) -> Result<()> {
    validate_tip(binding, expected)?;
    let db = open_read_transaction(root, binding)?;
    verify_tip(&db, binding, expected)
}

fn validate_tip(binding: &ConversationBinding, expected: ExpectedTip<'_>) -> Result<()> {
    let tip = expected.boundary;
    let valid = match expected.terminal {
        None => tip.sequence == 0 && tip.history_revision == binding.base_history_revision,
        Some(pin) => {
            tip.sequence > 0
                && valid_sha256(pin.record_sha256)
                && attempt::validate_owner(pin.owner).is_ok()
        }
    };
    if !valid
        || tip.sequence >= i64::MAX as u64
        || tip.history_revision < binding.base_history_revision
        || tip.history_revision > i64::MAX as u64
    {
        return Err(ConversationVerificationError::InvalidTip.into());
    }
    Ok(())
}

fn verify_tip(
    read: &Connection,
    binding: &ConversationBinding,
    expected: ExpectedTip<'_>,
) -> Result<()> {
    let tip = expected.boundary;
    let (head, pending) = check_prefix_header(read, binding)?;
    let terminal = verify_terminal_prefix(
        read,
        binding,
        head,
        expected.terminal.map(|pin| pin.owner.terminal_operation_id),
        |receipt, _| receipt,
    )?;
    if head != tip {
        return Err(ConversationVerificationError::StaleHead {
            expected: tip,
            actual: head,
        }
        .into());
    }
    if pending {
        return Err(ConversationVerificationError::PendingAttempt.into());
    }
    if let Some(pin) = expected.terminal {
        let receipt = terminal.ok_or(ConversationVerificationError::TerminalPinMismatch)?;
        if receipt.current != head || receipt.record_sha256 != pin.record_sha256 {
            return Err(ConversationVerificationError::TerminalPinMismatch.into());
        }
        attempt::verify_tip_owner(read, binding, pin.owner, &receipt)?;
    }
    Ok(())
}

fn open_read_transaction(root: &Path, binding: &ConversationBinding) -> Result<Connection> {
    let (scope, slot) = paths(root, binding)?;
    canonical_directory(&scope)?;
    let db = sqlite_rows::open_pinned(&existing_database(&slot)?)?;
    db.execute_batch("PRAGMA trusted_schema=OFF;")?;
    Ok(db)
}

fn verify_prefix<T>(
    db: &Connection,
    binding: &ConversationBinding,
    find: Option<Uuid>,
    project: impl FnOnce(TurnReceipt, &[u8]) -> T,
) -> Result<Option<T>> {
    let (head, _) = check_prefix_header(db, binding)?;
    verify_terminal_prefix(db, binding, head, find, project)
}

// Still provisional: callers must also verify the dense terminal stream
// before exposing a receipt or reporting a verified absence.
fn check_prefix_header(db: &Connection, binding: &ConversationBinding) -> Result<(Boundary, bool)> {
    verify_schema(db)?;
    let head = read_head(db, binding)?;
    Ok((head, attempt::verify_attempt_prefix(db, binding, head)?))
}

fn verify_terminal_prefix<T>(
    db: &Connection,
    binding: &ConversationBinding,
    head: Boundary,
    find: Option<Uuid>,
    project: impl FnOnce(TurnReceipt, &[u8]) -> T,
) -> Result<Option<T>> {
    let mut rev = binding.base_history_revision;
    let mut found = None;
    let mut project = Some(project);
    let outcome =
        sqlite_rows::visit_strict_prefix(db, head.sequence, PrefixRows::AllWithKey, |seq, row| {
            let key = uuid_key(row, 1, "invalid Conversation operation key")?;
            let (receipt, body) = decode(binding, seq, key, sqlite_rows::payload_bytes(row, 2)?)?;
            ensure!(
                receipt.previous.history_revision == rev,
                "discontinuous Conversation revision"
            );
            rev = receipt.current.history_revision;
            if find == Some(key) {
                ensure!(found.is_none(), "duplicate Conversation operation");
                found = Some(project
                    .take()
                    .context("duplicate Conversation operation")?(
                    receipt.into_receipt(),
                    body,
                ));
            }
            Ok(())
        })?;
    ensure!(
        outcome == PrefixStatus::Complete && rev == head.history_revision,
        "incomplete or inconsistent Conversation prefix"
    );
    Ok(found)
}

fn verify_schema(db: &Connection) -> Result<()> {
    verify_schema_for(db, None)
}

fn verify_schema_for(db: &Connection, canonical_schema: Option<&str>) -> Result<()> {
    // The exact journal DDL generates one implicit index for UNIQUE(record_id).
    // Do not permit extra schema objects to participate in a writer transaction.
    let sql = "SELECT count(*)=?4 \
            AND count(CASE WHEN type='table' AND name='conversation_head' \
                AND tbl_name='conversation_head' AND rootpage>0 AND sql=?1 THEN 1 END)=1 \
            AND count(CASE WHEN type='index' AND name='sqlite_autoindex_journal_1' \
                AND tbl_name='journal' AND rootpage>0 AND sql IS NULL THEN 1 END)=1 \
            AND count(CASE WHEN type='table' AND name='conversation_open' \
                AND rootpage>0 AND sql=?2 THEN 1 END)=1 \
            AND count(CASE WHEN type='table' AND name='conversation_fact' \
                AND rootpage>0 AND sql=?3 THEN 1 END)=1 \
            AND count(CASE WHEN type='index' AND tbl_name='conversation_open' \
                AND name IN ('sqlite_autoindex_conversation_open_1', \
                             'sqlite_autoindex_conversation_open_2', \
                             'sqlite_autoindex_conversation_open_3') \
                AND rootpage>0 AND sql IS NULL THEN 1 END)=3 \
            AND count(CASE WHEN type='index' AND tbl_name='conversation_fact' \
                AND name IN ('sqlite_autoindex_conversation_fact_1', \
                             'sqlite_autoindex_conversation_fact_2') \
                AND rootpage>0 AND sql IS NULL THEN 1 END)=2 \
            AND (?5 IS NULL OR count(CASE WHEN type='table' AND name='conversation_canonical' \
                AND rootpage>0 AND sql=?5 THEN 1 END)=1) \
        FROM main.sqlite_schema";
    let args = params![
        HEAD_SCHEMA,
        attempt::OPEN_SCHEMA,
        attempt::FACT_SCHEMA,
        10 + i64::from(canonical_schema.is_some()),
        canonical_schema,
    ];
    let valid = |row: &rusqlite::Row<'_>| row.get::<_, bool>(0);
    // Reuse only the compiled query on writers. A pinned reader checks its schema once.
    ensure!(
        sqlite_rows::is_writer_journal(db)
            && if db.is_readonly(rusqlite::MAIN_DB).unwrap_or(true) {
                db.query_row(sql, args, valid)?
            } else {
                db.prepare_cached(sql)?.query_row(args, valid)?
            },
        "unsupported Conversation schema"
    );
    Ok(())
}

fn uuid_key(row: &rusqlite::Row<'_>, col: usize, invalid: &'static str) -> Result<Uuid> {
    let raw = row.get_ref(col)?.as_str()?;
    let id = Uuid::parse_str(raw)?;
    ensure!(!id.is_nil() && matches_uuid_text(raw, id), invalid);
    Ok(id)
}

fn matches_uuid_text(raw: &str, id: Uuid) -> bool {
    id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == raw
}

fn read_head(db: &Connection, binding: &ConversationBinding) -> Result<Boundary> {
    let base_revision = i64::try_from(binding.base_history_revision)?;
    let (matches, sequence, history_revision) = db.query_row(
        "SELECT format,scope,log_id,session_id,generation,base_history_revision,
                base_seal_sha256,sequence,history_revision
         FROM main.conversation_head WHERE singleton=1",
        [],
        |row| {
            Ok((
                row.get_ref(0)?.as_str()? == FORMAT
                    && matches_uuid_text(row.get_ref(1)?.as_str()?, binding.scope)
                    && matches_uuid_text(row.get_ref(2)?.as_str()?, binding.log_id)
                    && matches_uuid_text(row.get_ref(3)?.as_str()?, binding.session_id)
                    && matches_uuid_text(row.get_ref(4)?.as_str()?, binding.generation)
                    && row.get::<_, i64>(5)? == base_revision
                    && row.get_ref(6)?.as_str()? == binding.base_seal_sha256,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
            ))
        },
    )?;
    let head = Boundary {
        sequence: u64::try_from(sequence).context("negative Conversation head sequence")?,
        history_revision: u64::try_from(history_revision)
            .context("negative Conversation head history revision")?,
    };
    ensure!(
        matches && head.history_revision >= binding.base_history_revision,
        "foreign Conversation binding or generation"
    );
    Ok(head)
}

fn validate_append(request: &TurnAppend<'_>) -> Result<()> {
    ensure!(
        !request.operation_id.is_nil()
            && request.expected.sequence < i64::MAX as u64
            && request
                .history_revision
                .checked_sub(request.expected.history_revision)
                .is_some_and(|advance| advance <= 1)
            && request.history_revision <= i64::MAX as u64
            && !request.body.is_empty()
            && request.body.len() <= MAX_BODY,
        "invalid Conversation terminal append"
    );
    Ok(())
}

// Verify every terminal, but format the digest only when returning a receipt.
struct CheckedTurn {
    operation_id: Uuid,
    generation: Uuid,
    previous: Boundary,
    current: Boundary,
    hash: digest::Digest,
}

impl CheckedTurn {
    fn into_receipt(self) -> TurnReceipt {
        TurnReceipt {
            operation_id: self.operation_id,
            generation: self.generation,
            previous: self.previous,
            current: self.current,
            record_sha256: digest_hex(self.hash),
        }
    }
}

fn decode<'a>(
    binding: &ConversationBinding,
    sequence: u64,
    key: Uuid,
    bytes: &'a [u8],
) -> Result<(CheckedTurn, &'a [u8])> {
    ensure!(
        (1..=i64::MAX as u64).contains(&sequence)
            && bytes.len() > HEADER
            && bytes.len() - HEADER <= MAX_BODY,
        "invalid Conversation row bounds"
    );
    let previous = u64::from_be_bytes(bytes[..8].try_into()?);
    let current = u64::from_be_bytes(bytes[8..16].try_into()?);
    ensure!(
        previous >= binding.base_history_revision
            && current
                .checked_sub(previous)
                .is_some_and(|advance| advance <= 1)
            && current <= i64::MAX as u64,
        "invalid Conversation row revision"
    );
    let body = &bytes[HEADER..];
    let hash = row_digest(binding, sequence, key, previous, current, body);
    ensure!(
        hash.as_ref() == &bytes[16..HEADER],
        "Conversation row digest mismatch"
    );
    Ok((
        CheckedTurn {
            operation_id: key,
            generation: binding.generation,
            previous: Boundary {
                sequence: sequence - 1,
                history_revision: previous,
            },
            current: Boundary {
                sequence,
                history_revision: current,
            },
            hash,
        },
        body,
    ))
}

fn row_digest(
    identity: &ConversationBinding,
    seq: u64,
    key: Uuid,
    prev: u64,
    next: u64,
    body: &[u8],
) -> digest::Digest {
    let mut hash = binding_digest(FORMAT, identity, key);
    for value in [seq, prev, next] {
        hash.update(&value.to_be_bytes());
    }
    hash.update(body);
    hash.finish()
}

fn binding_digest(format: &str, identity: &ConversationBinding, key: Uuid) -> digest::Context {
    let mut hash = digest::Context::new(&SHA256);
    hash.update(format.as_bytes());
    for value in [
        identity.scope,
        identity.log_id,
        identity.session_id,
        identity.generation,
        key,
    ] {
        hash.update(value.as_bytes());
    }
    hash.update(&identity.base_history_revision.to_be_bytes());
    hash.update(identity.base_seal_sha256.as_bytes());
    hash
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn paths(root: &Path, binding: &ConversationBinding) -> Result<(PathBuf, PathBuf)> {
    ensure!(
        [
            binding.scope,
            binding.log_id,
            binding.session_id,
            binding.generation
        ]
        .into_iter()
        .all(|id| !id.is_nil())
            && binding.base_history_revision <= i64::MAX as u64
            && valid_sha256(&binding.base_seal_sha256),
        "invalid Conversation binding"
    );
    canonical_directory(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            fs::symlink_metadata(root)?.permissions().mode() & 0o077 == 0,
            "Conversation root must be private"
        );
    }
    // Scope/log names, never generation names: every incarnation of the
    // same logical slot contends on the same existing lock inode.
    let scope = root.join(binding.scope.to_string());
    let slot = scope.join(binding.log_id.to_string());
    Ok((scope, slot))
}

fn canonical_directory(dir: &Path) -> Result<()> {
    ensure!(
        dir.is_absolute() && fs::symlink_metadata(dir)?.is_dir() && dir.canonicalize()? == dir,
        "Conversation directory must be canonical"
    );
    Ok(())
}

fn lock_slot(slot: &Path) -> Result<SlotWriterLease> {
    let path = ownership_path(slot)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => regular(&path)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    SlotWriterLease::acquire_slot(slot)
}

fn regular(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_file(), "invalid Conversation slot file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(metadata.nlink() == 1, "linked Conversation slot file");
    }
    Ok(())
}

fn existing_database(slot: &Path) -> Result<PathBuf> {
    canonical_directory(slot)?;
    let db = slot.join(FILE_NAME);
    regular(&db)?;
    for entry in fs::read_dir(slot)? {
        let entry = entry?;
        if entry.file_name() == FILE_NAME {
            continue;
        }
        ensure!(
            ["conversation.sqlite-wal", "conversation.sqlite-shm"]
                .iter()
                .any(|name| entry.file_name() == std::ffi::OsStr::new(*name)),
            "unexpected Conversation slot entry"
        );
        match regular(&entry.path()) {
            Ok(()) => {}
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(db)
}

#[cfg(all(test, unix))]
mod tests;
