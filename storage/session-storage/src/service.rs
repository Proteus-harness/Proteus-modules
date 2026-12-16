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

    /// Cancel read-only work without interrupting durable operations.
    pub fn execute_with_cancellation(
        &self,
        request: SessionStorageRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStorageResponse> {
        use SessionStorageRequest::*;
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
                document: cache::read_cache(&session, &key, source)?,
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
                let mut state = self.lock_state()?;
                let (prepared, released_history) =
                    state.prepare_snapshot(locator::decode(session)?)?;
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
                let mut state = self.lock_state()?;
                let sole_snapshot = !display_page && state.snapshots.len() == 1;
                let reader = views::checked_snapshot(&mut state.snapshots, &snapshot)?;
                let (records, next_after_seq) = if display_page {
                    reader.display_page(after_seq, limit)?
                } else {
                    reader.page(after_seq, limit, sole_snapshot)?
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
            ReadConversation { snapshot, point } => Ok(SessionStorageResponse::Conversation {
                conversation: self.lock_state()?.read_conversation(snapshot, point)?,
            }),
            Resume { lease } => {
                let state = self
                    .lock_state()?
                    .writer_fold(&lease)?
                    .resume(lease.session.session_id);
                Ok(SessionStorageResponse::Resumed { state })
            }
            ReadExecutionState { lease } => {
                let mut state = self.lock_state()?;
                let fold = state.writer_fold(&lease)?;
                Ok(SessionStorageResponse::ExecutionState {
                    revision: fold.revision(),
                    interrupted_turns: fold.validation.interrupted_turns(),
                    explicit_history_prefix_len: self
                        .conversation_only
                        .then(|| fold.validation.explicit_history_prefix_len()),
                })
            }
            ReadCommittedTurn {
                lease,
                thread_id,
                turn_id,
            } => {
                let mut state = self.lock_state()?;
                let fold = state.writer_fold(&lease)?;
                let (messages, changed_compactions) =
                    fold.validation.committed_history(thread_id, turn_id);
                Ok(SessionStorageResponse::CommittedTurn {
                    state: StorageCommittedTurn {
                        messages,
                        changed_compactions,
                        revision: fold.revision(),
                    },
                })
            }
            ReadModelContextBeforeTurn { snapshot, turn_id } => {
                Ok(SessionStorageResponse::ModelContext {
                    observations: self
                        .lock_state()?
                        .read_model_context_before_turn(snapshot, turn_id)?,
                })
            }
            ReadWriterModelContextBeforeTurn { lease, turn_id } => {
                let observations = self
                    .lock_state()?
                    .writer_fold(&lease)?
                    .model_context
                    .before_turn(turn_id)
                    .context("model context requested outside the latest admitted turn")?;
                Ok(SessionStorageResponse::ModelContext { observations })
            }
            WriteCache {
                session,
                key,
                source,
                value,
            } => self.lock_state()?.write_cache(session, key, source, value),
            ReadMetadata { session, key } => {
                let _state = self.lock_state()?;
                let dir = checked_path(&session)?;
                Ok(SessionStorageResponse::Metadata {
                    document: crate::metadata::read(&dir, &key)?,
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
                let _state = self.lock_state()?;
                objects::read_blob(session, blob.sha256, objects::ReadSize::Exact(blob.bytes))
            }
            ReadBlobByHash {
                session,
                sha256,
                max_bytes,
            } => {
                let _state = self.lock_state()?;
                objects::read_blob(session, sha256, objects::ReadSize::UpTo(max_bytes))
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

fn release_allocator_pages() {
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
                let fold = match saved
                    .filter(|_| !self.tokens.is_empty())
                    .and_then(|saved| saved.restore_conversation(source))
                {
                    Some(fold) => fold,
                    None => source.restore_fold(id)?,
                };
                return Ok(self.fold.insert(fold));
            }
            WriterSource::Journal { journal, head } => (journal, head),
        };
        if suspended
            .as_ref()
            .is_some_and(|saved| saved.session() == session)
        {
            journal.recover(dir, id)?;
            if let Some((saved, fold)) = suspended
                .take()
                .and_then(|saved| saved.restore_journal(dir, kind))
            {
                *head = Some(saved);
                return Ok(self.fold.insert(fold));
            }
        }
        journal.recover(dir, id)?;
        if let Some(fold) = journal.restore_fold(id)? {
            *head = None;
            return Ok(self.fold.insert(fold));
        }
        let stamps = catalog::source_stamp(dir, kind)?;
        let blobs = catalog::durable::blob_stamps(dir);
        let (source, fold) = kind.replay_projected::<Fold, false>(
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
