//! Private aggregate log. Never discover it through the session store or select
//! its representation from filenames. The launcher owns the whole private root.
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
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
        ExecutionLogInit, ExecutionLogRead, ExecutionLogReadRequest, ExecutionRow,
    },
};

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
    fold.finish_matching(head, expected_input_sha256)?
        .into_read()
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
                *store.lock_writer()? = Some(Writer {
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

    fn lock_writer(&self) -> Result<MutexGuard<'_, Option<Writer>>> {
        self.writer
            .lock()
            .map_err(|_| anyhow::anyhow!("RecordStore writer poisoned"))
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
        let mut writer = self.lock_writer()?;
        let found = match writer.as_mut() {
            Some(writer) => {
                let slot = self.existing_slot()?;
                self.checked_file(writer, &slot)?
                    .find_with(req.operation_id, decode_body)?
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
        self.checked_file(writer, &slot)
    }

    fn checked_file<'a>(&self, writer: &'a mut Writer, slot: &Path) -> Result<&'a mut RecordFile> {
        writer._lease.check(slot)?;
        self.check_layout(slot)?;
        Ok(&mut writer.file)
    }

    // The worker only asks for the entire bounded log. Keep its verified
    // projection, not a second copy of the row bytes to decode and fold again.
    fn read_pinned_execution(&self, expected: Option<&str>) -> Result<ExecutionLogRead> {
        let slot = self.existing_slot()?;
        let lock_path = ownership_path(&slot)?;
        let lease = ExistingSlotLock::take(&slot, false)?;
        let slot_inode = File::open(&slot)?;
        // A distinct open description, not a clone of the flock-bearing fd.
        let lock_inode = File::open(&lock_path)?;
        let check_slot = |slot: &Path| {
            ensure!(
                same_directory(slot, &slot_inode)?,
                "ExecutionLog snapshot slot changed"
            );
            check_same_lock(&ownership_path(slot)?, &lock_inode)
        };
        self.check_layout(&slot)?;
        let (mut file, fold) = self.reopen(&slot, false)?;
        let fold = fold.context("ExecutionLog snapshot on aggregate format")?;
        let head = file.head();
        let read = verified_projection(fold, head, expected)?;
        lease.check_named(&lock_path)?;
        check_slot(&slot)?;
        drop((lease, lock_path, slot));

        // A writer may append between leases. Recheck the same inodes and
        // authenticated prefix before returning only the pinned head's result.
        let slot = self.existing_slot()?;
        let lease = ExistingSlotLock::take(&slot, false)?;
        check_slot(&slot)?;
        self.check_layout(&slot)?;
        file.refresh_read_snapshot()?;
        lease.check_named(&ownership_path(&slot)?)?;
        check_slot(&slot)?;
        ensure!(
            head <= EXECUTION_ROWS as u64,
            "ExecutionLog snapshot exceeds its admitted bound"
        );
        Ok(read)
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
        let mut state = self.lock_writer()?;
        if let Some(writer) = state.as_mut() {
            let slot = self.existing_slot()?;
            let file = self.checked_file(writer, &slot)?;
            let mut fold = ExecutionLogFold::new(binding)?;
            let head = file.visit_verified(|frame| fold_frame(&mut fold, frame))?;
            verified_projection(fold, head, expected_input_sha256)
        } else {
            drop(state);
            self.read_pinned_execution(expected_input_sha256)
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
        let mut state = self.lock_writer()?;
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
            ExecutionLogRead::Unconfirmed {} | ExecutionLogRead::InputConflict {} => {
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
        let mut state = self.lock_writer()?;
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
