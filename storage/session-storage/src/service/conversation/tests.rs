use super::*;
use crate::tests::mixed_request_fixture;
use proteus_contracts::domain::ModelUsageStatus;

#[test]
fn mixed_request_metadata_round_trips_through_detached_and_replay_usage() {
    let (fixture, identity, expected) = mixed_request_fixture();
    let dir = fixture.descriptor.local_path.as_ref().unwrap();
    drop(fixture.service);
    let owner = owner(dir).unwrap().unwrap();
    let id = identity.session.session_id;
    let round_trip = |budget| {
        let (snapshot, actual_revision, _) =
            validated_snapshot_with_usage_budget(&owner, id, None, None, budget, &|| false)
                .unwrap();
        assert_eq!(actual_revision, identity.revision);
        assert_eq!(snapshot.fingerprint(), identity.content_sha256);
        snapshot
    };
    assert_eq!(expected.requests.len(), 2);
    assert_eq!(expected.requests[0].status, ModelUsageStatus::Completed);
    let archived = &expected.requests[1];
    assert_eq!(archived.status, ModelUsageStatus::Error);
    assert_eq!(archived.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(archived.max_output_tokens, Some(321));
    let total = expected
        .requests
        .iter()
        .map(|row| {
            std::mem::size_of::<ModelRequestUsage>()
                + row.model.provider.len()
                + row.model.model.len()
                + row.reasoning_effort.as_ref().map_or(0, String::len)
        })
        .sum::<usize>();
    let resident = round_trip(total);
    assert_eq!(
        resident.projected_usage().unwrap().as_deref(),
        Some(&expected)
    );

    // Lower the test-only allowance to select the same read path used when a
    // detached projection does not fit. The journal itself has just two calls.
    let replay = round_trip(total - 1);
    assert!(replay.projected_usage().unwrap().is_none());
    let mut replay = SnapshotState::new(identity, replay, true, None).unwrap();
    assert_eq!(
        replay.fold_usage(&|| false).unwrap().into_snapshot(id),
        expected
    );
}

#[test]
fn wide_replay_pages_appends_before_the_display_limit_without_losing_rows() {
    use crate::tests::{Fixture, text};
    let mut f = Fixture::with_service(StorageService::conversation());
    let id = f.descriptor.session.session_id;
    let payload = "z".repeat(2 * 1024 * 1024);
    let mut messages = Vec::new();
    let first = text(&payload);
    for row in std::iter::once(first.clone()).chain((1..17).map(|_| text(&payload))) {
        messages.push(row.id);
        f.append(vec![row]);
    }
    let owner = owner(f.descriptor.local_path.as_ref().unwrap())
        .unwrap()
        .unwrap();
    drop(f.service);
    let (snapshot, fold) = replay(&owner, id, &|| false, |fold, record, _| {
        if record.session_seq == 4 {
            assert!(fold.validation.history()[0].parts.is_cold());
        }
        fold.apply_replayed(id, record.into(), |_| {})
    })
    .unwrap();
    assert_eq!(snapshot.revision(), fold.revision());
    let mut expected = HashContext::new();
    open_tail(&owner)
        .unwrap()
        .visit_after(0, |row| {
            expected.update(row.body);
            Ok(())
        })
        .unwrap();
    assert_eq!(snapshot.fingerprint(), lower_hex(&expected.finalize()));
    assert!(snapshot.tail.verified_tail().is_ok());
    let rows = fold.validation.history();
    assert!(rows.iter().map(|m| m.id).eq(messages));
    assert!(rows[0] == first, "replay changed the paged message");
}

#[test]
fn replay_live_suffix_persists_exact_order_and_fingerprint_across_small_batches() {
    use crate::tests::{Fixture, text};
    use proteus_contracts::storage::journal::{HistoryMutated, HistoryMutationKind};
    use std::time::Instant;

    let mut fixture = Fixture::new(BackendKind::Jsonl);
    fixture.append(vec![text("sealed")]);
    let dir = fixture.descriptor.local_path.as_ref().unwrap();
    let id = fixture.descriptor.session.session_id;
    fixture
        .service
        .execute(SessionStorageRequest::ReleaseWriter {
            lease: fixture.lease,
        })
        .unwrap();
    activate_conversation(dir, id).unwrap();
    let owner = owner(dir).unwrap().unwrap();
    let mut expected = HashContext::new();
    prepared::load_prepared(&owner.root)
        .unwrap()
        .open_stage(|_, _, body| {
            expected.update(body);
            Ok(())
        })
        .unwrap();

    let benchmark_rows = std::env::var("PROTEUS_REPLAY_SAMPLE_ROWS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok());
    let count = benchmark_rows.unwrap_or(259);
    let large_row = "L".repeat(96 * 1024);
    let middle_row = "M".repeat(24 * 1024);
    let ordinary_row = "x".repeat(72);
    let mut previous = position(owner.source_revision);
    let mut writer = CanonicalWriter::open(
        &owner.root,
        &prepared::carrier(&owner.launch),
        previous.session_seq,
    )
    .unwrap();
    let mut messages = Vec::new();
    for i in 0..count {
        // Force tiny batches on both sides of standalone medium/large rows.
        let payload = match i {
            34 | 204 => &large_row,
            70 | 123 => &middle_row,
            _ => &ordinary_row,
        };
        let current = CanonicalRevision {
            session_seq: previous.session_seq + 1,
            history_revision: previous.history_revision + 1,
        };
        let message = text(&format!("{i:06}: {payload}"));
        messages.push(message.id);
        let record = JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: Uuid::new_v4(),
            session_seq: current.session_seq,
            timestamp_ms: 1000 + i as i64,
            session_id: id,
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: previous.history_revision,
                new_revision: current.history_revision,
                mutation: HistoryMutationKind::Append,
                messages: vec![message],
                compaction: None,
                tool_results: Vec::new(),
            }),
        };
        let body = serde_json::to_vec(&record).unwrap();
        expected.update(&body);
        writer
            .append(CanonicalAppend {
                previous,
                current,
                record_id: record.record_id,
                body: &body,
            })
            .unwrap();
        previous = current;
    }
    drop(writer);
    let expected = lower_hex(&expected.finalize());
    let run = || {
        replay(&owner, id, &|| false, |fold, row, _| {
            fold.apply_replayed(id, row.into(), |_| {})?;
            Ok(())
        })
        .unwrap()
    };
    let populated = run();
    assert_eq!(populated.0.fingerprint(), expected);
    assert_eq!(populated.0.revision(), revision(previous));
    let history = populated.1.validation.history();
    assert_eq!(history.len(), count + 1);
    assert!(history[1..].iter().map(|message| message.id).eq(messages));
    drop(populated);

    let polls = std::cell::Cell::new(0usize);
    let canceled = || {
        polls.set(polls.get() + 1);
        polls.get() >= 36
    };
    let error = replay(&owner, id, &canceled, |fold, row, _| {
        fold.apply_replayed(id, row.into(), |_| {})?;
        Ok(())
    })
    .err()
    .expect("Stop must not publish a partial snapshot");
    assert_eq!(error.to_string(), "Conversation read canceled");
    assert_eq!(polls.get(), 36);

    if benchmark_rows.is_some() {
        let mut milliseconds = Vec::new();
        for _ in 0..9 {
            let start = Instant::now();
            let (snapshot, _) = run();
            milliseconds.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(snapshot.fingerprint(), expected);
        }
        milliseconds.sort_by(|a, b| a.total_cmp(b));
        eprintln!("{count} live rows, native pinned replay milliseconds: {milliseconds:?}");
    }
}
