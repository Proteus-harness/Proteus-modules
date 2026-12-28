use super::*;
use proteus_contracts::{
    contracts::{ExecutionAttribution, HISTORY_REF_KEY, HistoryRowIdentity},
    domain::{new_execution_id, new_session_id, new_thread_id, new_turn_id},
    model_standard::history_message_sha256,
};

fn query(rows: &[CanonicalMessage]) -> HistorySelectionQuery {
    HistorySelectionQuery {
        attribution: ExecutionAttribution::for_turn(
            new_execution_id(),
            new_session_id(),
            new_thread_id(),
            new_turn_id(),
        ),
        revision: 42,
        cwd: PathBuf::from("/synthetic"),
        rows: rows
            .iter()
            .map(|m| HistoryRowIdentity {
                id: m.id,
                sha256: hex::encode(history_message_sha256(m).unwrap()),
            })
            .collect(),
    }
}

fn page(
    query: &HistorySelectionQuery,
    start: usize,
    messages: &[CanonicalMessage],
) -> HistoryIndexPage {
    HistoryIndexPage {
        attribution: query.attribution,
        cwd: query.cwd.clone(),
        revision: query.revision,
        total: query.rows.len(),
        start,
        messages: messages.to_vec(),
    }
}

fn refs(rows: &[CanonicalMessage], plan: &HistorySelection) -> Vec<CanonicalMessage> {
    let mut result = rows.to_vec();
    for range in &plan.hidden {
        for row in &mut result[range.clone()] {
            let hash = hex::encode(history_message_sha256(row).unwrap());
            row.parts = Default::default();
            row.metadata = json!({ (HISTORY_REF_KEY): hash }).into();
        }
    }
    result
}

fn seed(session: &Session, ids: &[String], accepted: bool) {
    drop(Store::open(session.path(""), "abc").unwrap());
    let legacy = ids
        .iter()
        .map(|id| format!("{}\n", json!({"id": id})))
        .collect::<String>();
    fs::write(session.path("index.jsonl"), legacy).unwrap();
    session.edit(|m| {
        m["exclude"] = json!(ids);
        m["notes"] = json!("pinned after last settled group");
    });
    if accepted {
        fs::copy(
            session.path("work/memory.json"),
            session.path("last-good.json"),
        )
        .unwrap();
    }
}

fn cold(
    session: &Session,
    cache: &index::Cache,
    rows: &[CanonicalMessage],
    size: usize,
) -> HistorySelection {
    let q = query(rows);
    let select = || cache.select(&session.path(""), "abc", &q).unwrap();
    assert!(select().hidden.is_empty());
    for (i, chunk) in rows.chunks(size).enumerate() {
        assert!(cache.prime(&session.path(""), &page(&q, i * size, chunk)));
    }
    let plan = select();
    assert_eq!(plan.revision, q.revision);
    assert!(!plan.hidden.is_empty());
    plan
}

fn before(
    session: &Session,
    cache: &index::Cache,
    rows: &[CanonicalMessage],
    window: u32,
) -> HookResponse {
    let input = ContextPreparationInput::from_request(request(rows))
        .with_reason("codex_pre_turn")
        .with_token_estimate(Some(999_999))
        .with_window_tokens(Some(window));
    let output = ContextPreparationOutput::unchanged(input.messages.clone());
    invoke(
        &HookEvent::BeforeContext {
            input,
            output,
            model_capabilities: None,
            target: None,
        },
        session.path(""),
        "abc",
        &mut Host::default(),
        DEFAULT_TARGET,
        cache,
    )
    .unwrap()
}

fn send(session: &Session, cache: &index::Cache, rows: &[CanonicalMessage]) -> HookResponse {
    let mut req = request(rows);
    req.metadata = json!({"proteus/per_result_projection_v1": true,
        "previous_model_usage":{"resultId": rows.last().unwrap().id, "inputTokens": 1234}});
    let mut store = Store::open(session.path(""), "abc").unwrap();
    project(&req, &mut store, DEFAULT_TARGET, cache, || Ok(())).unwrap()
}

// Request-only annotations have fresh transport IDs. Compare their complete
// payload and placement, and require byte-for-byte identical original rows.
fn same_projection(a: HookResponse, b: HookResponse) {
    let HookResponse::ModelContext { messages: left, .. } = a else {
        panic!("expected model context")
    };
    let HookResponse::ModelContext {
        messages: right, ..
    } = b
    else {
        panic!("expected indexed context")
    };
    assert!(!index::has_refs(&right));
    assert_eq!(left.len(), right.len());
    for (a, b) in left.iter().zip(right) {
        if a.parts
            .first()
            .is_some_and(|p| p.scope == PartScope::Request)
        {
            assert_eq!(a.role, b.role);
            assert_eq!(a.parts[0].payload, b.parts[0].payload);
            assert_eq!(a.parts[0].scope, b.parts[0].scope);
        } else {
            assert_eq!(*a, b);
        }
    }
}

pub(super) fn exchange(id: &str, body: &str) -> [CanonicalMessage; 2] {
    [
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new(id, "exec_command", json!({"cmd":"git status"})),
            }],
        ),
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok(id.into(), body),
            }],
        )
        .with_tool_call_id(id.into()),
    ]
}

#[test]
fn legacy_draft_pages_match_full_preparation_model_markers_and_return() {
    let plain = Session::new();
    let indexed = Session::new();
    let cache = index::Cache::default();
    let full = index::Cache::default();
    let mut rows = vec![
        CanonicalMessage::text(MessageRole::User, "anchor"),
        hidden_item(),
    ];
    let [a, ra] = exchange("a", "one");
    let [b, rb] = exchange("b", "two");
    rows.extend([a, b, rb, ra]);
    for _ in 0..3 {
        rows.push(CanonicalMessage::text(MessageRole::Assistant, "same"));
    }
    rows.push(CanonicalMessage::text(MessageRole::User, "next"));
    let blocks = blocks::scan(&rows);
    let ids = [
        blocks[0].id.clone(),
        blocks[1].id.clone(),
        blocks[3].id.clone(),
    ];
    for s in [&plain, &indexed] {
        seed(s, &ids, false);
    }
    let plan = cold(&indexed, &cache, &rows, 1);
    assert_eq!(plan.hidden, [1..6, 6..7, 8..9]);
    assert_eq!(indexed.json("last-good.json")["exclude"], json!([]));
    assert_eq!(
        fs::read_dir(indexed.path("archive/blocks"))
            .unwrap()
            .count(),
        0
    );
    let reduced = refs(&rows, &plan);
    assert_eq!(
        before(&plain, &full, &rows[..9], 64_000),
        before(&indexed, &cache, &reduced[..9], 64_000)
    );
    assert_eq!(indexed.json("last-good.json")["baseRevision"], 1);
    for id in &ids {
        let name = format!("archive/blocks/{id}.txt");
        assert_eq!(
            fs::read(plain.path(&name)).unwrap(),
            fs::read(indexed.path(&name)).unwrap()
        );
    }
    let mut canonical = rows.clone();
    let mut sparse = reduced.clone();
    for i in 0..4 {
        if i > 0 {
            let pair = exchange(&format!("step-{i}"), "ok");
            canonical.extend(pair.clone());
            sparse.extend(pair);
        }
        same_projection(
            send(&plain, &full, &canonical),
            send(&indexed, &cache, &sparse),
        );
        for path in [
            "meter.json",
            "index.jsonl",
            "notes-position",
            "last-good.json",
        ] {
            assert_eq!(
                fs::read(plain.path(path)).unwrap(),
                fs::read(indexed.path(path)).unwrap()
            );
        }
    }
    for s in [&plain, &indexed] {
        s.edit(|m| m["exclude"] = json!([]));
    }
    let good = indexed.json("last-good.json");
    assert_eq!(
        send(&indexed, &cache, &sparse),
        HookResponse::RequireHistory
    );
    assert_eq!(indexed.json("last-good.json"), good);
    assert!(
        cache
            .select(&indexed.path(""), "abc", &query(&rows))
            .is_none()
    );
    same_projection(
        send(&plain, &full, &canonical),
        send(&indexed, &cache, &canonical),
    );
    assert_eq!(indexed.json("last-good.json")["exclude"], json!([]));
}

#[test]
fn stale_reordered_or_partial_references_and_changed_neighbors_retry_before_commit() {
    let session = Session::new();
    let cache = index::Cache::default();
    let rows = conversation();
    let id = blocks::scan(&rows)[0].id.clone();
    seed(&session, &[id], false);
    let plan = cold(&session, &cache, &rows, 2);
    let reduced = refs(&rows, &plan);
    let mut wrong = reduced.clone();
    wrong[1].metadata[HISTORY_REF_KEY] = json!("0".repeat(64));
    let mut out_of_order = reduced.clone();
    out_of_order.swap(1, 2);
    let mut partial = reduced.clone();
    partial[2] = rows[2].clone();
    let mut new_prelude = reduced.clone();
    new_prelude.insert(1, hidden_item());
    let mut reused = reduced.clone();
    reused.extend(exchange("a", "another result"));
    for invalid in [
        wrong,
        out_of_order,
        partial,
        new_prelude,
        reused,
        reduced[..3].to_vec(),
    ] {
        assert_eq!(
            send(&session, &cache, &invalid),
            HookResponse::RequireHistory
        );
    }
    assert_eq!(
        before(&session, &cache, &reduced, 1),
        HookResponse::RequireHistory
    );
    assert_eq!(
        send(&session, &index::Cache::default(), &reduced),
        HookResponse::RequireHistory
    );
    assert_eq!(session.json("last-good.json")["baseRevision"], 0);
    assert!(!session.path("meter.json").exists());
    assert_eq!(
        fs::read_dir(session.path("archive/blocks"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn page_stream_is_bound_to_query_and_late_duplicate_invalidates_earlier_pair() {
    let session = Session::new();
    let cache = index::Cache::default();
    let path = session.path("");
    let mut rows = conversation();
    seed(&session, &[blocks::scan(&rows)[0].id.clone()], false);
    rows.splice(4..4, exchange("a", "duplicate"));
    let q = query(&rows);
    let start = || assert!(cache.select(&path, "abc", &q).unwrap().hidden.is_empty());
    start();
    assert!(!cache.prime(&path, &page(&q, 1, &rows[1..3])));
    start();
    let mut stale = page(&q, 0, &rows[..1]);
    stale.revision += 1;
    assert!(!cache.prime(&path, &stale));
    start();
    let mut changed = page(&q, 0, &rows[..1]);
    changed.messages[0].metadata = json!({"running":true}).into();
    assert!(!cache.prime(&path, &changed));
    start();
    assert!(cache.prime(&path, &page(&q, 0, &rows[..4])));
    assert!(!cache.prime(&path, &page(&q, 4, &rows[4..])));
    start();
    assert_eq!(session.json("last-good.json")["baseRevision"], 0);
}

#[test]
fn cancel_or_oversize_tail_discards_unpublished_files_and_rows() {
    let session = Session::new();
    let cache = index::Cache::default();
    let path = session.path("");
    let mut rows = conversation();
    seed(&session, &[blocks::scan(&rows)[0].id.clone()], false);
    rows.splice(4..4, (0..257).map(|_| hidden_item()));
    let q = query(&rows);
    let files = || fs::read_dir(&path).unwrap().count();
    let initial = files();
    assert!(cache.select(&path, "abc", &q).unwrap().hidden.is_empty());
    assert!(cache.prime(&path, &page(&q, 0, &rows[..4])));
    assert_eq!(files(), initial + 1);
    let retry = query(&rows);
    assert!(
        cache
            .select(&path, "abc", &retry)
            .unwrap()
            .hidden
            .is_empty()
    );
    assert_eq!(files(), initial);
    assert!(cache.prime(&path, &page(&retry, 0, &rows[..200])));
    assert!(!cache.prime(&path, &page(&retry, 200, &rows[200..])));
    assert_eq!(files(), initial);
    assert_eq!(session.json("last-good.json")["baseRevision"], 0);
}

#[test]
fn warm_index_replays_hidden_probe_and_preserves_ordinals_on_extension() {
    let session = Session::new();
    let cache = index::Cache::default();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "start")];
    for id in ["one", "two", "three"] {
        rows.extend(exchange(id, "same"));
    }
    rows.push(CanonicalMessage::text(MessageRole::User, "pending"));
    seed(&session, &[blocks::scan(&rows)[0].id.clone()], true);
    let _ = send(&session, &cache, &rows);
    let plan = cache
        .select(&session.path(""), "abc", &query(&rows))
        .unwrap();
    assert_eq!(plan.hidden, [1..3]);
    let mut reduced = refs(&rows, &plan);
    reduced.pop();
    rows.pop();
    same_projection(
        send(&session, &cache, &rows),
        send(&session, &cache, &reduced),
    );
    assert_eq!(session.json("meter.json")["repeatedCheck"], true);
    reduced.splice(1..1, exchange("earlier", "same"));
    assert_eq!(
        send(&session, &cache, &reduced),
        HookResponse::RequireHistory
    );
}

#[test]
fn accepted_exclusions_prime_many_small_rows_and_large_bodies_without_archiving_twice() {
    for mixed in [false, true] {
        let session = Session::new();
        let cache = index::Cache::default();
        let mut rows = vec![CanonicalMessage::text(MessageRole::User, "anchor")];
        if mixed {
            rows.extend(
                (0..4096)
                    .map(|i| CanonicalMessage::text(MessageRole::Assistant, format!("small {i}"))),
            );
        }
        for i in 0..64 {
            let body = format!("{i}:{}", "y".repeat(64 * 1024));
            if mixed {
                rows.extend(exchange(&format!("pair-{i}"), &body));
            } else {
                rows.push(CanonicalMessage::text(MessageRole::Assistant, body));
            }
        }
        rows.push(CanonicalMessage::text(MessageRole::User, "next"));
        let ids = blocks::scan(&rows)
            .into_iter()
            .map(|b| b.id)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), if mixed { 4160 } else { 64 });
        seed(&session, &ids, true);
        let plan = cold(&session, &cache, &rows, 37);
        assert_eq!(plan.hidden.len(), ids.len());
        assert!(plan.hidden.iter().cloned().flatten().eq(1..rows.len() - 1));
        let reduced = refs(&rows, &plan);
        let HookResponse::ModelContext { messages, .. } = send(&session, &cache, &reduced) else {
            panic!()
        };
        assert_eq!(messages.len(), 4);
        assert_eq!(session.json("meter.json")["excluded"], ids.len());
        assert_eq!(
            session.json("meter.json")["estimatedHistoryTokens"],
            crate::remote_history::estimate_messages(&rows)
        );
        assert_eq!(
            fs::read_dir(session.path("archive/blocks"))
                .unwrap()
                .count(),
            0
        );
    }
}

#[test]
fn cold_pages_keep_the_same_cache_advice_and_count_only_visible_savings() {
    let plain = Session::new();
    let indexed = Session::new();
    let mut rows = vec![
        CanonicalMessage::text(MessageRole::User, "start"),
        CanonicalMessage::text(MessageRole::Assistant, "hidden".repeat(40_000)),
        CanonicalMessage::text(MessageRole::Assistant, "v".repeat(96_000)),
        CanonicalMessage::text(MessageRole::User, "next"),
    ];
    let id = blocks::scan(&rows)[0].id.clone();
    for session in [&plain, &indexed] {
        seed(session, std::slice::from_ref(&id), true);
        let mut req = request(&rows);
        req.limits.max_input_tokens = None;
        measured(session, &req);
    }
    // Exercise the cold path even though measured() seeded the restart index.
    fs::remove_file(indexed.path("selection.cache")).unwrap();
    // Core primes the admitted user turn, never a partial sampling history.
    // The following exchange lands in both views after the opening projection.
    let cache = index::Cache::default();
    let plan = cold(&indexed, &cache, &rows, 1);
    rows.extend(exchange("new", "ok"));
    let run = |session: &Session, rows: &[CanonicalMessage], cache: &index::Cache| {
        let mut req = request(rows);
        req.limits.max_input_tokens = None;
        req.metadata = json!({"previous_model_usage": {
            "resultId": rows.last().unwrap().id, "inputTokens": 150_000, "cachedInputTokens": 148_000
        }});
        let mut store = Store::open(session.path(""), "abc").unwrap();
        project(&req, &mut store, DEFAULT_TARGET, cache, || Ok(())).unwrap()
    };
    same_projection(
        run(&plain, &rows, &index::Cache::default()),
        run(&indexed, &refs(&rows, &plan), &cache),
    );
    let meter = indexed.json("meter.json");
    assert_eq!(meter, plain.json("meter.json"));
    assert_eq!(meter["excluded"], 1);
    assert_eq!(meter["softBatchTokens"], 40_000);
    assert!((24_000..25_000).contains(&meter["estimatedSelectableTokens"].as_u64().unwrap()));
    assert_eq!(meter["targetBand"], 0);
}

#[test]
fn restarted_worker_reuses_only_verified_committed_groups() {
    let session = Session::new();
    let path = session.path("");
    let file = session.path("selection.cache");
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "anchor")];
    rows.extend(exchange("old", &"private result".repeat(16_384)));
    rows.push(CanonicalMessage::text(MessageRole::User, "pending"));
    let ids = [blocks::scan(&rows)[0].id.clone()];
    seed(&session, &ids, false);
    let old = index::Cache::default();
    let original = cold(&session, &old, &rows, 1);
    assert!(!file.exists(), "uncommitted draft must not be cached");
    let reduced = refs(&rows, &original);
    let first = send(&session, &old, &reduced);
    drop(old);
    let cache_bytes = fs::read(&file).unwrap();
    assert!(cache_bytes.len() < 2048);
    let before_index = fs::read(session.path("index.jsonl")).unwrap();
    use std::os::unix::fs::MetadataExt;
    let identity = fs::metadata(&file).unwrap().ino();
    let cache = index::Cache::default();
    let mut next = query(&rows);
    next.revision += 1;
    assert_eq!(
        cache.select(&path, "abc", &next).unwrap().hidden,
        original.hidden
    );
    same_projection(first, send(&session, &cache, &reduced));
    assert_eq!(before_index, fs::read(session.path("index.jsonl")).unwrap());
    assert_eq!(cache_bytes, fs::read(&file).unwrap());
    assert_eq!(
        identity,
        fs::metadata(&file).unwrap().ino(),
        "unchanged file was replaced"
    );

    // A changed row cannot be selected by ID alone, even with a valid file.
    let mut changed = next;
    changed.rows[2].sha256 = "a".repeat(64);
    assert!(
        index::Cache::default()
            .select(&path, "abc", &changed)
            .unwrap()
            .hidden
            .is_empty()
    );
    let mut collision = reduced.clone();
    collision.extend(exchange("old", "duplicate"));
    assert_eq!(
        send(&session, &cache, &collision),
        HookResponse::RequireHistory
    );
    session.edit(|m| m["exclude"] = json!([]));
    assert_eq!(
        send(&session, &cache, &reduced),
        HookResponse::RequireHistory
    );
    let _ = send(&session, &cache, &rows);
    assert!(!file.exists());
}

#[test]
fn bad_restart_hints_never_consume_a_draft_or_authorize_exclusion() {
    use std::os::unix::fs::symlink;
    let session = Session::new();
    let rows = conversation();
    let file = session.path("selection.cache");
    seed(&session, &[blocks::scan(&rows)[0].id.clone()], true);
    let _ = send(&session, &index::Cache::default(), &rows);
    let mut bytes = fs::read(&file).unwrap();
    let miss = || {
        let plan = index::Cache::default()
            .select(&session.path(""), "abc", &query(&rows))
            .unwrap();
        assert!(plan.hidden.is_empty());
        assert_eq!(session.json("last-good.json")["baseRevision"], 0);
    };
    fs::write(&file, &bytes[..bytes.len() - 1]).unwrap();
    miss();
    bytes[10] ^= 1;
    fs::write(&file, &bytes).unwrap();
    miss();
    fs::File::create(&file)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    miss();
    bytes[10] ^= 1;
    fs::remove_file(&file).unwrap();
    let target = session.path("work/forged.cache");
    fs::write(&target, &bytes).unwrap();
    symlink(&target, &file).unwrap();
    miss();
    fs::remove_file(&file).unwrap();
    fs::hard_link(&target, &file).unwrap();
    miss();
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(matches!(
        send(&session, &index::Cache::default(), &rows),
        HookResponse::ModelContext { .. }
    ));
}

#[test]
fn a_retired_shell_exchange_does_not_force_repriming_the_whole_archive() {
    let indexed = Session::new();
    let plain = Session::new();
    let generation = new_execution_id();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "anchor")];
    rows.extend(exchange("ordinary", "done"));
    for (id, name, args, meta) in [
        (
            "launch",
            "exec_command",
            json!({"cmd":"cargo test"}),
            json!({"exec_generation":generation,"session_id":42,"exited":false}),
        ),
        (
            "end",
            "write_stdin",
            json!({"session_id":42,"chars":""}),
            json!({"exec_generation":generation,"exited":true}),
        ),
    ] {
        rows.push(CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new(id, name, args),
            }],
        ));
        rows.push(
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok(id.into(), "output").with_metadata(meta),
                }],
            )
            .with_tool_call_id(id.into()),
        );
    }
    rows.push(CanonicalMessage::text(MessageRole::User, "next"));
    let ids: Vec<_> = blocks::scan(&rows).into_iter().map(|b| b.id).collect();
    assert_eq!(ids.len(), 3);
    for session in [&plain, &indexed] {
        seed(session, &ids, true);
        let _ = send(session, &index::Cache::default(), &rows);
    }
    let restart = index::Cache::default();
    let plan = restart
        .select(&indexed.path(""), "abc", &query(&rows))
        .unwrap();
    assert_eq!(plan.hidden.as_slice(), &[1..3]);
    let mut reduced = refs(&rows, &plan);
    same_projection(
        send(&plain, &index::Cache::default(), &rows),
        send(&indexed, &restart, &reduced),
    );
    // Without a matching exit, the launch must reappear in both views.
    reduced.drain(5..7);
    rows.drain(5..7);
    same_projection(
        send(&plain, &index::Cache::default(), &rows),
        send(&indexed, &restart, &reduced),
    );
    assert_eq!(indexed.json("last-good.json")["exclude"], json!([ids[0]]));
}

#[test]
fn small_additions_batch_only_the_restart_hint_not_the_visible_edit() {
    let session = Session::new();
    let cache = index::Cache::default();
    let path = session.path("");
    let file = session.path("selection.cache");
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "question")];
    for i in 0..546 {
        let text = if i == 545 {
            "x".repeat(80_000)
        } else {
            format!("result-{i}")
        };
        rows.extend(exchange(&i.to_string(), &text));
    }
    rows.push(CanonicalMessage::text(MessageRole::User, "next"));
    let ids: Vec<_> = blocks::scan(&rows).into_iter().map(|b| b.id).collect();
    seed(&session, &ids[..512], true);
    let _ = send(&session, &cache, &rows);
    let base = fs::read(&file).unwrap();
    let q = query(&rows);
    let opening = cache.select(&path, "abc", &q).unwrap();
    assert_eq!(opening.hidden.len(), 512);
    let reduced = refs(&rows, &opening);
    let edit = |ids: &[String]| session.edit(|m| m["exclude"] = json!(ids));
    for count in [513, 543] {
        edit(&ids[..count]);
        let step = send(&session, &cache, &reduced);
        assert_eq!(
            session.json("last-good.json")["exclude"],
            json!(ids[..count])
        );
        assert!(
            session
                .path(&format!("archive/blocks/{}.txt", ids[count - 1]))
                .is_file()
        );
        assert_eq!(cache.select(&path, "abc", &q).unwrap().hidden.len(), count);
        assert_eq!(fs::read(&file).unwrap(), base);
        let cold = index::Cache::default();
        let plan = cold.select(&path, "abc", &q).unwrap();
        assert_eq!(plan.hidden, opening.hidden);
        same_projection(step, send(&session, &cold, &refs(&rows, &plan)));
    }
    edit(&ids[..544]);
    let _ = send(&session, &cache, &reduced);
    let persisted = || {
        index::Cache::default()
            .select(&path, "abc", &q)
            .unwrap()
            .hidden
            .len()
    };
    assert_eq!(persisted(), 544);
    edit(&ids[..545]);
    let _ = send(&session, &cache, &reduced);
    assert_eq!(persisted(), 544);
    edit(&ids);
    let _ = send(&session, &cache, &reduced);
    assert_eq!(persisted(), 546, "a large addition must not be deferred");
    edit(&ids[1..]);
    assert_eq!(
        send(&session, &cache, &reduced),
        HookResponse::RequireHistory
    );
    let _ = send(&session, &cache, &rows);
    assert_eq!(persisted(), 545, "an explicit restore must drop its hint");
}

#[test]
fn restart_with_a_pending_edit_reuses_only_accepted_groups() {
    let plain = Session::new();
    let indexed = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "anchor")];
    rows.push(hidden_item());
    rows.extend(exchange("old", &"archived\n".repeat(32_768)));
    rows.push(hidden_item());
    rows.extend(exchange("new", "следующий ответ 🦀"));
    rows.push(CanonicalMessage::text(MessageRole::User, "continue"));
    let ids: Vec<_> = blocks::scan(&rows).into_iter().map(|b| b.id).collect();
    assert_eq!(ids.len(), 2);
    for session in [&plain, &indexed] {
        seed(session, &ids[..1], false);
        let _ = send(session, &index::Cache::default(), &rows);
        session.edit(|m| m["exclude"] = json!(ids));
    }
    let cache = index::Cache::default();
    let plan = cache
        .select(&indexed.path(""), "abc", &query(&rows))
        .unwrap();
    assert_eq!(plan.hidden.as_slice(), &[1..4]);
    let reduced = refs(&rows, &plan);
    let archive = format!("archive/blocks/{}.txt", ids[1]);
    assert!(!indexed.path(&archive).exists());
    assert_eq!(indexed.json("last-good.json")["exclude"], json!(ids[..1]));
    let full = index::Cache::default();
    let end = rows.len() - 1;
    assert_eq!(
        before(&plain, &full, &rows[..end], 64_000),
        before(&indexed, &cache, &reduced[..end], 64_000)
    );
    assert_eq!(indexed.json("last-good.json")["exclude"], json!(ids));
    assert_eq!(
        fs::read(indexed.path(&archive)).unwrap(),
        fs::read(plain.path(&archive)).unwrap()
    );
    same_projection(send(&plain, &full, &rows), send(&indexed, &cache, &reduced));
    for path in [
        "index.jsonl",
        "meter.json",
        "last-good.json",
        "work/memory.json",
    ] {
        assert_eq!(
            fs::read(indexed.path(path)).unwrap(),
            fs::read(plain.path(path)).unwrap()
        );
    }
    assert_eq!(
        cache
            .select(&indexed.path(""), "abc", &query(&rows))
            .unwrap()
            .hidden,
        [1..4, 4..7]
    );
}

#[test]
fn pending_edit_is_rechecked_before_committing_any_archive() {
    let session = Session::new();
    let rows = conversation();
    let ids: Vec<_> = blocks::scan(&rows).into_iter().map(|b| b.id).collect();
    assert_eq!(ids.len(), 2);
    seed(&session, &ids[..1], false);
    let _ = send(&session, &index::Cache::default(), &rows);
    let good = session.json("last-good.json");
    session.edit(|m| m["exclude"] = json!(ids));
    let cache = index::Cache::default();
    let plan = cache
        .select(&session.path(""), "abc", &query(&rows))
        .unwrap();
    assert_eq!(plan.hidden.as_slice(), &[1..3]);
    let reduced = refs(&rows, &plan);
    // The user restores the one group represented by references after selection.
    session.edit(|m| m["exclude"] = json!(ids[1..]));
    let draft = session.json("work/memory.json");
    assert_eq!(
        before(&session, &cache, &reduced[..4], 64_000),
        HookResponse::RequireHistory
    );
    assert_eq!(
        send(&session, &cache, &reduced),
        HookResponse::RequireHistory
    );
    assert_eq!(session.json("last-good.json"), good);
    assert_eq!(session.json("work/memory.json"), draft);
    let archive = session.path(&format!("archive/blocks/{}.txt", ids[1]));
    assert!(!archive.exists());
    let _ = send(&session, &cache, &rows);
    assert!(archive.is_file());
    assert_eq!(session.json("last-good.json")["exclude"], json!(ids[1..]));
}

#[test]
fn pending_edit_uses_total_archive_bytes_and_rows_or_requests_bounded_pages() {
    let session = Session::new();
    let mut rows = conversation();
    rows.insert(4, CanonicalMessage::text(MessageRole::Assistant, "another"));
    let ids: Vec<_> = blocks::scan(&rows).into_iter().map(|b| b.id).collect();
    assert_eq!(ids.len(), 3);
    seed(&session, &ids[..1], false);
    let _ = send(&session, &index::Cache::default(), &rows);
    session.edit(|m| m["exclude"] = json!(ids));
    let q = query(&rows);
    let select = |last: Value| {
        let first = json!({"id": ids[0]}); // Already accepted: no estimate needed.
        let second = json!({"id": ids[1], "bytes": 32768, "first": 2, "end": 66});
        let path = session.path("index.jsonl");
        fs::write(path, format!("{first}\n{second}\n{last}\n")).unwrap();
        index::Cache::default()
            .select(&session.path(""), "abc", &q)
            .unwrap()
            .hidden
    };
    let at_limit =
        json!({"id": ids[2], "bytes": 32768, "first": 66, "end": 130, "visibleBytes": 0});
    assert_eq!(select(at_limit.clone()).as_slice(), &[1..3]);
    for (field, value) in [
        ("bytes", json!(32769)),
        ("end", json!(131)),
        ("end", json!(1)),
        ("bytes", json!("invalid")),
    ] {
        let mut line = at_limit.clone();
        line[field] = value;
        assert!(select(line).is_empty());
    }
    assert!(select(json!({"id": ids[2]})).is_empty());
    // Legacy entries are still published; they only lack size hints.
    let cache = index::Cache::default();
    let plan = cold(&session, &cache, &rows, 1);
    assert_eq!(plan.hidden.len(), 3);
    let _ = send(&session, &cache, &refs(&rows, &plan));
    assert_eq!(session.json("last-good.json")["exclude"], json!(ids));
}
