//! The transport hint must never select the revision or change its content.
use super::*;
use SessionStorageRequest as Request;
use SessionStorageResponse as Response;
use proteus_contracts::domain::new_turn_id;

fn fingerprint(rows: &[CanonicalMessage]) -> String {
    use ring::digest::{Context, SHA256, digest};
    let mut sha = Context::new(&SHA256);
    for row in rows {
        sha.update(digest(&SHA256, &serde_json::to_vec(row).unwrap()).as_ref());
    }
    crate::io::digest_hex(sha.finish())
}

fn committed(f: &Fixture) -> Request {
    Request::ReadCommittedTurn {
        lease: f.lease.clone(),
        thread_id: f.thread,
        turn_id: new_turn_id(),
    }
}

fn compare(f: &Fixture, req: Request, hint: &[CanonicalMessage], hit: bool) {
    let expected = f.service.execute(req.clone()).unwrap();
    let response = f
        .service
        .with_history_match_reply(
            req,
            hint.len(),
            &fingerprint(hint),
            &|| false,
            |mut reply, rows| {
                assert_eq!(rows.is_none(), hit);
                let slot = match &mut reply {
                    Response::CommittedTurn { state } => &mut state.messages,
                    Response::Conversation { conversation } => &mut conversation.messages,
                    _ => panic!("unexpected reply"),
                };
                assert!(slot.is_empty());
                slot.extend_from_slice(rows.unwrap_or(hint));
                Ok(reply)
            },
        )
        .unwrap();
    assert_eq!(response, expected);
}

#[test]
fn exact_append_and_replace_fall_back_to_the_same_authoritative_read() {
    for backend in backends() {
        let mut f = Fixture::new(backend);
        let mut rows = vec![text("before")];
        f.append(rows.clone());
        compare(&f, committed(&f), &rows, true);
        let mut wrong = rows.clone();
        wrong[0].metadata = serde_json::json!({"not":"the same row"});
        compare(&f, committed(&f), &wrong, false);
        let snapshot = f.snapshot();
        let read = Request::ReadConversation {
            snapshot,
            point: StorageHistoryPoint::Current,
        };
        compare(&f, read.clone(), &rows, true);
        let extra = text("append");
        f.append(vec![extra.clone()]);
        compare(&f, committed(&f), &rows, false);
        compare(&f, read.clone(), &rows, true);
        rows.push(extra);
        compare(&f, committed(&f), &rows, true);
        compare(&f, read, &rows, false);
        let newer = vec![text("changed"), text("append")];
        let mut replace = f.append_record(newer.clone());
        let JournalEntry::HistoryMutated(m) = &mut replace.entry else {
            unreachable!()
        };
        m.mutation = HistoryMutationKind::Replace;
        f.submit_append(replace);
        compare(&f, committed(&f), &rows, false);
        compare(&f, committed(&f), &newer, true);
    }
}

#[test]
fn cold_history_receipt_survives_append_and_rejects_a_same_length_replacement() {
    for backend in backends() {
        let mut f = Fixture::new(backend);
        let mut rows = vec![CanonicalMessage::text(
            MessageRole::User,
            "z".repeat(3 << 20),
        )];
        f.append_owned(rows.clone());
        compare(&f, committed(&f), &rows, true);
        let tail = text("tail");
        f.append_owned(vec![tail.clone()]);
        rows.push(tail);
        compare(&f, committed(&f), &rows, true);
        f.service
            .with_writer_history_reply(&committed(&f), |_, messages| {
                assert!(messages[0].parts.is_cold());
                Ok(())
            })
            .unwrap();
        let mut replace = f.append_record(vec![text("different prefix"), rows[1].clone()]);
        let JournalEntry::HistoryMutated(change) = &mut replace.entry else {
            panic!()
        };
        change.mutation = HistoryMutationKind::Replace;
        f.submit_append(replace);
        compare(&f, committed(&f), &rows, false);
    }
}

#[test]
fn stale_lease_invalid_snapshot_and_cancellation_never_get_a_receipt() {
    for backend in backends() {
        let mut f = Fixture::new(backend);
        let rows = [text("exact")];
        f.append(rows.to_vec());
        compare(&f, committed(&f), &rows, true);
        let mut stale = committed(&f);
        let Request::ReadCommittedTurn { lease, .. } = &mut stale else {
            unreachable!()
        };
        lease.token = uuid::Uuid::new_v4();
        let mut snapshot = f.snapshot();
        snapshot.content_sha256 = "f".repeat(64);
        let invalid = Request::ReadConversation {
            snapshot,
            point: StorageHistoryPoint::Current,
        };
        for (request, cancel) in [(stale, false), (invalid, false), (committed(&f), true)] {
            let result = f.service.with_history_match_reply::<()>(
                request,
                1,
                &fingerprint(&rows),
                &|| cancel,
                |_, _| panic!("data returned without validation"),
            );
            assert!(result.is_err());
        }
    }
}
