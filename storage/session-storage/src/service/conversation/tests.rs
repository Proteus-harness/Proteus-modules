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
