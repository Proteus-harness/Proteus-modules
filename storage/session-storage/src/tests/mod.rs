use super::*;
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_PAGE_BYTE_BUDGET, SessionStorageFailure, SessionStorageRequest,
    SessionStorageResponse, StorageBlobRef, StorageCommit, StorageConversation,
    StorageDisplaySnapshot, StorageHistoryPoint, StorageRecordAttribution, StorageRecordPage,
    StorageRevision, StorageSessionDescriptor, StorageSnapshot, StorageWriterLease,
    storage_value_etag,
};
use proteus_contracts::storage::journal::{
    HistoryMutated, HistoryMutationKind, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalRecord,
    ModelRequestRecorded, ModelResponseOutcome, ModelResponseRecorded, TurnOpened, TurnSettled,
    TurnSettlementStatus,
};
use proteus_contracts::{
    domain::{HistoryCompactionReport, new_record_id, new_session_id, new_thread_id},
    model_standard::{
        CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
    },
};

pub(crate) struct Fixture {
    pub(crate) service: StorageService,
    pub(crate) root: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    pub(crate) descriptor: StorageSessionDescriptor,
    pub(crate) lease: StorageWriterLease,
    revision: StorageRevision,
    thread: proteus_contracts::domain::ThreadId,
}
impl Fixture {
    pub(crate) fn new(kind: BackendKind) -> Self {
        Self::with_service(StorageService::new(kind))
    }
    pub(crate) fn with_service(service: StorageService) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();

        let SessionStorageResponse::Session { descriptor } = service
            .execute(SessionStorageRequest::Create {
                config_root: root.path().to_owned(),
                workspace_path: workspace.path().to_owned(),
                session_id: new_session_id(),
                parent_session_id: None,
            })
            .unwrap()
        else {
            panic!()
        };
        assert!(
            !descriptor.local_path.clone().unwrap().exists(),
            "create is only a read-only reservation"
        );
        let SessionStorageResponse::Writer { lease, revision } = service
            .execute(SessionStorageRequest::AcquireWriter {
                session: descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        Self {
            service,
            root,
            _workspace: workspace,
            descriptor,
            lease,
            revision,
            thread: new_thread_id(),
        }
    }
    pub(crate) fn append(&mut self, messages: Vec<CanonicalMessage>) -> StorageCommit {
        let commit = self.append_record(messages);
        self.submit_append(commit.clone());
        commit
    }
    // Bulk test data does not need to retain the request after it is written.
    fn append_owned(&mut self, messages: Vec<CanonicalMessage>) {
        let commit = self.append_record(messages);
        self.submit_append(commit);
    }
    fn append_record(&self, messages: Vec<CanonicalMessage>) -> StorageCommit {
        StorageCommit {
            lease: self.lease.clone(),
            operation_id: new_record_id(),
            expected: self.revision,
            timestamp_ms: 1234,
            attribution: StorageRecordAttribution {
                execution_id: None,
                thread_id: Some(self.thread),
                turn_id: None,
            },
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: self.revision.history_revision,
                new_revision: self.revision.history_revision + 1,
                mutation: HistoryMutationKind::Append,
                messages,
                compaction: None,
                tool_results: vec![],
            }),
        }
    }
    fn submit_append(&mut self, commit: StorageCommit) {
        let SessionStorageResponse::Committed { ack } = self
            .service
            .execute(SessionStorageRequest::Commit { commit })
            .unwrap()
        else {
            panic!()
        };
        self.revision = ack.revision;
    }
    fn snapshot(&self) -> StorageSnapshot {
        let SessionStorageResponse::Snapshot { snapshot } = self
            .service
            .execute(SessionStorageRequest::OpenSnapshot {
                session: self.descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        snapshot
    }
    fn conversation(
        &self,
        snapshot: StorageSnapshot,
        point: StorageHistoryPoint,
    ) -> StorageConversation {
        let SessionStorageResponse::Conversation { conversation } = self
            .service
            .execute(SessionStorageRequest::ReadConversation { snapshot, point })
            .unwrap()
        else {
            panic!()
        };
        conversation
    }
}
pub(crate) fn backends() -> [BackendKind; 2] {
    [BackendKind::Jsonl, BackendKind::Sqlite]
}
pub(crate) fn text(value: &str) -> CanonicalMessage {
    CanonicalMessage::text(MessageRole::User, value)
}

mod cache;
mod history_match;
mod journal;
mod metadata;
mod ownership;

mod performance;

mod paging;

mod display;
mod model_context;
mod persisted_hooks;
mod usage;
#[cfg(all(unix, feature = "private-conversation"))]
pub(crate) use usage::mixed_request_fixture;

mod prefix;
mod residency;
mod retention;
mod seek;
