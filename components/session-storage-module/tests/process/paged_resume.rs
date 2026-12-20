use super::*;
use proteus_contracts::standard_process_authority::SESSION_STORAGE_PAGED_RESUME_FEATURE as FEATURE;

fn page(lease: &StorageWriterLease, offset: usize, revision: Option<StorageRevision>) -> Value {
    let mut params = json!(SessionStorageRequest::Resume {
        lease: lease.clone()
    });
    params["resume_page"] = json!({
        "offset": offset, "revision": revision, "remaining_bytes": 512 * 1024 * 1024,
    });
    params
}

#[test]
fn paging_is_opt_in_and_preserves_the_legacy_resume_without_a_cursor() {
    for offered in [&[][..], &[FEATURE][..]] {
        let (mut client, manifest) = Client::with_features("conversation", offered);
        assert_eq!(manifest, json!(offered));
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let session = create(&mut client, root.path(), workspace.path()).session;
        let (lease, _) = acquire(&mut client, &session);
        assert!(resume(&mut client, &lease).messages.is_empty());
        client.send_params(page(&lease, 0, None));
        let reply = client.receive();
        if offered.is_empty() {
            assert!(reply.get("error").is_some());
        } else {
            assert_eq!(
                reply["result"]["resume_page"],
                json!({
                    "lease": lease, "offset": 0, "total": 0, "done": true,
                })
            );
            assert_eq!(
                reply["result"]["state"]["conversation"]["messages"],
                json!([])
            );
        }
    }
}

#[test]
fn split_at_encoded_byte_limit_and_fence_every_continuation() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (mut client, _) = Client::with_features("conversation", &[FEATURE]);
    let session = create(&mut client, root.path(), workspace.path()).session;
    let (lease, start) = acquire(&mut client, &session);
    // Together the two bodies fit as UTF-8 but not as escaped wire JSON.
    let a = CanonicalMessage::text(MessageRole::User, "\\".repeat(1024 * 1024));
    let b = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(2 * 1024 * 1024));
    let first = commit(&mut client, append(lease.clone(), start, a.clone()));
    let revision = commit(
        &mut client,
        append(lease.clone(), first.revision, b.clone()),
    )
    .revision;
    client.execute(SessionStorageRequest::HibernateWriter {
        lease: lease.clone(),
    });
    client.send_params(page(&lease, 0, None));
    let mut reply = client.receive()["result"].take();
    assert_eq!(
        reply
            .as_object_mut()
            .unwrap()
            .remove("resume_page")
            .unwrap(),
        json!({"lease":lease,"offset":0,"total":2,"done":false})
    );
    let SessionStorageResponse::Resumed { state } = serde_json::from_value(reply).unwrap() else {
        panic!()
    };
    assert_eq!(state.conversation.revision, revision);
    assert_eq!(state.conversation.messages, [a]);

    let next = page(&lease, 1, Some(revision));
    let mut stale_token = next.clone();
    stale_token["lease"]["token"] = json!(new_record_id());
    let mut stale_generation = next.clone();
    stale_generation["lease"]["generation"] = json!(new_record_id());
    let mut exhausted = next.clone();
    exhausted["resume_page"]["remaining_bytes"] = json!(1024);
    for bad in [
        page(&lease, 1, None),
        page(&lease, 0, Some(revision)),
        page(&lease, 2, Some(revision)),
        stale_token,
        stale_generation,
        exhausted,
    ] {
        client.send_params(bad);
        assert!(client.receive().get("error").is_some());
    }
    client.send_params(next.clone());
    let mut reply = client.receive()["result"].take();
    assert_eq!(
        reply
            .as_object_mut()
            .unwrap()
            .remove("resume_page")
            .unwrap(),
        json!({"lease":lease,"offset":1,"total":2,"done":true})
    );
    let SessionStorageResponse::Conversation { conversation } =
        serde_json::from_value(reply).unwrap()
    else {
        panic!()
    };
    assert_eq!(conversation.revision, revision);
    assert_eq!(conversation.messages, [b]);

    commit(
        &mut client,
        append(
            lease,
            revision,
            CanonicalMessage::text(MessageRole::User, "new"),
        ),
    );
    client.send_params(next);
    assert!(client.receive().get("error").is_some());
}
