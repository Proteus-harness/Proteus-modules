//! Native RecordStore proof, deliberately absent from production interfaces.
//! The host here is the test fixture's own temporary root and admitted scope.
use std::{
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    io::{create_dir_all_durable, sha256_hex, sync_directory},
    lease::SessionWriteOwnership,
};
use ::record_store::sqlite_rows::{self as encoded_rows, WRITER_JOURNAL_SCHEMA, payload_bytes};

const FORMAT: &str = "sqlite-aggregate-receipt/v1";
const MAX_PROOF_ROWS: u64 = 16;
const MAX_RECEIPT_BYTES: usize = 512;
const CHILD_TEST: &str = "backend::sqlite::record_store_proof::record_store_child";
const CHILD_MODE: &str = "PROTEUS_RECORD_STORE_PROOF_MODE";
const RESULT_KEY: Uuid = Uuid::from_u128(0x401);
const VALUES: &[i32] = &[5, -4, 10, 0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LogId(Uuid);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Primary,
    Other,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy)]
struct SlotIdentity {
    scope: Scope,
    log: LogId,
    generation: Uuid,
    format: &'static str,
}

fn identity(scope: Scope) -> SlotIdentity {
    SlotIdentity {
        scope,
        log: LogId(Uuid::from_u128(0x402)),
        generation: Uuid::from_u128(0x403),
        format: FORMAT,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AggregateResult {
    count: u64,
    sum: i64,
    minimum: i32,
    maximum: i32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    operation: String,
    expected_sequence: u64,
    input_sha256: String,
    result: AggregateResult,
}

impl Receipt {
    fn validate(&self) -> Result<()> {
        let r = &self.result;
        ensure!(
            self.operation == "aggregate/v1"
                && (1..=64).contains(&r.count)
                && r.minimum >= -1_000_000
                && r.maximum <= 1_000_000
                && r.minimum <= r.maximum
                && (i64::from(r.minimum) * r.count as i64..=i64::from(r.maximum) * r.count as i64)
                    .contains(&r.sum)
                && self.input_sha256.len() == 64
                && self
                    .input_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid aggregate receipt"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ack {
    record_id: Uuid,
    sequence: u64,
    bytes: Vec<u8>,
}

struct VerifiedSlot {
    identity: SlotIdentity,
    dirs: [PathBuf; 3],
}

impl VerifiedSlot {
    fn new(host_root: &Path, admitted_scope: Scope, identity: SlotIdentity) -> Result<Self> {
        ensure!(identity.scope == admitted_scope, "wrong host scope");
        ensure!(identity.format == FORMAT, "wrong host record format");
        ensure!(
            !identity.log.0.is_nil() && !identity.generation.is_nil(),
            "invalid slot identity"
        );
        let namespace = host_root.canonicalize()?.join("aggregate-record-proof");
        let owner = namespace.join(identity.scope.name());
        let journal = owner.join(identity.log.0.to_string());
        Ok(Self {
            identity,
            dirs: [namespace, owner, journal],
        })
    }

    fn dir(&self) -> &Path {
        &self.dirs[2]
    }

    // The temporary root is host-private and not concurrently writable by
    // guests. Refuse aliases in the declared fixture path even inside that root.
    fn checked_path(&self, creating: bool) -> Result<PathBuf> {
        for dir in &self.dirs {
            match fs::symlink_metadata(dir) {
                Ok(meta) => ensure!(meta.is_dir(), "record proof slot is not a directory"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && creating => {}
                Err(error) => return Err(error.into()),
            }
        }
        let path = self.dir().join("records.sqlite");
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(meta.is_file(), "record proof file is not regular"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && creating => {}
            Err(error) => return Err(error.into()),
        }
        Ok(path)
    }

    fn create(&self) -> Result<()> {
        self.checked_path(true)?;
        create_dir_all_durable(self.dir())?;
        let _ownership = SessionWriteOwnership::acquire_slot(self.dir())?;
        let path = self.checked_path(true)?;
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        let mut db = Connection::open(path)?;
        encoded_rows::configure_writer(&db)?;
        let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        txn.execute_batch(WRITER_JOURNAL_SCHEMA)?;
        txn.execute_batch(
            "CREATE TABLE aggregate_identity (
                 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                 scope TEXT NOT NULL, log_id TEXT NOT NULL,
                 format TEXT NOT NULL, generation TEXT NOT NULL
             );",
        )?;
        let id = self.identity;
        txn.execute(
            "INSERT INTO aggregate_identity VALUES (1, ?1, ?2, ?3, ?4)",
            params![
                id.scope.name(),
                id.log.0.to_string(),
                id.format,
                id.generation.to_string()
            ],
        )?;
        txn.commit()?;
        sync_directory(self.dir())
    }

    fn check_identity(&self, db: &Connection) -> Result<()> {
        let observed: (String, String, String, String) = db.query_row(
            "SELECT scope,log_id,format,generation FROM aggregate_identity WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let id = self.identity;
        ensure!(
            observed
                == (
                    id.scope.name().into(),
                    id.log.0.to_string(),
                    id.format.into(),
                    id.generation.to_string()
                ),
            "aggregate log identity mismatch"
        );
        Ok(())
    }

    /// Check the whole pinned prefix even after a matching RecordId.
    fn scan(&self, db: &Connection, wanted: Uuid) -> Result<(u64, Option<Ack>)> {
        self.check_identity(db)?;
        let end = encoded_rows::max_sequence(db)?;
        ensure!(end <= MAX_PROOF_ROWS, "aggregate proof row limit");
        let mut crossings =
            db.prepare("SELECT sequence,record_id,payload FROM journal ORDER BY sequence")?;
        let mut rows = crossings.query([])?;
        let mut seen = 0;
        let mut found = None;
        while let Some(row) = rows.next()? {
            let seq: u64 = u64::try_from(row.get::<_, i64>(0)?)?;
            ensure!(seq == seen + 1 && seq <= end, "invalid aggregate sequence");
            let raw_id: &str = row.get_ref(1)?.as_str()?;
            let record_id = Uuid::parse_str(raw_id)?;
            ensure!(
                !record_id.is_nil() && record_id.to_string() == raw_id,
                "invalid aggregate record id"
            );
            let bytes = payload_bytes(row, 2)?;
            ensure!(
                bytes.len() <= MAX_RECEIPT_BYTES,
                "aggregate receipt too large"
            );
            let receipt: Receipt = serde_json::from_slice(bytes)?;
            receipt.validate()?;
            ensure!(
                receipt.expected_sequence == seen && serde_json::to_vec(&receipt)? == bytes,
                "invalid aggregate receipt encoding or extent"
            );
            if wanted == record_id {
                found = Some(Ack {
                    record_id,
                    sequence: seq,
                    bytes: bytes.to_vec(),
                });
            }
            seen = seq;
        }
        ensure!(seen == end, "incomplete aggregate prefix");
        Ok((end, found))
    }

    fn status(&self, id: Uuid) -> Result<(u64, Option<Ack>)> {
        let path = self.checked_path(false)?;
        let db = encoded_rows::open_pinned(&path)?;
        self.scan(&db, id)
    }

    fn writer(&self) -> Result<Writer<'_>> {
        self.checked_path(false)?;
        let ownership = SessionWriteOwnership::acquire_slot(self.dir())?;
        let path = self.checked_path(false)?;
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        self.check_identity(&db)?;
        encoded_rows::configure_writer(&db)?;
        Ok(Writer {
            slot: self,
            db,
            _ownership: ownership,
        })
    }
}

// No freely reusable lease token: this opaque capability owns the live file lock.
// Drop closes SQLite before releasing the lock; after death the process cannot reuse it.
struct Writer<'a> {
    slot: &'a VerifiedSlot,
    db: Connection,
    _ownership: SessionWriteOwnership,
}

impl Writer<'_> {
    fn append(
        &mut self,
        id: Uuid,
        receipt: &Receipt,
        before_commit: impl FnOnce() -> Result<()>,
    ) -> Result<Ack> {
        ensure!(!id.is_nil(), "missing aggregate record id");
        receipt.validate()?;
        let bytes = serde_json::to_vec(receipt)?;
        ensure!(
            bytes.len() <= MAX_RECEIPT_BYTES,
            "aggregate receipt too large"
        );
        let txn = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (head, previous) = self.slot.scan(&txn, id)?;
        if let Some(ack) = previous {
            ensure!(ack.bytes == bytes, "aggregate receipt retry conflict");
            return Ok(ack);
        }
        ensure!(
            head < MAX_PROOF_ROWS && receipt.expected_sequence == head,
            "aggregate append revision conflict"
        );
        let sequence = head + 1;
        encoded_rows::insert_next(&txn, sequence, &id.to_string(), &bytes)?;
        before_commit()?;
        txn.commit()?;
        Ok(Ack {
            record_id: id,
            sequence,
            bytes,
        })
    }
}

fn make_receipt(result: AggregateResult) -> Receipt {
    Receipt {
        operation: "aggregate/v1".to_owned(),
        expected_sequence: 0,
        input_sha256: sha256_hex(&serde_json::to_vec(VALUES).unwrap()),
        result,
    }
}

fn expected() -> AggregateResult {
    AggregateResult {
        count: 4,
        sum: 11,
        minimum: -4,
        maximum: 10,
    }
}

// A test side channel counts actual pure computation entries. Marker contains
// no result/input, and is not read by the adapter, so cannot reconstruct an ACK.
fn compute_fixture(root: &Path) -> Result<Receipt> {
    ensure!(
        (1..=64).contains(&VALUES.len()) && VALUES.iter().all(|value| value.abs() <= 1_000_000),
        "invalid fixture input"
    );
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join("ran-aggregate"))?;
    Ok(make_receipt(AggregateResult {
        count: VALUES.len() as u64,
        sum: VALUES.iter().map(|v| i64::from(*v)).sum(),
        minimum: *VALUES.iter().min().unwrap(),
        maximum: *VALUES.iter().max().unwrap(),
    }))
}

fn pause(root: &Path, kind: &str) -> Result<()> {
    fs::write(
        root.join(format!("checkpoint-{kind}")),
        std::process::id().to_string(),
    )?;
    loop {
        thread::park();
    }
}

#[test]
fn record_store_child() -> Result<()> {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        return Ok(());
    };
    let root = std::env::current_dir()?;
    let slot = VerifiedSlot::new(&root, Scope::Primary, identity(Scope::Primary))?;
    match mode.as_str() {
        "post" | "pre" => {
            let mut writer = slot.writer()?;
            let receipt = compute_fixture(&root)?;
            let not_delivered = writer.append(RESULT_KEY, &receipt, || {
                if mode == "pre" {
                    pause(&root, "pre")
                } else {
                    Ok(())
                }
            })?;
            // "post" can only reach this marker after the transaction committed.
            pause(&root, "post")?;
            // This is the outward success boundary, unreachable while paused.
            println!("PROOF_ACK {}", serde_json::to_string(&not_delivered)?);
        }
        "cold-post" => {
            let (head, ack) = slot.status(RESULT_KEY)?;
            let ack = ack.context("committed aggregate missing after process death")?;
            ensure!(
                head == 1 && ack.sequence == 1 && ack.record_id == RESULT_KEY,
                "bad recovered ACK"
            );
            let receipt: Receipt = serde_json::from_slice(&ack.bytes)?;
            ensure!(
                receipt.result == expected(),
                "wrong stored aggregate result"
            );
            ensure!(
                ack.bytes == serde_json::to_vec(&make_receipt(expected()))?,
                "unexpected ACK bytes"
            );
            let mut writer = slot.writer()?;
            ensure!(
                writer.append(RESULT_KEY, &receipt, || unreachable!(
                    "duplicate ran the write"
                ))? == ack,
                "deduplicated ACK changed"
            );

            let mut conflict = make_receipt(expected());
            conflict.input_sha256 = sha256_hex(b"different typed input");
            ensure!(
                writer
                    .append(RESULT_KEY, &conflict, || unreachable!())
                    .is_err(),
                "conflicting receipt accepted"
            );
            conflict = make_receipt(expected());
            conflict.expected_sequence = 1;
            ensure!(
                writer
                    .append(RESULT_KEY, &conflict, || unreachable!())
                    .is_err(),
                "conflicting boundary accepted"
            );
            conflict = make_receipt(expected());
            conflict.result.sum += 1;
            ensure!(
                writer
                    .append(RESULT_KEY, &conflict, || unreachable!())
                    .is_err(),
                "conflicting result accepted"
            );
            ensure!(
                slot.status(RESULT_KEY)? == (1, Some(ack.clone())),
                "retry added a record"
            );
            println!("PROOF_ACK {}", serde_json::to_string(&ack)?);
        }
        "cold-pre" => {
            ensure!(
                slot.status(RESULT_KEY)? == (0, None),
                "uncommitted aggregate survived"
            );
            let _writer = slot.writer()?;
            println!("PROOF_EMPTY");
        }
        _ => anyhow::bail!("unknown internal RecordStore proof mode"),
    }
    Ok(())
}

struct FixtureChild(Child);

impl Drop for FixtureChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn spawn(root: &Path, mode: &str) -> Result<FixtureChild> {
    Ok(FixtureChild(
        Command::new(std::env::current_exe()?)
            .args(["--exact", CHILD_TEST, "--nocapture"])
            .env(CHILD_MODE, mode)
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?,
    ))
}

fn report(child: &mut FixtureChild) -> Result<String> {
    let stdout = child.0.stdout.take().context("missing fixture stdout")?;
    let mut output = String::new();
    stdout.take(8192).read_to_string(&mut output)?;
    Ok(output)
}

fn wait_for(mut probe: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !probe()? {
        ensure!(
            Instant::now() < deadline,
            "RecordStore proof child timed out"
        );
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn sqlite_receipt_survives_killed_writer_and_never_returns_uncommitted_result() -> Result<()> {
    for checkpoint in ["post", "pre"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let id = identity(Scope::Primary);
        let slot = VerifiedSlot::new(root, Scope::Primary, id)?;
        slot.create()?;

        let mut first = spawn(root, checkpoint)?;
        let marker = root.join(format!("checkpoint-{checkpoint}"));
        let first_pid = first.0.id();
        wait_for(|| {
            ensure!(
                first.0.try_wait()?.is_none(),
                "first child exited before kill checkpoint"
            );
            // Ignore a zero-length marker during the brief write syscall.
            Ok(fs::read_to_string(&marker).ok().as_deref() == Some(first_pid.to_string().as_str()))
        })?;
        // Only the spawned fixture process is terminated. Its held slot lock
        // also guards against treating a falsely signalled exit as proof.
        ensure!(
            slot.writer().is_err(),
            "second writer admitted before first died"
        );
        let before_kill = slot.status(RESULT_KEY)?;
        ensure!(
            before_kill.0 == u64::from(checkpoint == "post"),
            "read-only observer saw the wrong transaction state before death"
        );
        first.0.kill()?;
        let killed = first.0.wait()?;
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            ensure!(
                killed.signal() == Some(9),
                "did not kill the spawned fixture"
            );
        }
        #[cfg(not(unix))]
        ensure!(!killed.success(), "did not kill the spawned fixture");
        ensure!(
            !report(&mut first)?.contains("PROOF_ACK "),
            "first process sent an ACK before it died"
        );

        let mut cold = spawn(root, &format!("cold-{checkpoint}"))?;
        ensure!(cold.0.id() != first_pid, "cold child PID not distinct");
        wait_for(|| match cold.0.try_wait()? {
            Some(status) => {
                ensure!(status.success(), "cold process rejected witness");
                Ok(true)
            }
            None => Ok(false),
        })?;
        let output = report(&mut cold)?;
        let ack = output
            .lines()
            .find_map(|line| line.split_once("PROOF_ACK ").map(|(_, value)| value));
        if checkpoint == "post" {
            let ack: Ack = serde_json::from_str(ack.context("missing recovered child ACK")?)?;
            ensure!(
                before_kill == (1, Some(ack.clone())) && slot.status(RESULT_KEY)? == (1, Some(ack)),
                "observer, restarted process, and actual journal differ"
            );
        } else {
            ensure!(
                ack.is_none()
                    && output.contains("PROOF_EMPTY")
                    && slot.status(RESULT_KEY)? == (0, None),
                "uncommitted result appeared after restart"
            );
        }
        ensure!(
            root.join("ran-aggregate").metadata()?.len() == 0,
            "original computation marker changed"
        );
        ensure!(!root.join("sessions").exists(), "fixture created a session");
        ensure!(
            VerifiedSlot::new(root, Scope::Other, id).is_err(),
            "wrong scope accepted"
        );
        let other = VerifiedSlot::new(root, Scope::Other, identity(Scope::Other))?;
        ensure!(
            other.status(RESULT_KEY).is_err() && !other.dir().exists(),
            "foreign lookup created a slot"
        );
        ensure!(
            VerifiedSlot::new(
                root,
                Scope::Primary,
                SlotIdentity {
                    format: "jsonl",
                    ..id
                }
            )
            .is_err(),
            "foreign format accepted"
        );
        let stale = VerifiedSlot::new(
            root,
            Scope::Primary,
            SlotIdentity {
                generation: Uuid::from_u128(1),
                ..id
            },
        )?;
        ensure!(
            stale.status(RESULT_KEY).is_err() && stale.writer().is_err(),
            "wrong generation accepted"
        );
        assert_eq!(slot.status(RESULT_KEY)?.0, u64::from(checkpoint == "post"));
        println!(
            "RecordStore proof {checkpoint}: killed {first_pid}, cold {}, rows {}",
            cold.0.id(),
            slot.status(RESULT_KEY)?.0
        );
    }
    Ok(())
}

#[test]
fn foreign_stored_identity_is_rejected_at_the_same_slot() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let slot = VerifiedSlot::new(temp.path(), Scope::Primary, identity(Scope::Primary))?;
    slot.create()?;
    let receipt = make_receipt(expected());
    let ack = slot.writer()?.append(RESULT_KEY, &receipt, || Ok(()))?;
    let path = slot.checked_path(false)?;
    let db = Connection::open(path.clone())?;
    for (field, foreign) in [("scope", "other"), ("format", "unknown")] {
        // Fixed fixture column names; the worker has no API for mutating identity.
        let original: String = db.query_row(
            &format!("SELECT {field} FROM aggregate_identity"),
            [],
            |row| row.get(0),
        )?;
        db.execute(
            &format!("UPDATE aggregate_identity SET {field}=?1"),
            [foreign],
        )?;
        ensure!(
            slot.status(RESULT_KEY).is_err() && slot.writer().is_err(),
            "foreign stored identity accepted on the original path"
        );
        db.execute(
            &format!("UPDATE aggregate_identity SET {field}=?1"),
            [original],
        )?;
        ensure!(
            slot.status(RESULT_KEY)? == (1, Some(ack.clone())),
            "original receipt changed"
        );
    }
    drop(db);

    // Deliberately present the one temporary file under the legacy basename.
    // Its real v21 reader must reject it, not repair/adopt it as an empty history.
    let legacy_name = slot.dir().join(super::SQLITE_JOURNAL_FILE);
    fs::rename(&path, &legacy_name)?;
    let error = super::open_source(slot.dir(), proteus_contracts::domain::new_session_id())
        .err()
        .context("v21 reader adopted a detached record")?;
    ensure!(
        error.to_string().contains("journal_identity"),
        "unexpected v21 identity error: {error}"
    );
    fs::rename(&legacy_name, &path)?;
    ensure!(
        slot.status(RESULT_KEY)? == (1, Some(ack)),
        "read rejection modified durable receipt"
    );
    Ok(())
}
