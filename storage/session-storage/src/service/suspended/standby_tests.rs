use super::*;
use crate::tests::{Fixture, text};
use proteus_contracts::{
    contracts::{ModelCallOrigin, OperationOwner, StorageRecordAttribution},
    domain::{
        AgentTask, ModelRef, new_exchange_id, new_execution_id, new_record_id, new_thread_id,
        new_turn_id,
    },
    model_standard::CanonicalModelRequest,
    storage::journal::{ModelRequestRecorded, ModelRequestSummaryRecorded, TurnOpened},
};

fn fixture() -> Fixture {
    let mut f = Fixture::with_service(StorageService::conversation());
    let large = "a".repeat(64 << 10);
    f.append(
        (0..4096)
            .map(|i| text(if i < 64 { &large } else { "short" }))
            .collect(),
    );
    f
}

#[test]
fn durable_requests_park_and_recover_before_retry_with_the_original_ack() {
    for summary in [false, true] {
        let f = fixture();
        let mut state = f.service.lock_state().unwrap();
        let fold = state.writer_fold(&f.lease).unwrap();
        let pin = fold.validation.history_snapshot();
        let expected = fold.revision();
        drop(state);
        let mut commit = StorageCommit {
            lease: f.lease.clone(),
            operation_id: new_record_id(),
            expected,
            timestamp_ms: 100,
            attribution: StorageRecordAttribution {
                execution_id: Some(new_execution_id()),
                thread_id: Some(new_thread_id()),
                turn_id: Some(new_turn_id()),
            },
            entry: JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("test", f.descriptor.workspace_path.clone()),
                intent: None,
                base_history_revision: expected.history_revision,
                module_epoch: 0,
                config_snapshot: serde_json::json!({}),
            }),
        };
        let send = |commit: &StorageCommit| {
            let req = SessionStorageRequest::Commit {
                commit: commit.clone(),
            };
            let SessionStorageResponse::Committed { ack } = f.service.execute(req).unwrap() else {
                panic!()
            };
            ack
        };
        commit.expected = send(&commit).revision;
        commit.operation_id = new_record_id();
        let request =
            CanonicalModelRequest::new(ModelRef::new("synthetic", "model"), vec![text("request")]);
        commit.entry = if summary {
            JournalEntry::ModelRequestSummaryRecorded(ModelRequestSummaryRecorded {
                exchange_id: new_exchange_id(),
                origin: ModelCallOrigin::Direct,
                owner: OperationOwner::Workflow,
                encoded_request_bytes: crate::io::compact_json_len(&request).unwrap(),
                message_count: request.messages.len(),
                tool_count: request.tools.len(),
                model: request.model,
                operation: request.operation,
                limits: request.limits,
                reasoning: request.reasoning,
            })
        } else {
            JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                exchange_id: new_exchange_id(),
                origin: ModelCallOrigin::Direct,
                owner: OperationOwner::Workflow,
                request,
            })
        };
        let ack = send(&commit);
        let mut state = f.service.lock_state().unwrap();
        assert!(state.writers[&f.lease.session].fold.is_none());
        let SavedHead::Parked(parked) = &state.suspended.as_ref().unwrap().head else {
            panic!()
        };
        // Force a cache miss in the second case. Durable data is untouched.
        if summary {
            parked.truncate_for_test();
        }
        crate::diagnostics::reset();
        let fold = state.writer_fold(&f.lease).unwrap();
        assert_eq!(crate::diagnostics::get().decoded > 0, summary);
        assert_eq!(fold.validation.history(), pin.as_slice());
        assert_eq!(fold.revision(), ack.revision);
        drop(state);
        assert_eq!(send(&commit), ack);
        commit.timestamp_ms += 1;
        assert!(
            f.service
                .execute(SessionStorageRequest::Commit { commit })
                .is_err()
        );
    }
}

#[test]
fn image_reuse_extends_only_the_retained_prefix_and_replacement_drops_it() {
    let mut f = fixture();
    let original = f
        .service
        .lock_state()
        .unwrap()
        .writer_fold(&f.lease)
        .unwrap()
        .validation
        .history_snapshot();
    f.service
        .lock_state()
        .unwrap()
        .park_waiting_writer(&f.lease);
    let extra = text("new tail");
    let mut append = f.append(vec![extra.clone()]);
    let mut state = f.service.lock_state().unwrap();
    state.park_waiting_writer(&f.lease);
    let SavedHead::Parked(parked) = &state.suspended.as_ref().unwrap().head else {
        panic!()
    };
    assert_eq!(parked.tail_rows_for_test(), 1);
    let fold = state.writer_fold(&f.lease).unwrap();
    assert_eq!(
        &fold.validation.history()[..original.len()],
        original.as_slice()
    );
    assert_eq!(fold.validation.history().last(), Some(&extra));
    append.operation_id = new_record_id();
    append.expected = fold.revision();
    let JournalEntry::HistoryMutated(change) = &mut append.entry else {
        panic!()
    };
    change.previous_revision = append.expected.history_revision;
    change.new_revision = change.previous_revision + 1;
    change.mutation = proteus_contracts::storage::journal::HistoryMutationKind::Replace;
    change.messages = vec![text("replacement")];
    state.commit(append).unwrap();
    state.park_waiting_writer(&f.lease);
    assert!(state.suspended.is_none());
    assert_eq!(
        state.writer_fold(&f.lease).unwrap().validation.history()[0].display_text(),
        "replacement"
    );
    assert_eq!(original.len(), 4096);
}

#[test]
fn snapshot_and_usage_keep_the_stage_and_commit_prefix_wakes_the_writer() {
    use SessionStorageRequest as Request;
    use SessionStorageResponse as Response;
    let mut f = fixture();
    let session = f.lease.session.clone();
    let mut state = f.service.lock_state().unwrap();
    let revision = state.writer_fold(&f.lease).unwrap().revision();
    let row = state.writer_fold(&f.lease).unwrap().validation.history()[0].clone();
    state.park_waiting_writer(&f.lease);
    drop(state);
    crate::diagnostics::reset();
    let Response::Snapshot { snapshot } = f
        .service
        .execute(Request::OpenSnapshot {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(snapshot.revision, revision);
    let usage = Request::ReadUsage {
        snapshot: snapshot.clone(),
    };
    let response = f.service.execute(usage.clone()).unwrap();
    usage.validate_response(&response).unwrap();
    f.service
        .execute(Request::ReleaseSnapshot { snapshot })
        .unwrap();
    f.service
        .execute(Request::HibernateWriter {
            lease: f.lease.clone(),
        })
        .unwrap();
    assert!(f.service.lock_state().unwrap().parked(&session).is_some());
    let mut request = f.append(vec![text("valid")]);
    request.expected = f
        .service
        .lock_state()
        .unwrap()
        .writer_fold(&f.lease)
        .unwrap()
        .revision();
    f.service
        .lock_state()
        .unwrap()
        .park_waiting_writer(&f.lease);
    let mut stale = request.clone();
    stale.expected = StorageRevision::default();
    assert!(f.service.commit_prefix(&stale, &[(0, row.id)]).is_none());
    assert!(f.service.lock_state().unwrap().parked(&session).is_some());
    let restored = f.service.commit_prefix(&request, &[(0, row.id)]).unwrap();
    assert_eq!(restored, [row]);
    assert!(f.service.lock_state().unwrap().parked(&session).is_none());
    assert_eq!(crate::diagnostics::get().decoded, 0);
}

#[test]
fn failed_capture_leaves_writer_live_and_does_not_retry_an_unchanged_prefix() {
    let f = fixture();
    let mut state = f.service.lock_state().unwrap();
    let fold = state.writer_fold(&f.lease).unwrap();
    let path = f.descriptor.local_path.as_ref().unwrap();
    let revision = fold.revision();
    let missing = path.join("absent");
    assert!(!crate::fold::Parked::prepare(&missing, fold));
    assert!(!crate::fold::Parked::prepare(path, fold));
    assert_eq!(fold.revision(), revision);
    assert_eq!(fold.validation.history().len(), 4096);
}
