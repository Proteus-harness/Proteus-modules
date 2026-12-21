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
        wrong[0].metadata = serde_json::json!({"not":"the same row"}).into();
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

#[cfg(all(unix, feature = "private-conversation"))]
fn private_pinned_history() -> (Fixture, StorageSnapshot, Vec<CanonicalMessage>) {
    let mut fixture = Fixture::with_service(StorageService::conversation());
    let rows: Vec<_> = (0..64)
        .map(|index| text(&format!("{index} {}", "conversation text ".repeat(128))))
        .collect();
    for row in rows.iter().cloned() {
        fixture.append_owned(vec![row]);
    }
    let pinned = fixture.snapshot();
    fixture.append_owned(vec![text("a newer view must not leak through the old pin")]);
    (fixture, pinned, rows)
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn canceled_conversation_reconstruction_stops_decoding_and_keeps_its_pin() {
    let (mut f, pinned, rows) = private_pinned_history();
    for (point, expected) in [
        (StorageHistoryPoint::Current, rows.as_slice()),
        (
            StorageHistoryPoint::Revision {
                history_revision: pinned.revision.history_revision / 2,
            },
            &rows[..32],
        ),
    ] {
        let request = Request::ReadConversation {
            snapshot: pinned.clone(),
            point: point.clone(),
        };
        crate::diagnostics::reset();
        let result = f
            .service
            .execute_with_cancellation(request.clone(), &|| crate::diagnostics::get().decoded >= 2);
        let decoded = crate::diagnostics::get().decoded;
        eprintln!("ordinary point {point:?}: {decoded} decoded records");
        assert_eq!(decoded, 2, "canceled reconstruction replayed past its cut");
        assert_eq!(result.unwrap_err().to_string(), "storage read canceled");
        f.append_owned(vec![text("a writer can make progress after cancellation")]);
        let Response::Conversation { conversation } = f.service.execute(request).unwrap() else {
            panic!("a canceled read invalidated its pinned handle");
        };
        assert_eq!(conversation.messages, expected);
        assert_eq!(
            conversation.revision.history_revision,
            match point {
                StorageHistoryPoint::Revision { history_revision } => history_revision,
                _ => pinned.revision.history_revision,
            }
        );
    }
}

#[cfg(all(unix, feature = "private-conversation"))]
#[test]
fn canceled_hint_reconstruction_stops_before_producing_a_receipt() {
    let (f, pinned, rows) = private_pinned_history();
    let request = Request::ReadConversation {
        snapshot: pinned,
        point: StorageHistoryPoint::Current,
    };
    crate::diagnostics::reset();
    let result = f.service.with_history_match_reply::<()>(
        request.clone(),
        rows.len(),
        &fingerprint(&rows),
        &|| crate::diagnostics::get().decoded >= 2,
        |_, _| panic!("canceled history hint produced a receipt"),
    );
    let decoded = crate::diagnostics::get().decoded;
    eprintln!("negotiated hint: {decoded} decoded records");
    assert_eq!(decoded, 2, "canceled hint replayed past its cut");
    assert_eq!(result.unwrap_err().to_string(), "storage read canceled");
    compare(&f, request, &rows, true);
}
