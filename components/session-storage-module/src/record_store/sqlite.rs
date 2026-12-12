//! The privately admitted SQLite aggregate result log, independent of session v21.
use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

use ::record_store::{SlotWriterLease, sync_directory};
use anyhow::{Result, ensure};
use proteus_contracts::record_store::{
    AcceptedRead, AppendAccepted, ReadAccepted, RecordStoreFormat, RecordStoreInit,
    RecordStoreMode, RecordStoreReceipt,
    execution_log::{
        AggregateExecutionFact, ExecutionLogAppend, ExecutionLogBinding, ExecutionLogFold,
        ExecutionLogInit, ExecutionLogRead, ExecutionLogReadRequest, ExecutionProjection,
        ExecutionRow,
    },
};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::{
    accepted_record::{self, Append, MAX_ROWS, StoredAccepted},
    slot::LogSlot,
};
use ::record_store::sqlite_rows::{
    self as encoded_rows, PrefixRows, PrefixStatus, WRITER_JOURNAL_SCHEMA, is_writer_journal,
    payload_bytes,
};

const DATABASE: &str = "records.sqlite";
const FORMAT: &str = "sqlite-aggregate/v1";
const EXECUTION_FORMAT: &str = "sqlite-execution-log/v1";
const MAX_EXECUTION_ROWS: u64 = 2;
type AggregateRow = ExecutionRow<AggregateExecutionFact>;
/// This type is compiled only into the private build. The root belongs to the
/// launcher, never the RPC request. Its filesystem guarantees (no guest can
/// mutate it) are part of admission, not inferred from a receipt.
pub(super) struct RecordStore {
    slot: LogSlot,
    scope: Uuid,
    log_id: Uuid,
    incarnation: Uuid,
    execution: Option<ExecutionLogBinding>,
}

// This is a short local read, not a detached token or a lease on the
// current pathname. Concurrent commits do not change its historical view.
pub(super) struct ExecutionSnapshot {
    rows: encoded_rows::PinnedKeyedPrefix,
    fold: ExecutionLogFold,
}

impl ExecutionSnapshot {
    /// Consume the partial fold on error. No page returns domain records.
    pub(super) fn page(self, limit: u64) -> Result<Self> {
        ensure!(
            (1..=MAX_EXECUTION_ROWS).contains(&limit),
            "invalid execution page size"
        );
        let Self { rows, mut fold } = self;
        let rows = rows.page(limit, |sequence, row| {
            let key = operation_key(row)?;
            let bytes = payload_bytes(row, 2)?;
            fold.push(sequence, key, AggregateRow::decode(bytes)?)
        })?;
        Ok(Self { rows, fold })
    }

    pub(super) fn finish(self, expected_input_sha256: Option<&str>) -> Result<ExecutionProjection> {
        let verified = self.rows.finish()?;
        self.fold
            .finish_matching(verified.sequence(), expected_input_sha256)
    }

    fn read_all(mut self, expected_input_sha256: Option<&str>) -> Result<ExecutionProjection> {
        loop {
            let (head, seen) = self.rows.position();
            if seen == head {
                return self.finish(expected_input_sha256);
            }
            self = self.page(MAX_EXECUTION_ROWS)?;
        }
    }
}

/// Preserve literal Unix filenames, including URI delimiters and non-UTF8 bytes.
/// The caller must keep out writers and check for WAL before entering this path.
#[cfg(unix)]
fn open_checkpointed(path: &Path) -> Result<Connection> {
    use std::{fmt::Write as _, os::unix::ffi::OsStrExt as _};
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'/' | b'.' | b'_' | b'-' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => {
                uri.push(char::from(byte));
            }
            _ => write!(&mut uri, "%{byte:02X}")?,
        }
    }
    uri.push_str("?immutable=1");
    let db = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch("BEGIN DEFERRED;")?;
    Ok(db)
}

fn uuid_text_matches(id: Uuid, text: &str) -> bool {
    id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == text
}

fn operation_key(row: &rusqlite::Row<'_>) -> Result<Uuid> {
    let raw_key = row.get_ref(1)?.as_str()?;
    let key = Uuid::parse_str(raw_key)?;
    ensure!(
        !key.is_nil() && uuid_text_matches(key, raw_key),
        "invalid stored operation id"
    );
    Ok(key)
}

impl RecordStore {
    pub(super) fn bind(host_root: &Path, init: RecordStoreInit) -> Result<Self> {
        init.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            init.format == RecordStoreFormat::SqliteAggregateV1,
            "invalid RecordStore format"
        );
        Self::open(host_root, init, None, None)
    }

    pub(super) fn bind_execution(host_root: &Path, init: ExecutionLogInit) -> Result<Self> {
        init.validate()?;
        ensure!(
            init.format == RecordStoreFormat::SqliteExecutionLogV1,
            "invalid SQLite execution format"
        );
        Self::open(
            host_root,
            init.store_init(),
            Some(init.binding),
            init.admission,
        )
    }

    fn open(
        host_root: &Path,
        init: RecordStoreInit,
        execution: Option<ExecutionLogBinding>,
        admission: Option<AggregateRow>,
    ) -> Result<Self> {
        LogSlot::check_root(host_root)?;
        let log_id = init.log_id.into_uuid();
        let store = Self {
            slot: LogSlot::new(host_root, init.scope, log_id),
            scope: init.scope,
            log_id,
            incarnation: init.incarnation,
            execution,
        };
        match init.mode {
            RecordStoreMode::CreateNew => store.create(admission)?,
            RecordStoreMode::OpenExisting => {
                if store.execution.is_some() {
                    store.read_current_execution(None)?;
                } else {
                    let db = encoded_rows::open_pinned(&store.existing_path()?)?;
                    store.check_identity(&db)?;
                }
            }
        }
        Ok(store)
    }

    fn existing_path(&self) -> Result<PathBuf> {
        self.slot.check_parents(false)?;
        let slot = self.slot.path();
        super::slot::check_directory(slot, false)?;
        let path = slot.join(DATABASE);
        ensure!(
            fs::symlink_metadata(&path)?.is_file(),
            "invalid RecordStore file"
        );
        for entry in fs::read_dir(slot)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == OsStr::new(DATABASE) {
                continue;
            }
            ensure!(
                name == OsStr::new("records.sqlite-wal")
                    || name == OsStr::new("records.sqlite-shm"),
                "unexpected RecordStore slot entry"
            );
            match entry.file_type() {
                Ok(kind) => ensure!(kind.is_file(), "invalid RecordStore sidecar"),
                // SQLite may remove its own sidecars while a reader lists the slot.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(path)
    }

    fn format_tag(&self) -> &'static str {
        if self.execution.is_some() {
            EXECUTION_FORMAT
        } else {
            FORMAT
        }
    }

    fn create(&self, admission: Option<AggregateRow>) -> Result<()> {
        self.slot.prepare_create()?;
        let slot = self.slot.path();
        // The lease lives beside the slot, so it can guard initial reservation.
        let _ownership = SlotWriterLease::acquire_slot(slot)?;
        self.slot.reserve_new()?;
        let path = slot.join(DATABASE);
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path)?;
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        encoded_rows::configure_writer(&db)?;
        let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        txn.execute_batch(WRITER_JOURNAL_SCHEMA)?;
        txn.execute_batch(
            "CREATE TABLE record_store_identity (
                 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                 scope TEXT NOT NULL, log_id TEXT NOT NULL,
                 format TEXT NOT NULL, incarnation TEXT NOT NULL,
                 head INTEGER NOT NULL CHECK(head>=0)
             );",
        )?;
        txn.execute(
            "INSERT INTO record_store_identity VALUES (1,?1,?2,?3,?4,0)",
            params![
                self.scope.to_string(),
                self.log_id.to_string(),
                self.format_tag(),
                self.incarnation.to_string()
            ],
        )?;
        if let Some(binding) = self.execution {
            let row = admission.ok_or_else(|| anyhow::anyhow!("execution admission missing"))?;
            let bytes = row.encode()?;
            let mut fold = ExecutionLogFold::new(binding)?;
            fold.push(1, binding.admission.operation_id, row)?;
            ensure!(
                matches!(fold.finish(1)?, ExecutionProjection::Admitted),
                "invalid first execution fact"
            );
            // Identity and its first committed fact are visible together, or neither is.
            Self::append_row(&txn, 0, 1, binding.admission.operation_id, &bytes)?;
        }
        txn.commit()?;
        sync_directory(slot)
    }

    fn check_identity(&self, db: &Connection) -> Result<u64> {
        ensure!(is_writer_journal(db), "RecordStore journal schema mismatch");
        let mut statement = db.prepare(
            "SELECT singleton,scope,log_id,format,incarnation,head FROM record_store_identity",
        )?;
        let mut rows = statement.query([])?;
        let row = rows
            .next()?
            .ok_or_else(|| anyhow::anyhow!("RecordStore identity missing"))?;
        let (singleton, scope, log_id, format, incarnation) = (
            row.get::<_, i64>(0)?,
            row.get_ref(1)?.as_str()?,
            row.get_ref(2)?.as_str()?,
            row.get_ref(3)?.as_str()?,
            row.get_ref(4)?.as_str()?,
        );
        ensure!(
            singleton == 1
                && uuid_text_matches(self.scope, scope)
                && uuid_text_matches(self.log_id, log_id)
                && self.format_tag() == format
                && uuid_text_matches(self.incarnation, incarnation),
            "RecordStore identity mismatch"
        );
        let head = u64::try_from(row.get::<_, i64>(5)?)?;
        ensure!(rows.next()?.is_none(), "multiple RecordStore identities");
        Ok(head)
    }

    fn committed_head(&self, db: &Connection, limit: u64) -> Result<u64> {
        encoded_rows::verify_committed_head(db, self.check_identity(db)?, limit)
    }

    /// Authenticate the full contiguous prefix in one pinned transaction, even
    /// after a match. A malformed suffix is never a valid absence or a receipt.
    fn visit_prefix(
        &self,
        db: &Connection,
        limit: u64,
        mut visit: impl FnMut(u64, Uuid, &[u8]) -> Result<()>,
    ) -> Result<u64> {
        let end = self.committed_head(db, limit)?;
        let status =
            encoded_rows::visit_strict_prefix(db, end, PrefixRows::AllWithKey, |sequence, row| {
                visit(sequence, operation_key(row)?, payload_bytes(row, 2)?)
            })?;
        match status {
            PrefixStatus::Complete => {}
            PrefixStatus::InvalidSequence => anyhow::bail!("RecordStore sequence is invalid"),
            PrefixStatus::Incomplete => anyhow::bail!("incomplete RecordStore prefix"),
        }
        Ok(end)
    }

    fn scan(
        &self,
        db: &Connection,
        operation_id: Uuid,
    ) -> Result<(u64, accepted_record::AcceptedMatch)> {
        ensure!(self.execution.is_none(), "aggregate format required");
        let mut found = None;
        let end = self.visit_prefix(db, MAX_ROWS, |sequence, key, bytes| {
            let record = StoredAccepted::decode(bytes, sequence - 1)?;
            if key == operation_id {
                ensure!(found.is_none(), "duplicate stored operation id");
                found = Some((sequence, record));
            }
            Ok(())
        })?;
        Ok((end, found))
    }

    fn scan_execution(
        &self,
        db: &Connection,
        binding: ExecutionLogBinding,
        retry: Option<&[u8]>,
    ) -> Result<(ExecutionLogFold, u64)> {
        let mut fold = ExecutionLogFold::new(binding)?;
        let head = self.visit_prefix(db, MAX_EXECUTION_ROWS, |sequence, key, bytes| {
            fold.push(sequence, key, AggregateRow::decode(bytes)?)?;
            if let (2, Some(retry)) = (sequence, retry) {
                ensure!(
                    retry == bytes,
                    "execution completion retry differs from committed fact"
                );
            }
            Ok(())
        })?;
        ensure!(head >= 1, "uninitialized execution log");
        Ok((fold, head))
    }

    pub(super) fn pin_execution(&self) -> Result<ExecutionSnapshot> {
        let binding = self
            .execution
            .ok_or_else(|| anyhow::anyhow!("execution format required"))?;
        let fold = ExecutionLogFold::new(binding)?;
        let rows = encoded_rows::PinnedKeyedPrefix::open(
            &self.existing_path()?,
            MAX_EXECUTION_ROWS,
            |db| self.check_identity(db),
        )?;
        ensure!(rows.position().0 >= 1, "uninitialized execution log");
        Ok(ExecutionSnapshot { rows, fold })
    }

    /// SQLite may create WAL and SHM sidecars even for OPEN_READ_ONLY. For
    /// a fully checkpointed log, hold the existing slot's shared lock for the
    /// entire short read. A live writer or WAL must use a normal SQLite view.
    fn read_current_execution(&self, expected: Option<&str>) -> Result<ExecutionProjection> {
        #[cfg(unix)]
        if let Ok(_reader) = ::record_store::ExistingSlotLock::take(self.slot.path(), false) {
            let path = self.existing_path()?;
            if !self.slot.path().join("records.sqlite-wal").try_exists()? {
                let binding = self
                    .execution
                    .ok_or_else(|| anyhow::anyhow!("execution format required"))?;
                let db = open_checkpointed(&path)?;
                let (fold, head) = self.scan_execution(&db, binding, None)?;
                return fold.finish_matching(head, expected);
            }
        }
        self.pin_execution()?.read_all(expected)
    }

    pub(super) fn read_execution(
        &self,
        request: &ExecutionLogReadRequest,
    ) -> Result<ExecutionLogRead> {
        let binding = self
            .execution
            .ok_or_else(|| anyhow::anyhow!("execution format required"))?;
        request.validate()?;
        ensure!(
            request.operation_id == binding.completion.operation_id,
            "wrong completion operation"
        );
        self.read_current_execution(request.expected_input_sha256.as_deref())?
            .into_read()
    }

    pub(super) fn accepted(&self, request: ReadAccepted) -> Result<AcceptedRead> {
        request.validate().map_err(anyhow::Error::msg)?;
        let db = encoded_rows::open_pinned(&self.existing_path()?)?;
        let (_, found) = self.scan(&db, request.operation_id)?;
        Ok(accepted_record::read_status(request.operation_id, found))
    }

    pub(super) fn append_accepted(&self, request: AppendAccepted) -> Result<RecordStoreReceipt> {
        request.validate().map_err(anyhow::Error::msg)?;
        let (_ownership, mut db) = self.writer()?;
        let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (head, existing) = self.scan(&txn, request.operation_id)?;
        let (bytes, receipt) = match accepted_record::decide_append(request, head, existing)? {
            Append::Retry(receipt) => return Ok(receipt),
            Append::Write { bytes, receipt } => (bytes, receipt),
        };
        Self::append_row(&txn, head, receipt.sequence, receipt.operation_id, &bytes)?;
        txn.commit()?;
        Ok(receipt)
    }

    pub(super) fn append_execution(
        &self,
        request: ExecutionLogAppend,
    ) -> Result<RecordStoreReceipt> {
        let binding = self
            .execution
            .ok_or_else(|| anyhow::anyhow!("execution format required"))?;
        ensure!(
            request.expected_sequence == 1
                && request.row.operation_id == binding.completion.operation_id,
            "invalid completion precondition"
        );
        let bytes = request.row.encode()?;
        let (_ownership, mut db) = self.writer()?;
        let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut fold, head) = self.scan_execution(&txn, binding, Some(&bytes))?;
        if head == 1 {
            fold.push(2, binding.completion.operation_id, request.row)?;
        }
        let ExecutionProjection::Accepted(receipt) = fold.finish(2)? else {
            anyhow::bail!("completion did not produce a verified result");
        };
        if head == 1 {
            Self::append_row(&txn, head, 2, receipt.operation_id, &bytes)?;
            txn.commit()?;
        }
        Ok(receipt)
    }

    fn writer(&self) -> Result<(SlotWriterLease, Connection)> {
        self.existing_path()?;
        let ownership = SlotWriterLease::acquire_slot(self.slot.path())?;
        let db =
            Connection::open_with_flags(self.existing_path()?, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        self.check_identity(&db)?;
        encoded_rows::configure_writer(&db)?;
        Ok((ownership, db))
    }

    fn append_row(
        txn: &Transaction<'_>,
        head: u64,
        sequence: u64,
        operation: Uuid,
        bytes: &[u8],
    ) -> Result<()> {
        encoded_rows::insert_next(txn, sequence, &operation.to_string(), bytes)?;
        ensure!(
            txn.execute(
                "UPDATE record_store_identity SET head=?1 WHERE singleton=1 AND head=?2",
                params![i64::try_from(sequence)?, i64::try_from(head)?]
            )? == 1,
            "RecordStore committed head moved"
        );
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[test]
fn neither_a_partial_prefix_nor_a_missing_file_is_verified_absence() {
    use proteus_contracts::record_store::{AggregateCandidate, AggregateResult, LogId};

    let root = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();

    let init = RecordStoreInit {
        scope: Uuid::from_u128(5),
        log_id: LogId::from_uuid(Uuid::from_u128(6)),
        incarnation: Uuid::from_u128(7),
        format: RecordStoreFormat::SqliteAggregateV1,
        mode: RecordStoreMode::CreateNew,
    };
    let store = RecordStore::bind(root.path(), init).unwrap();
    let receipt = AggregateCandidate {
        schema_version: 1,
        contract: "aggregate/v1".into(),
        input_sha256: "0".repeat(64),
        result: AggregateResult {
            count: 1,
            sum: 3,
            min: 3,
            max: 3,
        },
    };
    let append = |expected_sequence, operation_id| AppendAccepted {
        operation_id: Uuid::from_u128(operation_id),
        expected_sequence,
        accepted: receipt.clone(),
    };
    let first = append(0, 9);
    let read = ReadAccepted {
        operation_id: first.operation_id,
    };
    assert_eq!(
        store.accepted(read).unwrap(),
        AcceptedRead::VerifiedAbsent {}
    );
    assert_eq!(store.append_accepted(first).unwrap().sequence, 1);
    assert_eq!(store.append_accepted(append(1, 10)).unwrap().sequence, 2);

    let path = store.existing_path().unwrap();
    let db = Connection::open(&path).unwrap();
    let payload: Vec<u8> = db
        .query_row("SELECT payload FROM journal WHERE sequence=2", [], |r| {
            r.get(0)
        })
        .unwrap();
    // Synthetic corruption in this temporary fixture only.
    db.execute(
        "UPDATE journal SET payload=?1 WHERE sequence=2",
        [b"invalid bytes".as_slice()],
    )
    .unwrap();
    assert!(store.accepted(read).is_err());
    assert!(
        store
            .accepted(ReadAccepted {
                operation_id: Uuid::from_u128(12)
            })
            .is_err()
    );
    assert!(store.append_accepted(append(2, 11)).is_err());
    db.execute("UPDATE journal SET payload=?1 WHERE sequence=2", [payload])
        .unwrap();
    db.execute("DELETE FROM journal WHERE sequence=2", [])
        .unwrap();
    assert!(store.accepted(read).is_err());
    assert!(store.append_accepted(append(1, 11)).is_err());
    drop(db);

    let detached_path = path.with_extension("fixture-moved");
    fs::rename(&path, &detached_path).unwrap();
    assert!(store.accepted(read).is_err());
    assert!(store.append_accepted(append(0, 9)).is_err());
    assert!(!path.exists());
}

#[cfg(all(test, unix))]
#[test]
fn execution_head_and_completion_are_committed_together_and_cold_reads_verify_the_prefix() {
    use proteus_contracts::record_store::{
        AggregateCandidate, AggregateResult, LogId,
        execution_log::{AggregateImplementation, ExecutionLogVersion, ExpectedRowIdentity},
    };
    use std::os::unix::fs::PermissionsExt;
    let id = Uuid::from_u128;
    let root = tempfile::Builder::new()
        .prefix("storage %20 ?#")
        .tempdir()
        .unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let binding = ExecutionLogBinding {
        log_id: LogId::from_uuid(id(1)),
        execution_id: serde_json::from_value(serde_json::json!(id(2))).unwrap(),
        generation: id(3),
        admission: ExpectedRowIdentity {
            record_id: id(4),
            operation_id: id(5),
        },
        completion: ExpectedRowIdentity {
            record_id: id(6),
            operation_id: id(7),
        },
    };
    let row = |sequence, ids: ExpectedRowIdentity, fact| AggregateRow {
        schema: ExecutionLogVersion::V1,
        log_id: binding.log_id,
        execution_id: binding.execution_id,
        generation: binding.generation,
        record_id: ids.record_id,
        operation_id: ids.operation_id,
        sequence,
        fact,
    };
    let digest = "a".repeat(64);
    let admission = row(
        1,
        binding.admission,
        AggregateExecutionFact::Admitted {
            completion: binding.completion,
            implementation: AggregateImplementation::Fold,
            input_sha256: digest.clone(),
            count: 1,
        },
    );
    let init = |mode, admission| ExecutionLogInit {
        scope: id(8),
        binding,
        format: RecordStoreFormat::SqliteExecutionLogV1,
        mode,
        admission,
    };
    let append = |value: i32| ExecutionLogAppend {
        expected_sequence: 1,
        row: row(
            2,
            binding.completion,
            AggregateExecutionFact::ResultAccepted {
                admission_record: binding.admission.record_id,
                candidate: AggregateCandidate {
                    schema_version: 1,
                    contract: "aggregate/v1".into(),
                    input_sha256: digest.clone(),
                    result: AggregateResult {
                        count: 1,
                        sum: i64::from(value),
                        min: value,
                        max: value,
                    },
                },
            },
        ),
    };
    let read = ExecutionLogReadRequest {
        operation_id: binding.completion.operation_id,
        expected_input_sha256: None,
    };
    let changed = ExecutionLogReadRequest {
        operation_id: read.operation_id,
        expected_input_sha256: Some("b".repeat(64)),
    };
    let open =
        || RecordStore::bind_execution(root.path(), init(RecordStoreMode::OpenExisting, None));
    let store = RecordStore::bind_execution(
        root.path(),
        init(RecordStoreMode::CreateNew, Some(admission)),
    )
    .unwrap();
    assert!(matches!(
        open().unwrap().read_execution(&read).unwrap(),
        ExecutionLogRead::Unconfirmed {}
    ));
    assert_eq!(
        open().unwrap().read_execution(&changed).unwrap(),
        ExecutionLogRead::InputConflict {}
    );
    // Initial cold reads leave the checkpointed log entirely untouched.
    let slot = store.slot.path();
    assert_eq!(fs::read_dir(slot).unwrap().count(), 1);
    let original = fs::read(slot.join(DATABASE)).unwrap();
    let _ = open().unwrap().read_execution(&read).unwrap();
    assert_eq!(fs::read_dir(slot).unwrap().count(), 1);
    assert_eq!(fs::read(slot.join(DATABASE)).unwrap(), original);

    // The writer already holds the exclusive lease. Opening a shared reader
    // must still work, using a pinned read rather than immutable SQLite.
    {
        let (_lease, mut writer) = store.writer().unwrap();
        let txn = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        txn.execute("UPDATE record_store_identity SET head=2", [])
            .unwrap();
        assert!(matches!(
            open().unwrap().read_execution(&read).unwrap(),
            ExecutionLogRead::Unconfirmed {}
        ));
        txn.rollback().unwrap();
    }
    let mut old = init(RecordStoreMode::OpenExisting, None).store_init();
    old.format = RecordStoreFormat::SqliteAggregateV1;
    assert!(RecordStore::bind(root.path(), old).is_err());

    let db = Connection::open(store.existing_path().unwrap()).unwrap();
    // Interrupt between inserting the completion and advancing the committed head.
    db.execute_batch(
        "CREATE TRIGGER stop_head BEFORE UPDATE OF head ON record_store_identity
        WHEN NEW.head=2 BEGIN SELECT RAISE(ABORT,'stop at head'); END;",
    )
    .unwrap();
    assert!(store.append_execution(append(10)).is_err());
    assert!(matches!(
        open().unwrap().read_execution(&read).unwrap(),
        ExecutionLogRead::Unconfirmed {}
    ));
    db.execute_batch("DROP TRIGGER stop_head").unwrap();

    // Both read connections must be pinned before the real write completes.
    // One has not requested any page; the other has not authenticated EOF.
    let dormant = store.pin_execution().unwrap();
    let active = store.pin_execution().unwrap().page(1).unwrap();
    assert_eq!(dormant.rows.position(), (1, 0));
    assert_eq!(active.rows.position(), (1, 1));
    let receipt = store.append_execution(append(10)).unwrap();
    assert_eq!(receipt.sequence, 2);
    // The two old snapshots prevent checkpointing. New reads must see the
    // completion in the WAL even while the main file still shows admission.
    assert!(fs::metadata(slot.join("records.sqlite-wal")).unwrap().len() > 0);
    assert!(matches!(open().unwrap().read_execution(&read).unwrap(),
        ExecutionLogRead::VerifiedAccepted { receipt: confirmed } if confirmed == receipt));
    assert_eq!(
        dormant.page(1).unwrap().finish(None).unwrap(),
        ExecutionProjection::Admitted
    );
    let active = active.page(1).unwrap();
    assert_eq!(active.rows.position(), (1, 1));
    assert_eq!(active.finish(None).unwrap(), ExecutionProjection::Admitted);

    let current = store.pin_execution().unwrap().page(1).unwrap();
    assert_eq!(current.rows.position(), (2, 1));
    assert!(
        store
            .pin_execution()
            .unwrap()
            .page(1)
            .unwrap()
            .finish(None)
            .is_err()
    );
    assert_eq!(
        current.page(1).unwrap().finish(None).unwrap(),
        ExecutionProjection::Accepted(receipt.clone())
    );
    assert_eq!(
        open().unwrap().append_execution(append(10)).unwrap(),
        receipt
    );
    assert!(open().unwrap().append_execution(append(11)).is_err());
    assert!(matches!(open().unwrap().read_execution(&read).unwrap(),
        ExecutionLogRead::VerifiedAccepted { receipt: confirmed } if confirmed == receipt));

    assert_eq!(
        open().unwrap().read_execution(&changed).unwrap(),
        ExecutionLogRead::InputConflict {}
    );

    // Logical changes in a different transaction are not changes to the
    // old SQLite view. Newly opened readers must still fail closed.
    let original: Vec<u8> = db
        .query_row("SELECT payload FROM journal WHERE sequence=2", [], |r| {
            r.get(0)
        })
        .unwrap();
    // A change *within* the pinned head distinguishes a true pre-page pin
    // from merely saving the head while leaving the read transaction lazy.
    let historical = store.pin_execution().unwrap();
    db.execute(
        "UPDATE journal SET payload=?1 WHERE sequence=2",
        [b"invalid execution fact".as_slice()],
    )
    .unwrap();
    assert!(store.read_execution(&read).is_err());
    // Never let the changed input hide a corrupt committed prefix.
    assert!(store.read_execution(&changed).is_err());
    assert!(open().is_err());
    assert_eq!(
        historical
            .page(1)
            .unwrap()
            .page(1)
            .unwrap()
            .finish(None)
            .unwrap(),
        ExecutionProjection::Accepted(receipt.clone())
    );
    db.execute("UPDATE journal SET payload=?1 WHERE sequence=2", [original])
        .unwrap();

    let original_generation = binding.generation.to_string();
    let historical = store.pin_execution().unwrap().page(1).unwrap();
    db.execute(
        "UPDATE record_store_identity SET incarnation=?1",
        [id(99).to_string()],
    )
    .unwrap();
    assert!(store.pin_execution().is_err());
    assert!(open().is_err());
    assert_eq!(
        historical.page(1).unwrap().finish(None).unwrap(),
        ExecutionProjection::Accepted(receipt)
    );
    db.execute(
        "UPDATE record_store_identity SET incarnation=?1",
        [original_generation],
    )
    .unwrap();

    db.execute("DELETE FROM journal WHERE sequence=1", [])
        .unwrap();
    assert!(store.read_execution(&read).is_err());
    assert!(store.append_execution(append(10)).is_err());
    assert!(open().is_err());
    db.execute_batch("DELETE FROM journal; UPDATE record_store_identity SET head=0")
        .unwrap();
    assert!(open().is_err());
}
