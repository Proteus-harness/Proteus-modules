//! Typed storage service. No provider-, workflow- or tool-specific dispatch.
use crate::{
    backend::{BackendKind, JournalBackend, Jsonl, Sqlite},
    fold::Fold,
    identity,
    lease::SessionWriteOwnership,
    path_identity::canonicalize_unmaterialized_path,
    snapshot::SnapshotState,
    workspace_dir,
};
use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_MAX_BLOB_BYTES, SESSION_STORAGE_MAX_CACHE_BYTES,
    SESSION_STORAGE_PAGE_BYTE_BUDGET, SessionLocator, SessionStorageFailure, SessionStorageRequest,
    SessionStorageResponse, StorageBlobRef, StorageCommit, StorageCommitAck, StorageCommittedTurn,
    StorageDisplaySnapshot, StorageMetadataDocument, StorageRecordPage, StorageRevision,
    StorageSessionDescriptor, StorageSessionSummary, StorageSnapshot, StorageWriterLease,
    storage_value_etag,
};
use proteus_contracts::domain::SessionId;
use proteus_contracts::model_standard::CanonicalMessage;
use proteus_contracts::storage::journal::{
    JOURNAL_SCHEMA_VERSION, JournalEntry, JournalReadRecord, JournalRecord,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, TryLockError},
    thread,
    time::Duration,
};
use uuid::Uuid;

mod attachments;
mod cache;
mod catalog;
mod commits;
mod control;
#[cfg(all(unix, feature = "private-conversation"))]
mod conversation;
#[cfg(all(unix, feature = "private-conversation"))]
pub mod conversation_migration;
mod descriptor;
mod display;
mod display_checkpoint;
mod display_tail;
mod locator;
mod objects;
mod paged_resume;
#[cfg(all(unix, feature = "private-conversation"))]
mod prepared;
#[cfg(all(unix, feature = "private-conversation"))]
mod receiver;
mod retention;
mod sessions;
mod suspended;
mod views;

const MAX_SNAPSHOTS: usize = 32;
const MAX_CATALOG_ENTRIES: usize = 1024;

pub struct StorageService {
    conversation_only: bool,
    kind: BackendKind,
    state: Mutex<State>,
    // Bound cold catalog work independently of foreground writers.
    catalog_scan: Mutex<()>,
    display_scan: Mutex<()>,
    retention_scan: Mutex<()>,
    metadata_scan: Mutex<()>,
}
// Lookup and FIFO eviction must release the same resident snapshot.
type Snapshots = hashlink::LinkedHashMap<Box<str>, SnapshotState, std::hash::RandomState>;

struct State {
    kind: BackendKind,
    conversation_only: bool,
    writers: HashMap<SessionLocator, Writer>,
    suspended: Option<suspended::SuspendedWriter>,
    #[cfg(all(unix, feature = "private-conversation"))]
    admission: Option<Box<conversation::Admission>>,
    preparing_writer: Option<SessionLocator>,
    snapshots: Snapshots,
    catalog: catalog::CatalogCache<catalog::CachedSummary>,
    prefixes: catalog::CatalogCache<catalog::PrefixCache>,
    #[cfg(all(unix, feature = "private-conversation"))]
    cache_source: Option<Box<cache::CheckedSource>>,
}
struct Writer {
    // State::writers owns the full locator. No single handle owns this writer.
    generation: Uuid,
    tokens: HashSet<Uuid>,
    backend: WriterSource,
    fold: Option<Fold>,
    _ownership: SessionWriteOwnership,
}

// Only a leased Conversation has a prepared owner, a live digest and a
// resumable stage. Physical journals do not implement dummy versions of them.
enum WriterSource {
    Journal {
        journal: Box<dyn JournalBackend>,
        head: Option<Box<catalog::WriterHead>>,
    },
    #[cfg(all(unix, feature = "private-conversation"))]
    Conversation(Box<conversation::WriterBackend>),
}

impl Writer {
    fn journal_head(&self) -> Option<&catalog::WriterHead> {
        match &self.backend {
            WriterSource::Journal { head, .. } => head.as_deref(),
            #[cfg(all(unix, feature = "private-conversation"))]
            WriterSource::Conversation(_) => None,
        }
    }
}

fn lock_for_read<'a, T>(
    mutex: &'a Mutex<T>,
    cancelled: &dyn Fn() -> bool,
) -> Result<MutexGuard<'a, T>> {
    loop {
        ensure!(!cancelled(), "storage read canceled");
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => bail!("storage read lock poisoned"),
            // The process cancellation flag cannot wake a blocked mutex waiter.
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

impl StorageService {
    pub fn new(kind: BackendKind) -> Self {
        Self::configured(kind, false)
    }

    /// The application admits only Conversation sessions. The physical
    /// journal constructors are for storage tests and offline tools.
    #[cfg(all(unix, feature = "private-conversation"))]
    pub fn conversation() -> Self {
        Self::configured(BackendKind::Jsonl, true)
    }

    fn configured(kind: BackendKind, conversation_only: bool) -> Self {
        Self {
            kind,
            conversation_only,
            catalog_scan: Mutex::new(()),
            display_scan: Mutex::new(()),
            retention_scan: Mutex::new(()),
            metadata_scan: Mutex::new(()),
            state: Mutex::new(State {
                kind,
                conversation_only,
                writers: HashMap::new(),
                suspended: None,
                #[cfg(all(unix, feature = "private-conversation"))]
                admission: None,
                preparing_writer: None,
                snapshots: Snapshots::default(),
                catalog: catalog::CatalogCache::default(),
                prefixes: catalog::CatalogCache::default(),
                #[cfg(all(unix, feature = "private-conversation"))]
                cache_source: None,
            }),
        }
    }
    pub fn supports_display_tail(&self) -> bool {
        true
    }
    /// Reconstruct a transport delta only from a live writer at the named
    /// revision. The adapter checks the complete entry digest before execute.
    #[cfg(all(unix, feature = "private-conversation"))]
    pub fn commit_prefix(
        &self,
        commit: &StorageCommit,
        refs: &[(usize, Uuid)],
    ) -> Option<Vec<proteus_contracts::model_standard::CanonicalMessage>> {
        let mut state = self.lock_state().ok()?;
        // A live parked writer can still resolve the same transport delta.
        // Do not force a cold replay for an unrelated or stale request.
        #[cfg(feature = "nano-standby")]
        if state
            .parked(&commit.lease.session)
            .is_some_and(|p| p.revision() == commit.expected)
        {
            state.writer_fold(&commit.lease).ok()?;
        }
        let writer = leased_writer(&mut state.writers, &commit.lease).ok()?;
        let fold = writer.fold.as_ref()?;
        if fold.revision() != commit.expected {
            return None;
        }
        // A single forward pass also prevents repeating an ID to amplify a
        // small request into many copies of the same large message.
        let mut history = fold.validation.history().iter();
        refs.iter()
            .map(|(_, id)| history.find(|message| message.id == *id).cloned())
            .collect()
    }

    /// Durable operations finish under the service lock even if a caller stops
    /// waiting. Session identity and disposable cache reads only consult disk
    /// and can serve a pinned display while another request validates a journal.
    pub fn execute(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse> {
        self.execute_with_cancellation(request, &|| false)
    }

    /// Reconcile a host hint with a validated, pinned read. Only an exact
    /// match can omit rows. On a miss return the rows from this same read.
    pub fn with_history_match_reply<T>(
        &self,
        request: SessionStorageRequest,
        count: usize,
        expected: &str,
        cancelled: &dyn Fn() -> bool,
        encode: impl FnOnce(SessionStorageResponse, Option<&[CanonicalMessage]>) -> Result<T>,
    ) -> Result<T> {
        let _release = ReleaseEvicted;
        use proteus_contracts::contracts::StorageHistoryPoint;
        request.validate()?;
        let (response, (rows, prefix)) = match request {
            SessionStorageRequest::ReadConversation {
                snapshot,
                point: StorageHistoryPoint::Current,
            } => {
                let (conversation, pin) = lock_for_read(&self.state, cancelled)?
                    .capture_current_conversation(snapshot, cancelled)?;
                (SessionStorageResponse::Conversation { conversation }, pin)
            }
            SessionStorageRequest::ReadCommittedTurn { .. } => {
                self.read_writer_history(&request, cancelled, |fold| {
                    (
                        Vec::new(),
                        (fold.validation.history_snapshot(), fold.digest.pin()),
                    )
                })?
            }
            _ => bail!("not a matching history read"),
        };
        // No service lock across serialization or hashing.
        ensure!(!cancelled(), "storage read canceled");
        let matched =
            count != 0 && rows.len() == count && prefix.digest(&rows, cancelled)? == expected;
        ensure!(!cancelled(), "storage read canceled");
        encode(response, (!matched).then_some(rows.as_slice()))
    }

    /// Present a coherent writer history after releasing the storage lock.
    /// The response carries all non-message fields; its messages array is
    /// empty because the accepted messages are borrowed for this callback.
    pub fn with_writer_history_reply<T>(
        &self,
        request: &SessionStorageRequest,
        encode: impl FnOnce(SessionStorageResponse, &[CanonicalMessage]) -> Result<T>,
    ) -> Result<T> {
        self.with_cancellable_writer_history_reply(request, &|| false, encode)
    }

    pub fn with_cancellable_writer_history_reply<T>(
        &self,
        request: &SessionStorageRequest,
        cancelled: &dyn Fn() -> bool,
        encode: impl FnOnce(SessionStorageResponse, &[CanonicalMessage]) -> Result<T>,
    ) -> Result<T> {
        let _release = ReleaseEvicted;
        let (response, snapshot) = self.capture_writer_history_reply(request, cancelled)?;
        ensure!(!cancelled(), "storage read canceled");
        encode(response, snapshot.as_slice())
    }

    fn capture_writer_history_reply(
        &self,
        request: &SessionStorageRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(SessionStorageResponse, Arc<Vec<CanonicalMessage>>)> {
        request.validate()?;
        self.read_writer_history(request, cancelled, |fold| {
            (Vec::new(), fold.validation.history_snapshot())
        })
    }

    fn read_writer_history<T>(
        &self,
        request: &SessionStorageRequest,
        cancelled: &dyn Fn() -> bool,
        messages: impl FnOnce(&Fold) -> (Vec<CanonicalMessage>, T),
    ) -> Result<(SessionStorageResponse, T)> {
        use SessionStorageRequest::*;
        let lease = match request {
            Resume { lease } | ReadCommittedTurn { lease, .. } => lease,
            _ => bail!("not a writer history read"),
        };
        let mut state = lock_for_read(&self.state, cancelled)?;
        let fold = state.writer_fold(lease)?;
        ensure!(!cancelled(), "storage read canceled");
        let (messages, extra) = messages(fold);
        let response = match request {
            Resume { .. } => SessionStorageResponse::Resumed {
                state: fold.resume_with_messages(lease.session.session_id, messages),
            },
            ReadCommittedTurn {
                thread_id, turn_id, ..
            } => SessionStorageResponse::CommittedTurn {
                state: StorageCommittedTurn {
                    messages,
                    changed_compactions: fold
                        .validation
                        .committed_compactions(*thread_id, *turn_id),
                    revision: fold.revision(),
                },
            },
            _ => unreachable!("validated writer history read"),
        };
        Ok((response, extra))
    }

    /// Cancel read-only work without interrupting durable operations.
    pub fn execute_with_cancellation(
        &self,
        request: SessionStorageRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        use SessionStorageRequest::*;
        let _release = ReleaseEvicted;
        request.validate()?;
        let display_page = matches!(&request, ReadDisplayRecords { .. });
        match request {
            InspectAttachmentRetention { session } => {
                Ok(SessionStorageResponse::AttachmentRetention {
                    report: self.inspect_attachment_retention(session, cancelled),
                })
            }
            Open { path } => Ok(SessionStorageResponse::Session {
                descriptor: descriptor::open_selected(self.kind, &path, self.conversation_only)?,
            }),
            ListCandidates {
                config_root,
                workspace_path,
            } => Ok(SessionStorageResponse::Candidates {
                sessions: sessions::candidates(
                    self.kind,
                    self.conversation_only,
                    &config_root,
                    workspace_path.as_deref(),
                    false,
                    cancelled,
                )?,
            }),
            CheckWorkspace {
                config_root,
                workspace_path,
            } => Ok(SessionStorageResponse::Candidates {
                sessions: sessions::candidates(
                    self.kind,
                    self.conversation_only,
                    &config_root,
                    Some(&workspace_path),
                    true,
                    cancelled,
                )?,
            }),
            List {
                config_root,
                workspace_path,
                audit,
            } => self.list(&config_root, workspace_path.as_deref(), audit, cancelled),
            OpenDisplaySnapshot { session } => self.open_display_snapshot(session, cancelled),
            ReadDisplayTail { session, source } => {
                self.read_display_tail(session, source, cancelled)
            }
            ReadUsage { snapshot } => Ok(SessionStorageResponse::Usage {
                usage: lock_for_read(&self.state, cancelled)?.read_usage(snapshot, cancelled)?,
            }),
            CommitStatus {
                session,
                operation_id,
            } => Ok(SessionStorageResponse::CommitStatus {
                ack: lock_for_read(&self.state, cancelled)?
                    .inspect_commit(&session, operation_id, cancelled)?
                    .map(|(_, ack)| ack),
            }),
            ReadCache {
                session,
                key,
                source,
            } => Ok(SessionStorageResponse::Metadata {
                document: cache::read_cache(&session, &key, source, cancelled)?,
            }),
            AcquireWriter { session } => {
                let mut state = self.lock_state()?;
                // A cold display pass for this same session can supply the
                // verified fold. Do not hold State while that pass publishes it.
                if state.preparing_writer.as_ref() == Some(&session)
                    && state
                        .writers
                        .get(&session)
                        .is_none_or(|writer| writer.fold.is_none())
                {
                    drop(state);
                    let _scan = lock_for_read(&self.display_scan, cancelled)?;
                    return self.lock_state()?.acquire(session);
                }
                state.acquire(session)
            }
            HibernateWriter { lease } => {
                let released_fold = self.lock_state()?.suspend_writer(&lease)?;
                if released_fold {
                    release_allocator_pages();
                }
                Ok(SessionStorageResponse::Done)
            }
            ReleaseSnapshot { snapshot } => {
                let mut state = self.lock_state()?;
                let released_large_payload =
                    views::checked_snapshot(&mut state.snapshots, &snapshot)?
                        .released_large_payload();
                state.snapshots.remove(snapshot.snapshot_id.as_str());
                drop(state);
                // Large page replies and the display stage are now gone.
                if released_large_payload {
                    release_allocator_pages();
                }
                Ok(SessionStorageResponse::Done)
            }
            // These operations remain serialized through their entire read or write.
            Create {
                config_root,
                workspace_path,
                session_id,
                parent_session_id,
            } => self.lock_state()?.create(
                config_root,
                workspace_path,
                session_id,
                parent_session_id,
            ),
            Describe { session } => Ok(SessionStorageResponse::Session {
                descriptor: self.lock_state()?.describe(&session)?,
            }),
            ReleaseWriter { lease } => {
                let mut state = self.lock_state()?;
                let writer = leased_writer(&mut state.writers, &lease)?;
                writer.tokens.remove(&lease.token);
                if writer.tokens.is_empty() {
                    let mut writer = state.writers.remove(&lease.session).expect("writer exists");
                    if let (Some(fold), Some(head)) = (writer.fold.take(), writer.journal_head()) {
                        state.checkpoint_writer_display(&lease.session, fold, head);
                    }
                    state.close_writer(&lease.session, writer);
                }
                Ok(SessionStorageResponse::Done)
            }
            Commit { commit } => self
                .lock_state()?
                .commit(commit)
                .map(|(response, _)| response),
            OpenSnapshot { session } => {
                let mut state = lock_for_read(&self.state, cancelled)?;
                let (prepared, released_history) =
                    state.prepare_snapshot(locator::decode(session)?, cancelled)?;
                ensure!(!cancelled(), "storage read canceled");
                let snapshot = state.publish_snapshot(prepared);
                drop(state);
                // Return the temporary validation allocation before Core loads
                // its own history. The reader itself only needs the pinned source.
                if released_history {
                    release_allocator_pages();
                }
                Ok(SessionStorageResponse::Snapshot { snapshot })
            }
            CompareSnapshots { snapshot, prefix } => {
                let mut state = self.lock_state()?;
                let matches = views::checked_snapshot(&mut state.snapshots, &snapshot)?
                    .matches_prefix(&prefix)?;
                Ok(SessionStorageResponse::SnapshotPrefix { matches })
            }
            ReadRecords {
                snapshot,
                after_seq,
                limit,
            }
            | ReadDisplayRecords {
                snapshot,
                after_seq,
                limit,
            } => {
                let mut state = lock_for_read(&self.state, cancelled)?;
                let sole_snapshot = !display_page && state.snapshots.len() == 1;
                let reader = views::checked_snapshot(&mut state.snapshots, &snapshot)?;
                let (records, next_after_seq) = if display_page {
                    reader.display_page(after_seq, limit, cancelled)?
                } else {
                    reader.page(after_seq, limit, sole_snapshot, cancelled)?
                };
                // Reuse the checked handle without retaining spare capacity
                // carried by an in-process caller.
                let compact = [
                    &snapshot.snapshot_id,
                    &snapshot.session.key,
                    &snapshot.content_sha256,
                ]
                .into_iter()
                .all(|text| text.capacity() == text.len());
                let snapshot = if compact {
                    snapshot
                } else {
                    reader.identity.clone()
                };
                Ok(SessionStorageResponse::Records {
                    page: StorageRecordPage {
                        snapshot,
                        records,
                        next_after_seq,
                    },
                })
            }
            ReadConversation { snapshot, point } => {
                let conversation = lock_for_read(&self.state, cancelled)?
                    .read_conversation(snapshot, point, cancelled)?;
                ensure!(!cancelled(), "storage read canceled");
                Ok(SessionStorageResponse::Conversation { conversation })
            }
            read @ (Resume { .. } | ReadCommittedTurn { .. }) => self
                .read_writer_history(&read, cancelled, |fold| {
                    (fold.validation.history().to_vec(), ())
                })
                .map(|(response, ())| response),
            ReadExecutionState { lease } => {
                let mut state = lock_for_read(&self.state, cancelled)?;
                let fold = state.writer_fold(&lease)?;
                ensure!(!cancelled(), "storage read canceled");
                let response = SessionStorageResponse::ExecutionState {
                    revision: fold.revision(),
                    model_steps: fold.model_context.steps_for(fold.validation.history()),
                    interrupted_turns: fold.validation.interrupted_turns(),
                    explicit_history_prefix_len: self
                        .conversation_only
                        .then(|| fold.validation.explicit_history_prefix_len()),
                };
                ensure!(!cancelled(), "storage read canceled");
                Ok(response)
            }
            ReadModelContextBeforeTurn { snapshot, turn_id } => {
                let observations = lock_for_read(&self.state, cancelled)?
                    .read_model_context_before_turn(snapshot, turn_id, cancelled)?;
                ensure!(!cancelled(), "storage read canceled");
                Ok(SessionStorageResponse::ModelContext { observations })
            }
            ReadWriterModelContextBeforeTurn { lease, turn_id } => {
                let mut state = lock_for_read(&self.state, cancelled)?;
                let fold = state.writer_fold(&lease)?;
                ensure!(!cancelled(), "storage read canceled");
                let observations = fold
                    .model_context
                    .before_turn(turn_id)
                    .context("model context requested outside the latest admitted turn")?;
                ensure!(!cancelled(), "storage read canceled");
                Ok(SessionStorageResponse::ModelContext { observations })
            }
            WriteCache {
                session,
                key,
                source,
                value,
            } => self.lock_state()?.write_cache(session, key, source, value),
            ReadMetadata { session, key } => {
                // One decoder per service, without serializing unrelated journal
                // work. The atomically published ledger points to immutable objects.
                let _scan = lock_for_read(&self.metadata_scan, cancelled)?;
                let input = locator::decode(session)?;
                let document = crate::metadata::read(&input.checked()?.path, &key, cancelled);
                ensure!(!cancelled(), "storage read canceled");
                // Check the incarnation before exposing either data or a file error.
                input.checked()?;
                Ok(SessionStorageResponse::Metadata {
                    document: document?,
                })
            }
            CompareExchangeMetadata {
                lease,
                operation_id,
                key,
                expected_etag,
                value,
            } => {
                let mut state = self.lock_state()?;
                let dir = state.writer_path(&lease)?;
                exchange_metadata(&dir, operation_id, key, expected_etag, value)
            }
            CompareExchangeSessionMetadata {
                session,
                operation_id,
                key,
                expected_etag,
                value,
            } => {
                let state = self.lock_state()?;
                let input = locator::decode(&session)?;
                let path = &input.address()?.path;
                ensure!(path.is_dir(), "session has not been materialized");
                // State is locked through the write, so a resident writer's
                // ownership cannot disappear while this call is in flight.
                let _temporary = if state.writers.contains_key(&session) {
                    None
                } else {
                    Some(SessionWriteOwnership::acquire_slot(path)?)
                };
                // Revalidate the locator after acquiring ownership. One ledger
                // under that lock supplies both incarnation and delete receipts.
                {
                    let control = control::load(&input.address()?.path)?;
                    input.check_identity(control::locator_incarnation(&control))?;
                    ensure!(
                        !control.is_retired_or_deleting(),
                        "session has been retired or has an unfinished deletion"
                    );
                }
                exchange_metadata(path, operation_id, key, expected_etag, value)
            }
            PutBlob {
                lease,
                operation_id,
                data_base64,
                expected,
            } => self
                .lock_state()?
                .put_blob(lease, operation_id, data_base64, expected),
            ReadBlob { session, blob } => {
                let _state = lock_for_read(&self.state, cancelled)?;
                objects::read_blob(
                    session,
                    blob.sha256,
                    objects::ReadSize::Exact(blob.bytes),
                    cancelled,
                )
            }
            ReadBlobByHash {
                session,
                sha256,
                max_bytes,
            } => {
                let _state = lock_for_read(&self.state, cancelled)?;
                objects::read_blob(
                    session,
                    sha256,
                    objects::ReadSize::UpTo(max_bytes),
                    cancelled,
                )
            }
            Delete {
                lease,
                operation_id,
            } => self.lock_state()?.delete(lease, operation_id),
            DeleteClosed {
                config_root,
                session,
                operation_id,
            } => self
                .lock_state()?
                .delete_closed(&config_root, session, operation_id),
        }
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("storage service lock poisoned"))
    }

    /// Validate one session and persist its disposable catalog index.
    pub fn prime_catalog(&self, path: &Path) -> Result<()> {
        let _scan = lock_for_read(&self.catalog_scan, &|| false)?;
        self.catalog_summary(path, false, &|| false)?;
        Ok(())
    }
}

// Cache and catalog files are disposable. Publish the complete file by rename,
// without creating directories or requiring a journal durability barrier.
fn publish_derived(
    temporary: &Path,
    write: impl FnOnce(std::fs::File) -> Result<PathBuf>,
) -> Result<PathBuf> {
    // A failed exclusive create never gives us ownership of the temporary.
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(temporary)?;
    write(file)
        .and_then(|destination| {
            std::fs::rename(temporary, &destination)?;
            Ok(destination)
        })
        .inspect_err(|_| {
            let _ = std::fs::remove_file(temporary);
        })
}

thread_local! {
    #[cfg(all(feature = "nano-standby", target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
    static PARKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static EVICTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn note_eviction(bytes: usize) {
    EVICTED.set(EVICTED.get().saturating_add(bytes));
}

pub(crate) fn page_lookahead(record: &mut JournalRecord) {
    let pages = proteus_contracts::model_standard::HistoryPages::default();
    let _ = attachments::visit_messages_mut(&mut record.entry, |_, messages| {
        note_eviction(pages.evict(messages)?);
        Ok(())
    });
}

// Reclaim only after the request drops the service lock, replay buffers and
// (on the compact ACK path) the last hot copy of the input record.
struct ReleaseEvicted;

impl Drop for ReleaseEvicted {
    fn drop(&mut self) {
        // Only purge on a successful park, outside the State lock. malloc_trim
        // cannot release pages owned by the stock process's jemalloc arena.
        #[cfg(all(
            feature = "nano-standby",
            target_os = "linux",
            target_env = "gnu",
            target_arch = "x86_64"
        ))]
        if PARKED.replace(false) {
            use std::ptr::null_mut;
            // SAFETY: static NUL-terminated command; MALLCTL_ARENAS_ALL (4096).
            // Purge has no input or output. Failure leaves the usual decay in place.
            unsafe {
                tikv_jemalloc_sys::mallctl(
                    c"arena.4096.purge".as_ptr(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    0,
                );
            }
        }
        if EVICTED.get() >= SESSION_STORAGE_PAGE_BYTE_BUDGET {
            release_allocator_pages();
        }
    }
}

fn release_allocator_pages() {
    EVICTED.set(0);
    #[cfg(test)]
    crate::diagnostics::allocator_release();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: glibc synchronizes allocator access internally.
        unsafe {
            malloc_trim(0);
        }
    }
}

impl State {
    fn close_writer(&mut self, session: &SessionLocator, writer: Writer) {
        let Writer {
            backend,
            _ownership,
            ..
        } = writer;
        // The private checkpoint belongs to this writer, not to the durable
        // generation (which can survive releasing the last lease).
        #[cfg(all(unix, feature = "private-conversation"))]
        if matches!(backend, WriterSource::Conversation(_)) {
            self.discard_suspended_writer(session);
        }
        // SQLite may checkpoint and remove its WAL when the last writer
        // connection closes. Rebind an already verified head while the
        // session lease still excludes another writer.
        let head = self.catalog_before_sqlite_close(session);
        drop(backend);
        if let Some((dir, prefix, summary)) = head
            && let Ok(stamps) = catalog::source_stamp(&dir, self.kind)
            && stamps != *prefix.stamps
            && catalog::same_journal_file_and_metadata(&prefix.stamps, &stamps)
            && let Some(blobs) = catalog::durable::blob_stamps(&dir)
            && Some(catalog::durable::blob_stamp_digest(&blobs)) == prefix.blob_digest
        {
            let prefix = catalog::PrefixCache {
                stamps: Arc::new(stamps),
                revision: prefix.revision,
                hint: prefix.hint.clone(),
                blob_digest: prefix.blob_digest,
            };
            self.save_catalog_head(&dir, summary.clone(), prefix, &blobs);
        }
    }

    fn writer_path(&mut self, lease: &StorageWriterLease) -> Result<PathBuf> {
        leased_writer(&mut self.writers, lease)?;
        checked_path(&lease.session)
    }
    fn writer_fold(&mut self, lease: &StorageWriterLease) -> Result<&mut Fold> {
        leased_writer(&mut self.writers, lease)?.recovered_fold(
            &lease.session,
            self.kind,
            &mut self.suspended,
        )
    }
}

fn leased_writer<'a>(
    writers: &'a mut HashMap<SessionLocator, Writer>,
    lease: &StorageWriterLease,
) -> Result<&'a mut Writer> {
    writers
        .get_mut(&lease.session)
        .filter(|writer| {
            writer.generation == lease.generation && writer.tokens.contains(&lease.token)
        })
        .ok_or_else(|| SessionStorageFailure::InvalidWriterLease.into())
}

impl Writer {
    fn recovered_fold(
        &mut self,
        session: &SessionLocator,
        kind: BackendKind,
        suspended: &mut Option<suspended::SuspendedWriter>,
    ) -> Result<&mut Fold> {
        let dir = &checked_path(session)?;
        let id = session.session_id;
        if let Some(ref mut fold) = self.fold {
            return Ok(fold);
        }
        let (journal, head) = match &mut self.backend {
            #[cfg(all(unix, feature = "private-conversation"))]
            WriterSource::Conversation(source) => {
                let saved = suspended.take_if(|saved| saved.session() == session);
                let mut fold = match saved
                    .filter(|_| !self.tokens.is_empty())
                    .map(|saved| saved.restore_conversation(source, dir))
                    .transpose()?
                    .flatten()
                {
                    Some(fold) => fold,
                    None => source.restore_fold(id)?,
                };
                fold.evict_history();
                return Ok(self.fold.insert(fold));
            }
            WriterSource::Journal { journal, head } => (journal, head),
        };
        if suspended
            .as_ref()
            .is_some_and(|saved| saved.session() == session)
        {
            journal.recover(dir, id)?;
            if let Some((saved, mut fold)) = suspended
                .take()
                .and_then(|saved| saved.restore_journal(dir, kind))
            {
                *head = Some(saved);
                fold.evict_history();
                return Ok(self.fold.insert(fold));
            }
        }
        journal.recover(dir, id)?;
        if let Some(mut fold) = journal.restore_fold(id)? {
            *head = None;
            fold.evict_history();
            return Ok(self.fold.insert(fold));
        }
        let stamps = catalog::source_stamp(dir, kind)?;
        let blobs = catalog::durable::blob_stamps(dir);
        let (source, mut fold) = kind.replay_projected::<Fold, false>(
            dir,
            id,
            None,
            |_| Fold::default(),
            |fold, record, _, _| fold.apply_replayed(id, record, |_| {}),
        )?;
        *head = blobs
            .filter(|blobs| {
                catalog::durable::matches_source_and_blobs(dir, kind, &stamps, blobs)
                    .unwrap_or(false)
            })
            .map(|blobs| {
                Box::new(catalog::WriterHead {
                    stamps: Box::new(stamps),
                    blobs,
                    extent: source.extent(),
                    hash: source.read_hash(),
                })
            });
        journal.seed_fold(id, &fold, source.fingerprint())?;
        if matches!(kind, BackendKind::Sqlite)
            && let Some(head) = head
        {
            // The catalog tracks file stamps. The SQLite seed just wrote
            // derived tables after confirming the same canonical digest.
            *head.stamps = catalog::source_stamp(dir, kind)?;
        }
        fold.evict_history();
        Ok(self.fold.insert(fold))
    }
}

fn exchange_metadata(
    dir: &Path,
    operation_id: Uuid,
    key: String,
    expected_etag: Option<String>,
    value: Option<serde_json::Value>,
) -> Result<SessionStorageResponse> {
    let document = crate::metadata::compare_exchange(dir, operation_id, key, expected_etag, value)?;
    Ok(SessionStorageResponse::Metadata { document })
}

impl<S: std::borrow::Borrow<SessionLocator>> locator::Input<S> {
    fn checked(&self) -> Result<&locator::Key> {
        self.checked_paths().map(|(key, _)| key)
    }

    // Resolve both paths from the same generation-fenced ledger read.
    fn checked_paths(&self) -> Result<(&locator::Key, Option<PathBuf>)> {
        let key = self.address()?;
        let control = control::load_locator_state(&key.path)?;
        self.check_identity(control.incarnation)?;
        #[cfg(all(unix, feature = "private-conversation"))]
        let root = if let Some(owner) = control.conversation.filter(|_| !control.deleted) {
            ensure!(
                owner.launch.binding.session_id == self.session().session_id,
                "Conversation owner session mismatch"
            );
            Some(owner.root)
        } else {
            None
        };
        #[cfg(not(all(unix, feature = "private-conversation")))]
        let root = None;
        Ok((key, root))
    }
}

fn checked_path(session: &SessionLocator) -> Result<PathBuf> {
    checked_storage_paths(session).map(|(dir, _)| dir)
}

fn checked_storage_paths(session: &SessionLocator) -> Result<(PathBuf, Option<PathBuf>)> {
    let input = locator::decode(session)?;
    let (_, root) = input.checked_paths()?;
    Ok((input.into_path(), root))
}

pub(crate) fn check_legacy_archive(path: &Path) -> Result<()> {
    let control = control::load_locator_state(path)?;
    ensure!(!control.deleted, "session is retired");
    #[cfg(all(unix, feature = "private-conversation"))]
    ensure!(
        control.conversation.is_none(),
        "legacy archive belongs to a transferred Conversation"
    );
    Ok(())
}

/// Explicit offline cutover of a session identified by its complete UUID.
#[cfg(all(unix, feature = "private-conversation"))]
pub fn activate_conversation(source: &Path, id: SessionId) -> Result<StorageRevision> {
    let source = source.canonicalize()?;
    let destination = prepared::managed_root(&source);
    conversation_migration::publish_owner(&source, id, &destination)
        .map(|owner| owner.source_revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn cancelled_attachment_reads_do_not_wait_for_writer() {
        use SessionStorageRequest::*;
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        for kind in crate::tests::backends() {
            let f = crate::tests::Fixture::new(kind);
            let service = &f.service;
            let bytes = vec![b'a'; 512 * 1024];
            let data_base64 = STANDARD.encode(&bytes);
            let blob = StorageBlobRef {
                sha256: crate::io::sha256_hex(&bytes),
                bytes: bytes.len() as u64,
            };
            service
                .execute(PutBlob {
                    lease: f.lease.clone(),
                    operation_id: Uuid::new_v4(),
                    data_base64: data_base64.clone(),
                    expected: blob.clone(),
                })
                .unwrap();
            for request in [
                ReadBlob {
                    session: f.descriptor.session.clone(),
                    blob: blob.clone(),
                },
                ReadBlobByHash {
                    session: f.descriptor.session.clone(),
                    sha256: blob.sha256.clone(),
                    max_bytes: blob.bytes,
                },
            ] {
                thread::scope(|scope| {
                    let held = service.state.lock().unwrap();
                    let (send, observe) = mpsc::channel();
                    let queued = request.clone();
                    scope.spawn(move || {
                        let _ = send.send(service.execute_with_cancellation(queued, &|| true));
                    });
                    let result = observe.recv_timeout(Duration::from_millis(250));
                    drop(held);
                    let error = result
                        .expect("canceled attachment read waited for writer")
                        .unwrap_err();
                    assert_eq!(error.to_string(), "storage read canceled");
                });
                assert_eq!(
                    service.execute(request).unwrap(),
                    SessionStorageResponse::BlobData {
                        blob: blob.clone(),
                        data_base64: data_base64.clone(),
                    }
                );
            }
        }
    }

    #[test]
    fn metadata_read_can_stop_during_large_ledger_before_hydration() {
        use SessionStorageRequest::*;
        use std::cell::Cell;
        for kind in crate::tests::backends() {
            let f = crate::tests::Fixture::new(kind);
            let dir = f.descriptor.local_path.as_ref().unwrap();
            let mut docs = serde_json::Map::new();
            for i in 0..16_384 {
                docs.insert(
                    format!("gone-{i:05}-{}", "x".repeat(64)),
                    serde_json::Value::Null,
                );
            }
            let ledger = serde_json::to_vec(&serde_json::json!({
                "documents": docs,
                "receipts": {},
            }))
            .unwrap();
            assert!(ledger.len() > 1024 * 1024);
            std::fs::write(dir.join(".storage-metadata.json"), ledger).unwrap();
            std::fs::write(dir.join("visible.json"), b"{\"selected\":true}").unwrap();
            let request = ReadMetadata {
                session: f.descriptor.session.clone(),
                key: "visible.json".into(),
            };
            let polls = Cell::new(0);
            let result = f.service.execute_with_cancellation(request.clone(), &|| {
                polls.set(polls.get() + 1);
                polls.get() >= 8
            });
            assert_eq!(result.unwrap_err().to_string(), "storage read canceled");
            let SessionStorageResponse::Metadata {
                document: Some(document),
            } = f.service.execute(request).unwrap()
            else {
                panic!("cancelled ledger read changed the metadata");
            };
            assert_eq!(document.value, serde_json::json!({"selected":true}));
        }
    }

    #[test]
    fn model_selection_metadata_does_not_wait_for_an_unrelated_journal_fold() {
        use crate::tests::{Fixture, backends};
        use SessionStorageRequest::*;

        for kind in backends() {
            let f = Fixture::new(kind);
            let service = &f.service;
            let key = "model-selection.json";
            let document = service
                .execute(CompareExchangeMetadata {
                    lease: f.lease.clone(),
                    operation_id: Uuid::new_v4(),
                    key: key.into(),
                    expected_etag: None,
                    value: Some(
                        serde_json::json!({"model":{"provider":"test","model":"configured"}}),
                    ),
                })
                .unwrap();
            let request = ReadMetadata {
                session: f.descriptor.session.clone(),
                key: key.into(),
            };
            let result = thread::scope(|scope| {
                // A resume or cold replay in the same process holds State.
                let held = service.state.lock().unwrap();
                let (started, wait) = mpsc::channel();
                let (send, observe) = mpsc::channel();
                scope.spawn(move || {
                    started.send(()).unwrap();
                    let _ = send.send(service.execute(request));
                });
                wait.recv_timeout(Duration::from_secs(2)).unwrap();
                let response = observe.recv_timeout(Duration::from_millis(750));
                drop(held);
                response
            });
            assert_eq!(
                result
                    .expect("metadata read waited behind the journal fold")
                    .unwrap(),
                document,
            );
        }
    }

    fn final_metadata_poll(service: &StorageService, request: &SessionStorageRequest) -> usize {
        let checks = std::cell::Cell::new(0);
        service
            .execute_with_cancellation(request.clone(), &|| {
                checks.set(checks.get() + 1);
                false
            })
            .unwrap();
        checks.get() - 1
    }

    #[test]
    fn metadata_read_keeps_its_published_document_across_a_concurrent_compare_exchange() {
        use SessionStorageRequest::*;
        use SessionStorageResponse::Metadata;
        for kind in crate::tests::backends() {
            let f = crate::tests::Fixture::new(kind);
            let key = "settings";
            let write = |expected_etag, model| CompareExchangeMetadata {
                lease: f.lease.clone(),
                operation_id: Uuid::new_v4(),
                key: key.into(),
                expected_etag,
                value: Some(serde_json::json!({"model":model})),
            };
            let old = f.service.execute(write(None, "first")).unwrap();
            let Metadata {
                document: Some(doc),
            } = &old
            else {
                panic!("missing written metadata");
            };
            let read = ReadMetadata {
                session: f.descriptor.session.clone(),
                key: key.into(),
            };
            // Calibrate the last poll on the same intact small document;
            // chunking may add earlier checks before the document is hydrated.
            let after_hydration = final_metadata_poll(&f.service, &read);
            let checks = std::cell::Cell::new(0);
            let committed = std::cell::RefCell::new(None);
            let answer = f
                .service
                .execute_with_cancellation(read.clone(), &|| {
                    let seen = checks.get();
                    checks.set(seen + 1);
                    if seen == after_hydration {
                        let reply = f
                            .service
                            .execute(write(Some(doc.etag.clone()), "second"))
                            .unwrap();
                        *committed.borrow_mut() = Some(reply);
                    }
                    false
                })
                .unwrap();
            assert_eq!(answer, old, "the response must own one complete version");
            assert_eq!(
                Some(f.service.execute(read).unwrap()),
                committed.into_inner()
            );
        }
    }

    #[test]
    fn a_published_metadata_document_is_not_returned_after_retirement() {
        use SessionStorageRequest::*;
        for kind in crate::tests::backends() {
            let f = crate::tests::Fixture::new(kind);
            let key = "model-selection.json";
            f.service
                .execute(CompareExchangeMetadata {
                    lease: f.lease.clone(),
                    operation_id: Uuid::new_v4(),
                    key: key.into(),
                    expected_etag: None,
                    value: Some(serde_json::json!({"model":"old chat"})),
                })
                .unwrap();
            let read = ReadMetadata {
                session: f.descriptor.session.clone(),
                key: key.into(),
            };
            let after_hydration = final_metadata_poll(&f.service, &read);
            let checks = std::cell::Cell::new(0);
            let replacement = std::cell::RefCell::new(None);
            let result = f.service.execute_with_cancellation(read, &|| {
                let seen = checks.get();
                checks.set(seen + 1);
                // The final check is after the file read. Interleave real
                // maintenance commands using the same session ID and path.
                if seen == after_hydration {
                    f.service
                        .execute(Delete {
                            lease: f.lease.clone(),
                            operation_id: Uuid::new_v4(),
                        })
                        .unwrap();
                    let SessionStorageResponse::Session { descriptor } = f
                        .service
                        .execute(Create {
                            config_root: f.root.path().to_owned(),
                            workspace_path: f.descriptor.workspace_path.clone(),
                            session_id: f.descriptor.session.session_id,
                            parent_session_id: None,
                        })
                        .unwrap()
                    else {
                        panic!("missing new reservation");
                    };
                    assert_eq!(descriptor.local_path, f.descriptor.local_path);
                    let SessionStorageResponse::Writer { lease, .. } = f
                        .service
                        .execute(AcquireWriter {
                            session: descriptor.session.clone(),
                        })
                        .unwrap()
                    else {
                        panic!("missing new writer")
                    };
                    let new = f
                        .service
                        .execute(CompareExchangeMetadata {
                            lease,
                            operation_id: Uuid::new_v4(),
                            key: key.into(),
                            expected_etag: None,
                            value: Some(serde_json::json!({"model":"recreated chat"})),
                        })
                        .unwrap();
                    *replacement.borrow_mut() = Some((descriptor.session, new));
                }
                false
            });
            assert_eq!(checks.get(), after_hydration + 1);
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("incarnation is retired")
            );
            let (session, value) = replacement.into_inner().unwrap();
            assert_eq!(
                f.service
                    .execute(ReadMetadata {
                        session,
                        key: key.into()
                    })
                    .unwrap(),
                value
            );
        }
    }

    #[test]
    fn cold_writer_joins_an_already_running_display_replay() {
        use SessionStorageRequest::*;
        let mut fixture = crate::tests::Fixture::new(BackendKind::Jsonl);
        fixture.append(vec![crate::tests::text("saved history")]);
        fixture
            .service
            .execute(ReleaseWriter {
                lease: fixture.lease.clone(),
            })
            .unwrap();
        let service = &fixture.service;
        let session = &fixture.descriptor.session;
        let (ready_tx, ready_rx) = mpsc::channel();
        let (continue_tx, continue_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let reader = scope.spawn(move || {
                let entered = std::cell::Cell::new(false);
                service.execute_with_cancellation(
                    OpenDisplaySnapshot {
                        session: session.clone(),
                    },
                    &|| {
                        if !entered.get()
                            && service
                                .state
                                .try_lock()
                                .is_ok_and(|state| state.preparing_writer.as_ref() == Some(session))
                        {
                            entered.set(true);
                            ready_tx.send(()).unwrap();
                            continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                        false
                    },
                )
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let canceled = service.execute_with_cancellation(
                AcquireWriter {
                    session: session.clone(),
                },
                &|| true,
            );
            continue_tx.send(()).unwrap();
            assert!(format!("{:#}", canceled.unwrap_err()).contains("storage read canceled"));
            reader.join().unwrap().unwrap();
        });
        crate::diagnostics::reset();
        service
            .execute(AcquireWriter {
                session: session.clone(),
            })
            .unwrap();
        assert_eq!(crate::diagnostics::get().decoded, 0);
    }

    #[test]
    fn pinned_display_reads_do_not_wait_for_serialized_journal_work() {
        use SessionStorageRequest::*;
        use SessionStorageResponse as Response;

        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let service = StorageService::new(BackendKind::Jsonl);
        let Response::Session { descriptor } = service
            .execute(Create {
                config_root: root.path().to_owned(),
                workspace_path: workspace.path().to_owned(),
                session_id: proteus_contracts::domain::new_session_id(),
                parent_session_id: None,
            })
            .unwrap()
        else {
            panic!("expected session descriptor");
        };
        let session = descriptor.session.clone();
        let _writer = service
            .execute(AcquireWriter {
                session: session.clone(),
            })
            .unwrap();
        let Response::Snapshot { snapshot } = service
            .execute(OpenSnapshot {
                session: session.clone(),
            })
            .unwrap()
        else {
            panic!("expected snapshot");
        };
        let key = "pinned-display".to_owned();
        let value = serde_json::json!({"rows": [0, 1, 2]});
        let response = service
            .execute(WriteCache {
                session: session.clone(),
                key: key.clone(),
                source: snapshot.clone(),
                value: value.clone(),
            })
            .unwrap();
        assert!(matches!(response, Response::CacheWritten { etag: Some(_) }));

        let (open, read, candidates) = std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            // A strict fold holds this lock until its complete snapshot is verified.
            let state = service.state.lock().unwrap();
            let path = descriptor.local_path.unwrap();
            let service = &service;
            let root = root.path().to_owned();
            scope.spawn(move || {
                let open = service.execute(Open { path });
                let read = service.execute(ReadCache {
                    session,
                    key,
                    source: Some(snapshot),
                });
                let candidates = service.execute(ListCandidates {
                    config_root: root,
                    workspace_path: None,
                });
                let _ = tx.send((open, read, candidates));
            });
            let result = rx.recv_timeout(Duration::from_secs(2));
            drop(state);
            result.expect("pinned display reads waited for the journal lock")
        });
        assert!(matches!(open.unwrap(), Response::Session { .. }));
        assert!(
            matches!(candidates.unwrap(), Response::Candidates { sessions } if sessions.len() == 1)
        );
        assert!(matches!(
            read.unwrap(),
            Response::Metadata { document: Some(document) } if document.value == value
        ));
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
pub use conversation::repack::{RepackReport, export_repacked};

#[cfg(test)]
mod writer_history_reply_tests {
    use super::*;
    use crate::tests::{Fixture, backends, text};
    use proteus_contracts::{
        domain::{
            AgentTask, HistoryCompactionReport, new_execution_id, new_record_id, new_thread_id,
            new_turn_id,
        },
        storage::journal::{HistoryMutationKind, TurnOpened},
    };

    fn projected(
        service: &StorageService,
        request: &SessionStorageRequest,
    ) -> Result<SessionStorageResponse> {
        service.with_writer_history_reply(request, |mut response, history| {
            let messages = match &mut response {
                SessionStorageResponse::Resumed { state } => &mut state.conversation.messages,
                SessionStorageResponse::CommittedTurn { state } => &mut state.messages,
                _ => unreachable!("writer history response"),
            };
            assert!(messages.is_empty());
            messages.extend_from_slice(history);
            Ok(response)
        })
    }

    #[test]
    fn queued_writer_history_reads_cancel_while_state_stays_locked() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        for kind in backends() {
            let mut f = Fixture::new(kind);
            f.append(vec![text("saved row")]);
            let service = &f.service;
            for request in [
                SessionStorageRequest::Resume {
                    lease: f.lease.clone(),
                },
                SessionStorageRequest::ReadCommittedTurn {
                    lease: f.lease.clone(),
                    thread_id: new_thread_id(),
                    turn_id: new_turn_id(),
                },
                SessionStorageRequest::ReadExecutionState {
                    lease: f.lease.clone(),
                },
            ] {
                let cancelled = AtomicBool::new(false);
                thread::scope(|scope| {
                    let held = service.state.lock().unwrap();
                    let (ready_tx, ready_rx) = mpsc::channel();
                    let (tx, rx) = mpsc::channel();
                    let request = request.clone();
                    let cancelled = &cancelled;
                    scope.spawn(move || {
                        ready_tx.send(()).unwrap();
                        let result = service.execute_with_cancellation(request, &|| {
                            cancelled.load(Ordering::Relaxed)
                        });
                        let _ = tx.send(result);
                    });
                    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    cancelled.store(true, Ordering::Relaxed);
                    let result = rx.recv_timeout(Duration::from_secs(2));
                    drop(held);
                    let error = result
                        .expect("canceled writer read waited for the storage mutex")
                        .unwrap_err();
                    assert!(error.to_string().contains("storage read canceled"));
                });
                assert!(
                    service.execute(request).is_ok(),
                    "writer lease is still valid"
                );
            }
        }
    }

    #[test]
    fn queued_history_pages_cancel_before_waiting_for_the_state_lock() {
        use std::sync::mpsc;

        let mut f = Fixture::new(BackendKind::Jsonl);
        f.append(vec![text("saved row")]);
        let service = &f.service;
        let SessionStorageResponse::Snapshot { snapshot } = service
            .execute(SessionStorageRequest::OpenSnapshot {
                session: f.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!("expected snapshot");
        };
        for request in [
            SessionStorageRequest::ReadRecords {
                snapshot: snapshot.clone(),
                after_seq: 0,
                limit: 1,
            },
            SessionStorageRequest::ReadDisplayRecords {
                snapshot: snapshot.clone(),
                after_seq: 0,
                limit: 1,
            },
        ] {
            thread::scope(|scope| {
                let held = service.state.lock().unwrap();
                let (tx, rx) = mpsc::channel();
                scope.spawn(move || {
                    let _ = tx.send(service.execute_with_cancellation(request, &|| true));
                });
                let result = rx.recv_timeout(Duration::from_secs(2));
                drop(held);
                let error = result
                    .expect("canceled page waited for storage state")
                    .unwrap_err();
                assert_eq!(error.to_string(), "storage read canceled");
            });
        }
    }

    #[test]
    fn queued_writer_context_cancels_without_waking_the_lease() {
        use std::sync::mpsc;
        let mut f = Fixture::new(BackendKind::Jsonl);
        let mut opening = f.append(vec![text("seed")]);
        let turn_id = new_turn_id();
        opening.expected.session_seq += 1;
        opening.expected.history_revision += 1;
        opening.operation_id = new_record_id();
        opening.attribution.execution_id = Some(new_execution_id());
        opening.attribution.turn_id = Some(turn_id);
        opening.entry = JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("test cold writer", f.descriptor.workspace_path.clone()),
            intent: None,
            base_history_revision: opening.expected.history_revision,
            module_epoch: 0,
            config_snapshot: serde_json::json!({}),
        });
        f.service
            .execute(SessionStorageRequest::Commit { commit: opening })
            .unwrap();
        f.service
            .execute(SessionStorageRequest::HibernateWriter {
                lease: f.lease.clone(),
            })
            .unwrap();
        let request = SessionStorageRequest::ReadWriterModelContextBeforeTurn {
            lease: f.lease.clone(),
            turn_id,
        };
        let service = &f.service;
        let result = thread::scope(|scope| {
            let held = service.state.lock().unwrap();
            let (send, receive) = mpsc::channel();
            let request = request.clone();
            scope.spawn(move || {
                let _ = send.send(service.execute_with_cancellation(request, &|| true));
            });
            let result = receive.recv_timeout(Duration::from_secs(1));
            drop(held);
            result.expect("canceled writer context waited for storage")
        });
        assert_eq!(result.unwrap_err().to_string(), "storage read canceled");
        assert!(
            service.state.lock().unwrap().writers[&f.lease.session]
                .fold
                .is_none()
        );
        assert_eq!(
            service.execute(request).unwrap(),
            SessionStorageResponse::ModelContext {
                observations: Vec::new()
            }
        );
    }

    #[test]
    fn writer_history_projection_pins_the_fold_and_revalidates_every_read() {
        for kind in backends() {
            let mut f = Fixture::new(kind);
            let mut seed = text("before \"escape\"\n 🦀");
            seed.metadata = serde_json::json!({"provider":{"value":[null,["nested",3]]}}).into();
            f.append(vec![seed.clone()]);

            let resume = SessionStorageRequest::Resume {
                lease: f.lease.clone(),
            };
            let thread_id = new_thread_id();
            let turn_id = new_turn_id();
            let committed = SessionStorageRequest::ReadCommittedTurn {
                lease: f.lease.clone(),
                thread_id,
                turn_id,
            };
            let check = |f: &Fixture, request: &SessionStorageRequest| {
                let expected = f.service.execute(request.clone()).unwrap();
                let actual = projected(&f.service, request).unwrap();
                assert_eq!(actual, expected);
            };
            check(&f, &resume);
            check(&f, &committed);
            for request in [&resume, &committed] {
                f.service
                    .with_writer_history_reply(request, |_, history| {
                        assert_eq!(history, std::slice::from_ref(&seed));
                        let _writer = f
                            .service
                            .state
                            .try_lock()
                            .expect("encoding must not hold the storage mutex");
                        Ok(())
                    })
                    .unwrap();
            }

            let (resumed, resume_pin) = f
                .service
                .capture_writer_history_reply(&resume, &|| false)
                .unwrap();
            let (settled, committed_pin) = f
                .service
                .capture_writer_history_reply(&committed, &|| false)
                .unwrap();
            assert!(Arc::ptr_eq(&resume_pin, &committed_pin));
            let SessionStorageResponse::Resumed { state } = resumed else {
                panic!()
            };
            let SessionStorageResponse::CommittedTurn { state: turn } = settled else {
                panic!()
            };
            assert_eq!(state.conversation.revision, turn.revision);
            assert_eq!(turn.changed_compactions, 0);
            assert!(state.conversation.messages.is_empty() && turn.messages.is_empty());

            let appended = text("append");
            let mut replacement = f.append(vec![appended.clone()]);
            let SessionStorageResponse::ExecutionState { revision, .. } = f
                .service
                .execute(SessionStorageRequest::ReadExecutionState {
                    lease: f.lease.clone(),
                })
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(resume_pin.as_slice(), &[seed.clone()]);
            assert_eq!(committed_pin.as_slice(), &[seed]);
            check(&f, &resume);
            check(&f, &committed);
            let (_, append_pin) = f
                .service
                .capture_writer_history_reply(&resume, &|| false)
                .unwrap();
            assert_eq!(append_pin.len(), 2);
            assert_eq!(append_pin[1], appended);

            let mut opening = replacement.clone();
            opening.expected = revision;
            opening.operation_id = new_record_id();
            opening.attribution.execution_id = Some(new_execution_id());
            opening.attribution.thread_id = Some(thread_id);
            opening.attribution.turn_id = Some(turn_id);
            opening.entry = JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new(
                    "synthetic append and replacement",
                    f.descriptor.workspace_path.clone(),
                ),
                intent: None,
                base_history_revision: revision.history_revision,
                module_epoch: 0,
                config_snapshot: serde_json::json!({}),
            });
            let SessionStorageResponse::Committed { ack } = f
                .service
                .execute(SessionStorageRequest::Commit { commit: opening })
                .unwrap()
            else {
                panic!()
            };
            replacement.expected = ack.revision;
            replacement.operation_id = new_record_id();
            replacement.attribution.thread_id = Some(thread_id);
            replacement.attribution.turn_id = Some(turn_id);
            let JournalEntry::HistoryMutated(mutation) = &mut replacement.entry else {
                panic!()
            };
            let newest = text("replacement");
            mutation.messages = vec![newest.clone()];
            mutation.mutation = HistoryMutationKind::Replace;
            mutation.previous_revision = revision.history_revision;
            mutation.new_revision = revision.history_revision + 1;
            let mut compaction = HistoryCompactionReport::unchanged(2, None);
            compaction.changed = true;
            mutation.compaction = Some(compaction);
            f.service
                .execute(SessionStorageRequest::Commit {
                    commit: replacement,
                })
                .unwrap();
            assert_eq!(append_pin.len(), 2);
            check(&f, &resume);
            check(&f, &committed);
            let (_, replaced_pin) = f
                .service
                .capture_writer_history_reply(&resume, &|| false)
                .unwrap();
            assert_eq!(replaced_pin.as_slice(), &[newest]);

            let SessionStorageResponse::CommittedTurn { state } =
                projected(&f.service, &committed).unwrap()
            else {
                panic!()
            };
            assert_eq!(state.changed_compactions, 1);
            let foreign = SessionStorageRequest::ReadCommittedTurn {
                lease: f.lease.clone(),
                thread_id: new_thread_id(),
                turn_id,
            };
            check(&f, &foreign);
            let SessionStorageResponse::CommittedTurn { state } =
                projected(&f.service, &foreign).unwrap()
            else {
                panic!()
            };
            assert_eq!(state.changed_compactions, 0);

            f.service
                .execute(SessionStorageRequest::ReleaseWriter {
                    lease: f.lease.clone(),
                })
                .unwrap();
            for request in [resume, committed] {
                let expected = f.service.execute(request.clone()).unwrap_err();
                let actual = projected(&f.service, &request).unwrap_err();
                assert_eq!(actual.to_string(), expected.to_string());
                assert!(matches!(
                    actual.downcast_ref::<SessionStorageFailure>(),
                    Some(SessionStorageFailure::InvalidWriterLease)
                ));
            }
        }
    }
}
