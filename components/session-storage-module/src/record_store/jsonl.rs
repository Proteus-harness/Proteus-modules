//! Private aggregate log. Never discover it through the session store or select
//! its representation from filenames. The launcher owns the whole private root.
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Mutex,
};

use ::record_store::{
    ExistingSlotLock, SlotWriterLease, check_same_lock, ownership_path, regular_unique,
    sealed_jsonl::{FrameView, RecordFile, SealBinding, SealedLayout},
};
use anyhow::{Context, Result, ensure};
use proteus_contracts::record_store::{
    AcceptedRead, AppendAccepted, ReadAccepted, RecordStoreFormat, RecordStoreInit,
    RecordStoreMode, RecordStoreReceipt,
    execution_log::{
        AggregateExecutionFact, ExecutionLogAppend, ExecutionLogBinding, ExecutionLogFold,
        ExecutionLogInit, ExecutionLogRead, ExecutionLogReadRequest, ExecutionProjection,
        ExecutionRow,
    },
};
use uuid::Uuid;

use super::{
    accepted_record::{self, Append, StoredAccepted},
    slot::LogSlot,
};

// Includes the canonical 1024-byte receipt, UUID key and envelope.
const LAYOUT: SealedLayout = SealedLayout::new(
    "jsonl-aggregate/v1",
    "records.jsonl",
    accepted_record::MAX_ROWS,
    1280,
);

// The same reserved slot/name, but the authenticated header selects a
// different domain. Never infer the codec from the contents or file name.
const EXECUTION_ROWS: usize = 2;
const EXECUTION_LAYOUT: SealedLayout = SealedLayout::new(
    "jsonl-execution-log/v1",
    "records.jsonl",
    EXECUTION_ROWS as u64,
    1280,
);

type FactRow = ExecutionRow<AggregateExecutionFact>;

fn fold_frame(fold: &mut ExecutionLogFold, frame: FrameView<'_>) -> Result<()> {
    fold.push(frame.sequence, frame.key, FactRow::decode(frame.body)?)
}

fn verified_projection(
    fold: ExecutionLogFold,
    head: u64,
    expected_input_sha256: Option<&str>,
) -> Result<ExecutionLogRead> {
    match fold.finish_matching(head, expected_input_sha256)? {
        ExecutionProjection::Empty => anyhow::bail!("ExecutionLog admission not confirmed"),
        ExecutionProjection::Admitted => Ok(ExecutionLogRead::Unconfirmed {}),
        ExecutionProjection::Accepted(receipt) => {
            Ok(ExecutionLogRead::VerifiedAccepted { receipt })
        }
    }
}

fn decode_body(frame: FrameView<'_>) -> Result<StoredAccepted> {
    StoredAccepted::decode(frame.body, frame.sequence - 1)
}

fn validate_body(frame: FrameView<'_>) -> Result<()> {
    decode_body(frame).map(drop)
}

pub(super) struct JsonlRecordStore {
    slot: LogSlot,
    identity: SealBinding,
    execution: Option<ExecutionLogBinding>,
    writer: Mutex<Option<Writer>>,
}

/// A short shared lease protects each admission/page, not the gap between
/// them. Retain unleased directory/lock descriptors so inode reuse cannot
/// disguise a retired slot; the RecordFile itself pins the record inode.
pub(super) struct ExecutionSnapshot<'a> {
    store: &'a JsonlRecordStore,
    slot_inode: File,
    lock_inode: File,
    file: RecordFile,
    rows: Vec<(Uuid, Vec<u8>)>,
    invalid: bool,
}

pub(super) struct ExecutionPage {
    pub(super) rows: Vec<(u64, Uuid, FactRow)>,
    pub(super) head: u64,
    pub(super) eof: bool,
}

impl ExecutionSnapshot<'_> {
    fn check_slot(&self, slot: &Path) -> Result<()> {
        ensure!(
            same_directory(slot, &self.slot_inode)?,
            "ExecutionLog snapshot slot changed"
        );
        check_same_lock(&ownership_path(slot)?, &self.lock_inode)
    }

    pub(super) fn page(&mut self, after: u64, limit: usize) -> Result<ExecutionPage> {
        ensure!(!self.invalid, "ExecutionLog snapshot invalidated");
        ensure!(
            (1..=EXECUTION_ROWS).contains(&limit),
            "invalid ExecutionLog page limit"
        );
        let head = self.rows.len();
        let start = usize::try_from(after)?;
        ensure!(start <= head, "ExecutionLog page starts beyond pinned head");
        let end = (start + limit).min(head);
        let slot = self.store.existing_slot()?;
        // Contention alone does not invalidate a snapshot. After successfully
        // taking the lease, identity or prefix errors permanently invalidate it.
        let lease = ExistingSlotLock::take(&slot, false)?;
        let result = (|| {
            self.check_slot(&slot)?;
            self.store.check_layout(&slot)?;
            self.file.refresh_read_snapshot()?;
            let rows = self.rows[start..end]
                .iter()
                .enumerate()
                .map(|(i, (key, bytes))| {
                    Ok(((start + i + 1) as u64, *key, FactRow::decode(bytes)?))
                })
                .collect::<Result<_>>()?;
            lease.check_named(&ownership_path(&slot)?)?;
            self.check_slot(&slot)?;
            Ok(ExecutionPage {
                rows,
                head: head as u64,
                eof: end == head,
            })
        })();
        if result.is_err() {
            self.invalid = true;
        }
        result
    }
}

// Drop the pinned file/index before releasing the lease which protects it.
struct Writer {
    file: RecordFile,
    _lease: WriterLease,
}

enum WriterLease {
    New { _lock: SlotWriterLease, inode: File },
    Existing(ExistingSlotLock),
}

impl WriterLease {
    fn check(&self, slot: &Path) -> Result<()> {
        let path = ownership_path(slot)?;
        match self {
            Self::New { inode, .. } => check_same_lock(&path, inode),
            Self::Existing(lock) => lock.check_named(&path),
        }
    }
}

fn same_directory(path: &Path, file: &File) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let named = fs::symlink_metadata(path)?;
        let opened = file.metadata()?;
        Ok(named.is_dir()
            && opened.is_dir()
            && (named.dev(), named.ino()) == (opened.dev(), opened.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, file);
        Ok(false)
    }
}

impl JsonlRecordStore {
    pub(super) fn bind(root: &Path, init: RecordStoreInit) -> Result<Self> {
        init.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            init.format == RecordStoreFormat::JsonlAggregateV1,
            "invalid JSONL RecordStore format"
        );
        Self::bind_layout(root, init, LAYOUT, None, None)
    }

    pub(super) fn bind_execution(root: &Path, init: ExecutionLogInit) -> Result<Self> {
        init.validate()?;
        ensure!(
            init.format == RecordStoreFormat::JsonlExecutionLogV1,
            "invalid JSONL ExecutionLog format"
        );
        let store_init = init.store_init();
        Self::bind_layout(
            root,
            store_init,
            EXECUTION_LAYOUT,
            Some(init.binding),
            init.admission,
        )
    }

    fn bind_layout(
        root: &Path,
        init: RecordStoreInit,
        layout: SealedLayout,
        execution: Option<ExecutionLogBinding>,
        admission: Option<FactRow>,
    ) -> Result<Self> {
        let store = Self {
            slot: LogSlot::new(root, init.scope, init.log_id.into_uuid()),
            identity: SealBinding {
                scope: init.scope,
                log_id: init.log_id.into_uuid(),
                incarnation: init.incarnation,
                layout,
            },
            execution,
            writer: Mutex::new(None),
        };
        match init.mode {
            RecordStoreMode::CreateNew => {
                store.slot.prepare_create()?;
                let slot = store.slot.path();
                let lock = ownership_path(slot)?;
                match fs::symlink_metadata(&lock) {
                    Ok(meta) => ensure!(regular_unique(&meta), "invalid RecordStore lock"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                let lease = SlotWriterLease::acquire_slot(slot)?;
                let inode = File::open(&lock)?;
                check_same_lock(&lock, &inode)?;
                store.slot.reserve_new()?;
                let mut file = RecordFile::create(slot, &store.identity)?;
                if let Some(binding) = execution {
                    let row = admission.context("ExecutionLog missing admission")?;
                    let key = row.operation_id;
                    let bytes = row.encode()?;
                    let mut fold = ExecutionLogFold::new(binding)?;
                    file.append(key, &bytes, |body, previous| {
                        ensure!(previous == 0, "ExecutionLog admission must be first");
                        fold.push(1, key, FactRow::decode(body)?)
                    })?;
                    // Only now is the first row sealed and synced, before init ACK.
                }
                *store
                    .writer
                    .lock()
                    .map_err(|_| anyhow::anyhow!("RecordStore writer poisoned"))? = Some(Writer {
                    file,
                    _lease: WriterLease::New {
                        _lock: lease,
                        inode,
                    },
                });
            }
            RecordStoreMode::OpenExisting => {
                let (file, _lease, fold) = store.open_reader()?;
                if let Some(fold) = fold {
                    verified_projection(fold, file.head(), None)?;
                }
            }
        }
        Ok(store)
    }

    fn existing_slot(&self) -> Result<PathBuf> {
        self.slot.check_parents(false)?;
        let slot = self.slot.path();
        ensure!(
            fs::symlink_metadata(slot)?.is_dir(),
            "invalid RecordStore slot"
        );
        Ok(slot.to_owned())
    }

    fn check_layout(&self, slot: &Path) -> Result<()> {
        // Refuse a mixed SQLite/JSONL slot or a stray entry. Never let a
        // recognized suffix trigger format detection or fallback.
        let mut entries = fs::read_dir(slot)?;
        let only = entries.next().context("empty RecordStore slot")??;
        ensure!(
            only.file_name() == std::ffi::OsStr::new(self.identity.layout.file_name())
                && regular_unique(&fs::symlink_metadata(only.path())?)
                && entries.next().is_none(),
            "unexpected JSONL RecordStore layout"
        );
        Ok(())
    }

    fn reopen(
        &self,
        slot: &Path,
        writable: bool,
    ) -> Result<(RecordFile, Option<ExecutionLogFold>)> {
        let mut fold = self.execution.map(ExecutionLogFold::new).transpose()?;
        let file = RecordFile::reopen(slot, &self.identity, writable, |frame| {
            match fold.as_mut() {
                Some(fold) => fold_frame(fold, frame),
                None => validate_body(frame),
            }
        })?;
        Ok((file, fold))
    }

    fn open_reader(&self) -> Result<(RecordFile, ExistingSlotLock, Option<ExecutionLogFold>)> {
        let slot = self.existing_slot()?;
        let lock = ExistingSlotLock::take(&slot, false)?;
        self.check_layout(&slot)?;
        // Physical reopen validates the entire prefix and resyncs the well-formed
        // candidate under ownership; byte visibility alone is not acceptance.
        let (file, fold) = self.reopen(&slot, false)?;
        Ok((file, lock, fold))
    }

    pub(super) fn accepted(&self, req: ReadAccepted) -> Result<AcceptedRead> {
        ensure!(
            self.execution.is_none(),
            "aggregate operation on ExecutionLog"
        );
        req.validate().map_err(anyhow::Error::msg)?;
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("RecordStore writer poisoned"))?;
        let found = match writer.as_mut() {
            Some(writer) => {
                let slot = self.existing_slot()?;
                writer._lease.check(&slot)?;
                self.check_layout(&slot)?;
                writer.file.find_with(req.operation_id, decode_body)?
            }
            None => {
                let (mut file, _lease, _) = self.open_reader()?;
                file.find_with(req.operation_id, decode_body)?
            }
        };
        Ok(accepted_record::read_status(req.operation_id, found))
    }

    fn writer_file<'a>(&self, state: &'a mut Option<Writer>) -> Result<&'a mut RecordFile> {
        let slot = self.existing_slot()?;
        if state.is_none() {
            let lease = ExistingSlotLock::take(&slot, true)?;
            self.check_layout(&slot)?;
            let (file, fold) = self.reopen(&slot, true)?;
            if let Some(fold) = fold {
                verified_projection(fold, file.head(), None)?;
            }
            *state = Some(Writer {
                file,
                _lease: WriterLease::Existing(lease),
            });
        }
        let writer = state.as_mut().context("RecordStore writer absent")?;
        writer._lease.check(&slot)?;
        self.check_layout(&slot)?;
        Ok(&mut writer.file)
    }

    pub(super) fn pin_execution(&self) -> Result<ExecutionSnapshot<'_>> {
        let binding = self
            .execution
            .context("ExecutionLog snapshot on aggregate format")?;
        let slot = self.existing_slot()?;
        let lock_path = ownership_path(&slot)?;
        let lease = ExistingSlotLock::take(&slot, false)?;
        let slot_inode = File::open(&slot)?;
        // A distinct open description, not a clone of the flock-bearing fd.
        let lock_inode = File::open(&lock_path)?;
        self.check_layout(&slot)?;
        let mut rows = Vec::with_capacity(EXECUTION_ROWS);
        let mut fold = ExecutionLogFold::new(binding)?;
        let file = RecordFile::reopen(&slot, &self.identity, false, |frame| {
            let (key, bytes) = (frame.key, frame.body);
            fold_frame(&mut fold, frame)?;
            rows.push((key, bytes.to_vec()));
            Ok(())
        })?;
        verified_projection(fold, file.head(), None)?;
        let snapshot = ExecutionSnapshot {
            store: self,
            slot_inode,
            lock_inode,
            file,
            rows,
            invalid: false,
        };
        lease.check_named(&lock_path)?;
        snapshot.check_slot(&slot)?;
        Ok(snapshot)
    }

    pub(super) fn read_execution(
        &self,
        request: &ExecutionLogReadRequest,
    ) -> Result<ExecutionLogRead> {
        request.validate()?;
        let binding = self
            .execution
            .context("ExecutionLog read on aggregate format")?;
        ensure!(
            request.operation_id == binding.completion.operation_id,
            "foreign ExecutionLog result operation"
        );
        let expected_input_sha256 = request.expected_input_sha256.as_deref();
        let mut state = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("RecordStore writer poisoned"))?;
        if let Some(writer) = state.as_mut() {
            let slot = self.existing_slot()?;
            writer._lease.check(&slot)?;
            self.check_layout(&slot)?;
            let mut fold = ExecutionLogFold::new(binding)?;
            let head = writer
                .file
                .visit_verified(|frame| fold_frame(&mut fold, frame))?;
            verified_projection(fold, head, expected_input_sha256)
        } else {
            drop(state);
            let page = self.pin_execution()?.page(0, EXECUTION_ROWS)?;
            ensure!(page.eof, "ExecutionLog snapshot exceeds its admitted bound");
            let mut fold = ExecutionLogFold::new(binding)?;
            for (sequence, operation, row) in page.rows {
                fold.push(sequence, operation, row)?;
            }
            verified_projection(fold, page.head, expected_input_sha256)
        }
    }

    pub(super) fn append_execution(
        &self,
        request: ExecutionLogAppend,
    ) -> Result<RecordStoreReceipt> {
        let binding = self
            .execution
            .context("ExecutionLog append on aggregate format")?;
        let key = binding.completion.operation_id;
        ensure!(
            request.expected_sequence == 1
                && request.row.sequence == 2
                && request.row.operation_id == key,
            "expected ExecutionLog completion for the admitted execution"
        );
        let bytes = request.row.encode()?;
        let mut state = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("RecordStore writer poisoned"))?;
        let file = self.writer_file(&mut state)?;
        let mut fold = ExecutionLogFold::new(binding)?;
        let mut matches = false;
        let head = file.visit_verified(|frame| {
            if frame.sequence == 2 {
                matches = frame.body == bytes.as_slice();
            }
            fold_frame(&mut fold, frame)
        })?;
        match head {
            1 => {
                // The complete, authenticated admission precedes this candidate.
                // A failed write poisons the handle; never reconstruct from RAM.
                file.append(key, &bytes, |_, previous| {
                    ensure!(previous == head, "ExecutionLog head changed");
                    fold.push(2, key, request.row)
                })?;
            }
            2 => ensure!(matches, "conflicting ExecutionLog completion retry"),
            _ => anyhow::bail!("ExecutionLog admission not confirmed"),
        }
        match verified_projection(fold, file.head(), None)? {
            ExecutionLogRead::VerifiedAccepted { receipt } => Ok(receipt),
            ExecutionLogRead::Unconfirmed {} => {
                anyhow::bail!("ExecutionLog completion not confirmed")
            }
        }
    }

    pub(super) fn append_accepted(&self, req: AppendAccepted) -> Result<RecordStoreReceipt> {
        ensure!(
            self.execution.is_none(),
            "aggregate operation on ExecutionLog"
        );
        req.validate().map_err(anyhow::Error::msg)?;
        let mut state = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("RecordStore writer poisoned"))?;
        let live = self.writer_file(&mut state)?;
        let found = live.find_with(req.operation_id, decode_body)?;
        match accepted_record::decide_append(req, live.head(), found)? {
            Append::Retry(receipt) => Ok(receipt),
            Append::Write { bytes, receipt } => {
                live.append(receipt.operation_id, &bytes, |body, previous| {
                    StoredAccepted::decode(body, previous).map(drop)
                })?;
                Ok(receipt)
            }
        }
    }
}
