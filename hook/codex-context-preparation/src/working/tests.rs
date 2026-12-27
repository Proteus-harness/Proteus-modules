use super::*;
use advice::Baseline::Cold;
use proteus_contracts::{
    contracts::{ContextPreparationInput, ContextPreparationOutput},
    domain::{ModelRef, ToolCall, ToolResult},
    model_standard::{CanonicalModelResponse, FinishReason, PartScope},
};
use serde_json::Value;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{fs, os::unix::fs::PermissionsExt};

mod adaptive;
mod excerpts;
mod indexed;
mod journal;

struct Session(tempfile::TempDir);

impl Session {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("work")).unwrap();
        fs::create_dir_all(dir.path().join("archive/blocks")).unwrap();
        Self(dir)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }
    fn json(&self, name: &str) -> Value {
        serde_json::from_slice(&fs::read(self.path(name)).unwrap()).unwrap()
    }
    fn first(&self) -> Value {
        let index = fs::read_to_string(self.path("index.jsonl")).unwrap();
        serde_json::from_str(index.lines().next().unwrap()).unwrap()
    }
    fn edit(&self, f: impl FnOnce(&mut Value)) {
        let mut m = self.json("work/memory.json");
        f(&mut m);
        fs::write(
            self.path("work/memory.json"),
            serde_json::to_vec(&m).unwrap(),
        )
        .unwrap();
    }
    fn send(&self, messages: &[CanonicalMessage]) -> Vec<CanonicalMessage> {
        let mut req = request(messages);
        req.metadata["proteus/per_result_projection_v1"] = json!(true);
        measured(self, &req)
    }
    fn prepare(
        &self,
        messages: &[CanonicalMessage],
        manual: bool,
        window: u32,
        host: &mut Host,
    ) -> HookResponse {
        let input = ContextPreparationInput::from_request(request(messages))
            .with_reason(if manual { "manual" } else { "codex_loop" })
            .with_window_tokens(Some(window))
            .with_token_estimate(Some(crate::remote_history::estimate_messages(messages)));
        let output = ContextPreparationOutput::unchanged(input.messages.clone());
        invoke(
            &HookEvent::BeforeContext {
                input,
                output,
                model_capabilities: None,
                target: None,
            },
            self.path(""),
            "abc",
            host,
            DEFAULT_TARGET,
            &index::Cache::default(),
        )
        .unwrap()
    }
}

#[derive(Default)]
struct Host(AtomicU32);
impl HookModuleHost for Host {
    fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
        Ok(false)
    }
    fn complete_model_json(&self, req: String) -> Result<String, ProcessModuleError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        assert!(!req.contains("Working context:"));
        assert!(!req.contains("proteus/unbound_terminals_v1"));
        assert!(!req.contains("proteus/result_excerpt_v1"));
        assert!(!req.contains("[OCM: middle omitted;"));
        serde_json::to_string(&CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "checkpoint"),
            vec![],
            FinishReason::Stop,
        ))
        .map_err(error)
    }
}

fn request(messages: &[CanonicalMessage]) -> CanonicalModelRequest {
    let mut req = CanonicalModelRequest::new(ModelRef::new("test", "test"), messages.to_vec());
    req.limits.max_input_tokens = Some(64000);
    req
}

fn conversation() -> Vec<CanonicalMessage> {
    vec![
        CanonicalMessage::text(MessageRole::User, "preserve me"),
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("a", "exec_command", json!({"cmd":"cargo test"})),
            }],
        ),
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("a".into(), "large output".repeat(2000)),
            }],
        )
        .with_tool_call_id("a".into()),
        CanonicalMessage::text(MessageRole::Assistant, "visible answer"),
        CanonicalMessage::text(MessageRole::User, "latest request"),
    ]
}

#[test]
fn projection_restores_whole_blocks_and_never_edits_the_journal() {
    let s = Session::new();
    let original = conversation();
    assert_eq!(s.send(&original).len(), 6);
    let id = s.first()["id"].as_str().unwrap().to_owned();
    s.edit(|m| {
        m["notes"] = json!("tests passed");
        m["exclude"] = json!([id]);
    });
    let result = s.send(&original);
    assert_eq!(result.len(), 5);
    assert_eq!(result[1], original[0]);
    assert_eq!(result[2], original[3]);
    assert_eq!(result[4], original[4]);
    assert_eq!(result[0].parts[0].scope, PartScope::Request);
    assert!(
        serde_json::to_string(&result[3])
            .unwrap()
            .contains("tests passed")
    );
    let meter = s.json("meter.json");
    assert_eq!(meter["windowTokens"], 64000);
    assert_eq!(meter["excluded"], 1);
    assert!(meter["estimatedVisibleTokens"].as_u64().unwrap() < 100);
    assert_eq!(s.first()["excluded"], true);
    let file = s.path(&format!("archive/blocks/{id}.txt"));
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("cargo test") && text.contains("large output"));
    assert!(!text.contains("preserve me"));
    assert_eq!(
        fs::metadata(file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        s.send(&conversation()).len(),
        5,
        "transport IDs may change on resume"
    );
    s.edit(|m| m["exclude"] = json!([]));
    let restored = s.send(&original);
    assert_eq!(&restored[1..5], &original[..4]);
    assert_eq!(restored[6], original[4]);
    assert_eq!(s.json("work/memory.json")["baseRevision"], 2);
    assert_eq!(s.first()["excluded"], false);
    assert_eq!(s.json("last-good.json")["notes"], "tests passed");
}

#[test]
fn user_turns_locate_work_without_indexing_prompts_or_request_markers() {
    let s = Session::new();
    let mut history = conversation();
    history.push(CanonicalMessage::new(
        MessageRole::User,
        vec![ContentPart::Context {
            chunk: ContextChunk::new("OCM", "private marker"),
        }],
    ));
    history.extend(indexed::exchange("b", "second result"));
    history.push(CanonicalMessage::text(
        MessageRole::User,
        "new pending task",
    ));
    s.send(&history);
    let id = s.first()["id"].clone();
    for hidden in [false, true] {
        if hidden {
            s.edit(|m| m["exclude"] = json!([id]));
            s.send(&history);
        }
        let index = fs::read_to_string(s.path("index.jsonl")).unwrap();
        for private in [
            "preserve me",
            "latest request",
            "private marker",
            "new pending task",
        ] {
            assert!(!index.contains(private));
        }
        let rows: Vec<Value> = index
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows[0]["excluded"], hidden);
        assert_eq!(
            rows.iter()
                .map(|r| r["userTurn"].as_u64())
                .collect::<Vec<_>>(),
            [Some(1), Some(1), Some(2)]
        );
        // A new user message need not have any eligible blocks yet.
        assert_eq!(s.json("meter.json")["userTurn"], 3);
    }
}

#[test]
fn malformed_foreign_oversize_and_stale_edits_keep_the_last_good_view() {
    let s = Session::new();
    let history = conversation();
    s.send(&history);
    let id = s.first()["id"].clone();
    s.edit(|m| {
        m["exclude"] = json!([id]);
        m["notes"] = json!("keep these notes");
    });
    s.send(&history);
    let accepted = s.json("last-good.json");
    for (field, value) in [
        ("baseRevision", json!(0)),
        ("sessionID", json!("different")),
        ("version", json!(2)),
        ("unexpected", json!(1)),
        ("notes", json!("x".repeat(65537))),
        ("exclude", json!(["aaaaaaaabbbbbbbbcccccccc"])),
        ("exclude", json!([id, id])),
    ] {
        s.edit(|m| m[field] = value);
        assert_eq!(s.send(&history).len(), 6);
        assert_eq!(s.json("meter.json")["editRejected"], true);
        assert_eq!(s.json("work/memory.json"), accepted);
    }
    for bytes in [vec![b'{'], vec![b'x'; 512 * 1024 + 1]] {
        fs::write(s.path("work/memory.json"), bytes).unwrap();
        let rejected = s.send(&history);
        assert_eq!(rejected.len(), 6);
        assert_eq!(&rejected[4], history.last().unwrap());
        assert!(
            serde_json::to_string(&rejected[5])
                .unwrap()
                .contains("edit rejected")
        );
        assert_eq!(s.json("meter.json")["editRejected"], true);
        assert_eq!(s.json("work/memory.json"), accepted);
    }
    let draft = s.path("work/memory.json");
    let outside = s.path("unrelated");
    fs::write(&outside, "keep intact").unwrap();
    fs::remove_file(&draft).unwrap();
    std::os::unix::fs::symlink(&outside, &draft).unwrap();
    s.send(&history);
    assert!(!draft.is_symlink());
    assert_eq!(s.json("work/memory.json"), accepted);
    assert_eq!(fs::read_to_string(outside).unwrap(), "keep intact");
}

#[test]
fn edited_exclusion_wins_before_safety_compaction_but_manual_compact_archives_the_tail() {
    let s = Session::new();
    let history = conversation();
    s.send(&history);
    let id = s.first()["id"].clone();
    s.edit(|m| {
        m["exclude"] = json!([id]);
        m["notes"] = json!("retain across checkpoint");
    });
    let mut host = Host::default();
    assert!(matches!(
        s.prepare(&history, false, 1000, &mut host),
        HookResponse::ContextPreparationDiagnostics { .. }
    ));
    assert_eq!(host.0.load(Ordering::Relaxed), 0);
    assert_eq!(s.send(&history).len(), 5);
    let HookResponse::ContextPreparation { output } = s.prepare(&history, true, 64000, &mut host)
    else {
        panic!("manual compaction should create a checkpoint");
    };
    assert!(output.changed);
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read_dir(s.path("archive/blocks")).unwrap().count(), 2);
    s.send(&output.messages);
    assert_eq!(
        s.json("last-good.json")["notes"],
        "retain across checkpoint"
    );
    assert_eq!(s.json("last-good.json")["exclude"], json!([]));
    assert_eq!(fs::read_dir(s.path("archive/blocks")).unwrap().count(), 2);
}

#[test]
fn manual_working_context_uses_a_readable_checkpoint_even_with_native_compaction() {
    use proteus_contracts::model_standard::ModelCapabilities;
    let s = Session::new();
    let history = conversation();
    let input = ContextPreparationInput::from_request(request(&history))
        .with_reason("manual")
        .with_window_tokens(Some(64_000));
    let mut host = Host::default();
    let result = invoke(
        &HookEvent::BeforeContext {
            output: ContextPreparationOutput::unchanged(history),
            input,
            model_capabilities: Some(ModelCapabilities::empty().with_compaction(true)),
            target: None,
        },
        s.path(""),
        "abc",
        &mut host,
        DEFAULT_TARGET,
        &index::Cache::default(),
    )
    .unwrap();
    let HookResponse::ContextPreparation { output } = result else {
        panic!("expected a replacement");
    };
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
    let summary = output.summary.as_deref().unwrap();
    assert!(summary.ends_with("checkpoint"));
    assert_eq!(output.messages.last().unwrap().display_text(), summary);
    assert_eq!(output.trigger_tokens, Some(57_600));
}

#[test]
fn a_full_window_still_compacts_but_auxiliary_generation_bypasses_projection() {
    let s = Session::new();
    let mut host = Host::default();
    let history = conversation();
    let mut request = request(&history);
    assert!(!relevant(&HookEvent::BeforeModel {
        origin: ModelCallOrigin::Auxiliary,
        request: request.clone()
    }));
    request.operation = ModelOperation::Compact;
    assert!(!relevant(&HookEvent::BeforeModel {
        origin: ModelCallOrigin::Direct,
        request
    }));
    assert!(matches!(
        s.prepare(&history, false, 5000, &mut host),
        HookResponse::ContextPreparation { .. }
    ));
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read_dir(s.path("archive/blocks")).unwrap().count(), 2);
    assert!(!s.path("meter.json").exists());
}

#[test]
fn an_archive_failure_cannot_commit_an_exclusion() {
    let s = Session::new();
    let history = conversation();
    s.send(&history);
    let id = s.first()["id"].clone();
    s.edit(|m| m["exclude"] = json!([id]));
    fs::remove_dir(s.path("archive/blocks")).unwrap();
    let mut store = Store::open(s.path(""), "abc").unwrap();
    assert!(
        project(
            &request(&history),
            &mut store,
            DEFAULT_TARGET,
            &index::Cache::default(),
            || Ok(()),
        )
        .is_err()
    );
    assert_eq!(s.json("last-good.json")["exclude"], json!([]));
}

#[test]
fn a_large_index_stays_on_disk_and_only_counters_and_notes_reach_the_request() {
    let session = Session::new();
    let history = (0..5_500)
        .map(|n| {
            CanonicalMessage::text(
                MessageRole::Assistant,
                format!("проверка {n} {}", "й".repeat(130)),
            )
        })
        .chain([CanonicalMessage::text(MessageRole::User, "keep this last")])
        .collect::<Vec<_>>();
    let mut request = request(&history);
    request.metadata = json!({"previous_model_usage": {
        "inputTokens": 512, "outputTokens": 25, "cachedInputTokens": 300
    }});
    let mut store = Store::open(session.path(""), "abc").unwrap();
    let HookResponse::ModelContext { messages, .. } = project(
        &request,
        &mut store,
        DEFAULT_TARGET,
        &index::Cache::default(),
        || Ok(()),
    )
    .unwrap() else {
        panic!()
    };
    let meter = session.json("meter.json");
    assert_eq!(meter["blocks"], 5500);
    assert_eq!(meter["atLeast80Percent"], true);
    assert!(
        serde_json::to_string(messages.last().unwrap())
            .unwrap()
            .contains("% full (~")
    );
    assert_eq!(meter["previousUsage"]["cachedInputTokens"], 300);
    let index = fs::read_to_string(session.path("index.jsonl")).unwrap();
    assert_eq!(index.lines().count(), 5500);
    let first = session.first();
    assert!(first["preview"].as_str().unwrap().len() <= 120);
    assert_eq!(messages.get(messages.len() - 2), history.last());
    let marker = &messages[messages.len() - 3];
    let encoded = serde_json::to_string(marker).unwrap();
    assert!(!encoded.contains(first["id"].as_str().unwrap()));
    assert!(encoded.len() < 1000);
    assert_eq!(
        fs::read_dir(session.path("archive/blocks"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn tool_results_keep_the_turn_prefix_but_update_the_live_meter() {
    let session = Session::new();
    let history = conversation();
    let initial = session.send(&history[..1]);
    let first = session.json("meter.json");
    let next = session.send(&history[..3]);
    assert_eq!(initial[0].parts[0].payload, next[0].parts[0].payload);
    assert_eq!(&next[1..], &history[..3]);
    assert!(
        session.json("meter.json")["estimatedInputTokens"]
            .as_u64()
            .unwrap()
            > first["estimatedInputTokens"].as_u64().unwrap()
    );
    let new_turn = session.send(&history);
    assert_eq!(initial[0].parts[0].payload, new_turn[0].parts[0].payload);
    assert_eq!(&new_turn[1..], &history);
    session.edit(|m| m["notes"] = json!("new evidence"));
    let changed = session.send(&history[..3]);
    assert_eq!(initial[0].parts[0].payload, changed[0].parts[0].payload);
}

#[test]
fn only_clean_unfiltered_preparation_can_skip_block_indexing() {
    let s = Session::new();
    let messages = conversation();
    s.send(&messages);
    let needs_scan = || {
        Store::open(s.path(""), "abc")
            .unwrap()
            .requires_projection()
    };
    assert!(!needs_scan());
    s.edit(|m| m["notes"] = json!("remember"));
    assert!(needs_scan());
    s.send(&messages);
    assert!(!needs_scan());
    fs::write(s.path("work/memory.json"), b"{").unwrap();
    assert!(needs_scan());
    s.send(&messages);
    assert!(!needs_scan());
    let id = s.first()["id"].clone();
    s.edit(|m| m["exclude"] = json!([id]));
    assert!(needs_scan());
    s.send(&messages);
    assert!(needs_scan(), "accepted exclusions still filter the input");
}

#[test]
fn notes_pin_to_a_safe_boundary_and_late_pruning_keeps_the_earlier_prefix() {
    let session = Session::new();
    let mut history = conversation();
    history.push(CanonicalMessage::text(
        MessageRole::Assistant,
        "remove this",
    ));
    history.push(CanonicalMessage::text(MessageRole::User, "keep this"));
    let before = session.send(&history);
    let index = fs::read_to_string(session.path("index.jsonl")).unwrap();
    let late: Value = serde_json::from_str(index.lines().last().unwrap()).unwrap();
    session.edit(|m| {
        m["notes"] = json!("first revision");
        m["exclude"] = json!([late["id"]]);
    });
    let edited = session.send(&history);
    assert_eq!(before[0].parts[0].payload, edited[0].parts[0].payload);
    assert_eq!(&before[1..6], &edited[1..6]);
    assert_eq!(edited.last(), history.last());
    assert!(
        serde_json::to_string(&edited[6])
            .unwrap()
            .contains("first revision")
    );
    assert_eq!(edited[6].parts[0].scope, PartScope::Request);
    history.push(CanonicalMessage::text(
        MessageRole::Assistant,
        "next answer",
    ));
    history.push(CanonicalMessage::text(MessageRole::User, "again"));
    let continued = session.send(&history);
    for (a, b) in continued.iter().zip(&edited) {
        assert_eq!(a.parts[0].payload, b.parts[0].payload);
    }
    session.edit(|m| m["notes"] = json!("second revision"));
    let next = session.send(&history);
    assert_eq!(next.last(), history.last());
    assert!(
        serde_json::to_string(&next[8])
            .unwrap()
            .contains("second revision")
    );
    assert!(
        next.iter()
            .all(|m| !serde_json::to_string(m).unwrap().contains("first revision"))
    );
}

#[test]
fn exclusions_alone_do_not_move_notes_and_bad_hints_cannot_change_the_text() {
    let session = Session::new();
    let mut history = conversation();
    session.send(&history);
    session.edit(|m| m["notes"] = json!("pin here"));
    let before = session.send(&history);
    history.push(CanonicalMessage::text(MessageRole::Assistant, "new result"));
    history.push(CanonicalMessage::text(MessageRole::User, "next"));
    session.send(&history);
    let index = fs::read_to_string(session.path("index.jsonl")).unwrap();
    let late: Value = serde_json::from_str(index.lines().last().unwrap()).unwrap();
    session.edit(|m| m["exclude"] = json!([late["id"]]));
    let after = session.send(&history);
    assert_eq!(after.len(), before.len() + 1);
    for (a, b) in before.iter().zip(&after) {
        assert_eq!(a.parts[0].payload, b.parts[0].payload);
    }
    fs::write(session.path("notes-position"), [0xff]).unwrap();
    let restored = session.send(&history);
    assert!(
        serde_json::to_string(&restored)
            .unwrap()
            .contains("pin here")
    );
    assert_eq!(restored.last(), history.last());
    assert_eq!(session.json("meter.json")["excluded"], 1);
}

fn hidden_item() -> CanonicalMessage {
    CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::Reasoning {
            text: "not for the index".into(),
            signature: Some("private fixture".into()),
        }],
    )
}

#[test]
fn old_selections_remove_the_adjacent_prelude_without_changing_id_or_archiving_it() {
    let session = Session::new();
    let mut history = conversation();
    session.send(&history);
    let id = session.first()["id"].clone();
    session.edit(|m| m["exclude"] = json!([id]));
    history.insert(1, hidden_item());
    history.insert(
        2,
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ReasoningSummary {
                text: "private summary".into(),
            }],
        ),
    );
    let projected = session.send(&history);
    assert_eq!(
        projected[1..],
        [history[0].clone(), history[5].clone(), history[6].clone()]
    );
    let first = session.first();
    assert_eq!(first["id"], id);
    assert_eq!(
        (first["first"].as_u64(), first["end"].as_u64()),
        (Some(1), Some(5))
    );
    let body =
        fs::read_to_string(session.path(&format!("archive/blocks/{}.txt", id.as_str().unwrap())))
            .unwrap();
    assert!(body.contains("cargo test"));
    for private in ["private", "not for the index"] {
        assert!(!first.to_string().contains(private) && !body.contains(private));
    }
    session.edit(|m| m["exclude"] = json!([]));
    assert_eq!(session.send(&history)[1..], history);
}

#[test]
fn projection_keeps_boundaries_and_never_uses_a_private_item_by_itself() {
    let mut history = conversation();
    let mut trace = hidden_item();
    trace.parts[0].scope = PartScope::Trace;
    history.splice(1..1, [hidden_item(), trace, hidden_item()]);
    let blocks = blocks::scan(&history);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].range, 3..6);
    assert!(blocks::scan(&history[..6]).is_empty());
    let mut user = CanonicalMessage::text(MessageRole::User, "keep");
    user.parts[0].scope = PartScope::Request;
    history.insert(4, user);
    assert_eq!(blocks::scan(&history)[0].range, 5..7);
}

#[test]
fn long_turn_prunes_a_batch_without_an_orphan_or_a_meter_poll() {
    let session = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "original task")];
    for n in 0..400 {
        let id = n.to_string();
        rows.push(hidden_item());
        rows.push(CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new(&id, "exec_command", json!({"cmd":format!("read {n}")})),
            }],
        ));
        rows.push(
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok(id.clone(), "x".repeat(1400)),
                }],
            )
            .with_tool_call_id(id),
        );
    }
    let send = || {
        let mut req = request(&rows);
        req.limits.max_input_tokens = None;
        let mut store = Store::open(session.path(""), "abc").unwrap();
        let HookResponse::ModelContext { messages, .. } = project(
            &req,
            &mut store,
            DEFAULT_TARGET,
            &index::Cache::default(),
            || Ok(()),
        )
        .unwrap() else {
            panic!()
        };
        messages
    };
    let first = send();
    assert!(
        serde_json::to_string(first.last().unwrap())
            .unwrap()
            .contains("Working budget")
    );
    assert_eq!(session.json("meter.json")["atLeast80Percent"], false);
    assert_eq!(
        send().len(),
        rows.len() + 1,
        "do not repeat at the same pressure"
    );
    let indices = fs::read_to_string(session.path("index.jsonl")).unwrap();
    let ids: Vec<_> = indices
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].clone())
        .collect();
    assert_eq!(ids.len(), 399, "the last exchange must be seen first");
    session.edit(|m| {
        m["notes"] = json!("results saved, next: check report");
        m["exclude"] = json!(ids);
    });
    let kept = send();
    assert_eq!(
        kept.len(),
        6,
        "header, task, note and the latest complete exchange"
    );
    assert_eq!(&kept[3..], &rows[rows.len() - 3..]);
    let meter = session.json("meter.json");
    assert_eq!(meter["excluded"], 399);
    assert_eq!(meter["warningBand"], 0);
    assert_eq!(meter["selectableBytes"], 0);
    assert!(meter["windowTokens"].is_null());
    assert_eq!(
        fs::read_dir(session.path("archive/blocks"))
            .unwrap()
            .count(),
        399
    );
}

#[test]
fn pressure_uses_crossings_not_the_number_of_model_calls() {
    let session = Session::new();
    let store = Store::open(session.path(""), "abc").unwrap();
    for (tokens, warn) in [
        (799, false),
        (800, true),
        (801, false),
        (850, true),
        (849, false),
        (850, false),
        (900, true),
        (999, false),
        (200, false),
        (811, true),
    ] {
        let a = store
            .last_meter()
            .budget(Some(1000), DEFAULT_TARGET, Cold, tokens, 0);
        assert_eq!(a.notice.is_some(), warn, "{tokens}");
        store
            .publish(
                &[],
                &json!({"windowTokens":1000,"warningBand":a.window_band}),
            )
            .unwrap();
    }
    assert!(
        store
            .last_meter()
            .budget(None, DEFAULT_TARGET, Cold, 1_000_000, 0)
            .notice
            .is_none()
    );
    assert!(
        store
            .last_meter()
            .budget(None, DEFAULT_TARGET, Cold, 100, 262144)
            .notice
            .is_none()
    );
}

#[test]
fn warn_once_on_repeated_probes_even_with_different_commands_not_across_users_or_polls() {
    let session = Session::new();
    let mut history = Vec::new();
    let exchange = |n: usize, cmd: &str, name: &str| {
        let id = n.to_string();
        [
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new(&id, name, json!({"cmd":cmd})),
                }],
            ),
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok(id, "ok"),
                }],
            ),
        ]
    };
    for n in 1..=5 {
        history.extend(exchange(
            n,
            &format!("cat $PROTEUS_CONTEXT/meter.json; echo private{n}"),
            "exec_command",
        ));
        let sent = session.send(&history);
        assert_eq!(session.json("meter.json")["repeatedCheck"], n == 3);
        assert_eq!(sent.len(), history.len() + 1 + usize::from(n == 3));
        if n == 3 {
            let notice = serde_json::to_string(sent.last().unwrap()).unwrap();
            assert!(notice.contains("Repeated context checks") && !notice.contains("private"));
        }
    }
    history.push(CanonicalMessage::text(MessageRole::User, "another request"));
    for n in 6..10 {
        history.extend(exchange(n, "git status", "exec_command"));
        assert_eq!(advice::repetition(&history).is_some(), n == 8);
    }
    for n in 10..14 {
        history.extend(exchange(n, "", "write_stdin"));
    }
    assert!(advice::repetition(&history).is_none());
}

#[test]
fn a_lost_binding_is_selectable_across_preflight_and_resume_not_a_completion() {
    let session = Session::new();
    let terminal = "53b0b898-b69d-4c03-8872-8b5e7ee6c200";
    let mut rows = conversation();
    let ContentPart::ToolResult { result } = &mut rows[2].parts[0].payload else {
        panic!()
    };
    result.metadata = json!({"session_id":42,"exited":false,"tool_terminal":{"id":terminal,"tty":false,"title":"lab"}});
    let mut req = request(&rows);
    req.metadata = json!({"proteus/unbound_terminals_v1":[terminal]});
    let send = || {
        let mut store = Store::open(session.path(""), "abc").unwrap();
        let HookResponse::ModelContext { messages, .. } = project(
            &req,
            &mut store,
            DEFAULT_TARGET,
            &index::Cache::default(),
            || Ok(()),
        )
        .unwrap() else {
            panic!()
        };
        messages
    };
    assert_eq!(&send()[1..], &rows);
    let first = session.first();
    assert_eq!(first["terminalUnavailable"], true);
    assert!(!first.to_string().contains(terminal));
    let id = first["id"].as_str().unwrap();
    session.edit(|m| m["exclude"] = json!([id]));
    let input = ContextPreparationInput::from_request(req.clone()).with_window_tokens(Some(64_000));
    let output = ContextPreparationOutput::unchanged(input.messages.clone());
    let event = HookEvent::BeforeContext {
        input,
        output,
        model_capabilities: None,
        target: None,
    };
    let result = invoke(
        &event,
        session.path(""),
        "abc",
        &mut Host::default(),
        DEFAULT_TARGET,
        &index::Cache::default(),
    )
    .unwrap();
    assert!(matches!(
        result,
        HookResponse::ContextPreparationDiagnostics { .. }
    ));
    assert_eq!(session.json("last-good.json")["exclude"], json!([id]));
    assert_eq!(send().len(), 4);
    let archive = fs::read_to_string(session.path(&format!("archive/blocks/{id}.txt"))).unwrap();
    assert!(archive.contains("outcome unknown") && !archive.contains(terminal));
    assert_eq!(archive.len() as u64, first["bytes"].as_u64().unwrap());
    assert_eq!(
        &session.send(&rows)[1..],
        &rows,
        "without host evidence, fail closed"
    );
}

#[test]
fn working_target_is_optional_positive_and_not_a_provider_limit() {
    assert_eq!(WorkingContext::parse(&json!({})).unwrap().target, 100_000);
    assert_eq!(
        WorkingContext::parse(&json!({"target_tokens":60000}))
            .unwrap()
            .target,
        60000
    );
    for invalid in [
        json!({"target_tokens":0}),
        json!({"target_tokens":null}),
        json!({"target_tokens":-3}),
        json!({"target_tokens":1u64<<32}),
        json!({"target_tokes":1200}),
        json!([]),
    ] {
        assert!(WorkingContext::parse(&invalid).is_err());
    }
    let s = Session::new();
    let mut store = Store::open(s.path(""), "abc").unwrap();
    let mut req = request(&conversation());
    req.limits.max_input_tokens = None;
    let HookResponse::ModelContext { messages, .. } =
        project(&req, &mut store, 4_000, &index::Cache::default(), || Ok(())).unwrap()
    else {
        panic!()
    };
    let meter = s.json("meter.json");
    assert_eq!(meter["targetTokens"], 4000);
    assert!(meter["windowTokens"].is_null());
    assert_eq!(meter["atLeast80Percent"], false);
    assert!(
        serde_json::to_string(&messages[0])
            .unwrap()
            .contains("4000 input")
    );
    assert!(
        serde_json::to_string(messages.last().unwrap())
            .unwrap()
            .contains("Working budget")
    );
}

fn measured(s: &Session, req: &CanonicalModelRequest) -> Vec<CanonicalMessage> {
    let mut store = Store::open(s.path(""), "abc").unwrap();
    let HookResponse::ModelContext { messages, .. } = project(
        req,
        &mut store,
        DEFAULT_TARGET,
        &index::Cache::default(),
        || Ok(()),
    )
    .unwrap() else {
        panic!()
    };
    messages
}

#[test]
fn meter_counts_exact_tool_wire_bytes_including_wrappers_and_escapes() {
    use proteus_contracts::{
        domain::{ToolSafety, ToolSpec},
        model_standard::{InstructionBlock, InstructionKind},
    };
    let history = conversation();
    for count in [0, 1, 48] {
        let session = Session::new();
        let mut req = request(&history).with_instructions(vec![InstructionBlock::new(
            InstructionKind::Developer,
            "пример: \"quotes\"\n\t",
            3,
        )]);
        req.tools = (0..count)
            .map(|i| {
                ToolSpec::new(
                    format!("read_{i}"),
                    "Read \"пример\" \\ a path",
                    json!({
                        "type": "object",
                        "properties": {
                            "message": {
                                "description": "строка: \"\t\u{0000}🦀".repeat(180),
                                "type": ["string", "null"]
                            },
                            "ratio": {"type": "number", "default": -4.31e-7}
                        },
                        "additionalProperties": false
                    }),
                    ToolSafety::ReadOnly,
                )
                .with_metadata(json!({"group": "fixtures","data":[null,true,7]}))
            })
            .collect();
        let bytes = serde_json::to_vec(&req.tools).unwrap().len() + req.instructions[0].text.len();
        let expected =
            crate::remote_history::estimate_messages(&history) as usize + bytes.div_ceil(4);
        let view = measured(&session, &req);
        assert_eq!(&view[1..=history.len()], &history);
        let meter = session.json("meter.json");
        assert_eq!(meter["estimatedInputTokens"], expected);
        assert_eq!(meter["projectedInputTokens"], expected);
    }
}

#[test]
fn usage_receipt_is_stable_across_retries_and_leaves_with_its_result() {
    let s = Session::new();
    let rows = conversation();
    s.send(&rows[..1]);
    let mut req = request(&rows[..3]);
    req.metadata = json!({"proteus/per_result_projection_v1":true,"previous_model_usage":{"resultId":rows[2].id,"inputTokens":17000,"cachedInputTokens":15123}});
    let first = measured(&s, &req);
    assert_eq!(first.len(), 5);
    assert_eq!(&first[1..4], &rows[..3]);
    let marker = &first[4].parts[0];
    assert_eq!(marker.scope, PartScope::Request);
    let ContentPart::Context { chunk } = &marker.payload else {
        panic!()
    };
    assert_eq!(
        chunk.content,
        "Previous input=17000/64000 (26.6%), cached=15123 (89.0%)."
    );
    let meter = s.json("meter.json");
    assert_eq!(meter["stepMeters"], 1);
    assert!(meter["projectedInputTokens"].as_u64().unwrap() > 17000);
    assert!(!s.json("step-usage.json").to_string().contains("cargo test"));
    let mut legacy = req.clone();
    legacy
        .metadata
        .as_object_mut()
        .unwrap()
        .remove("proteus/per_result_projection_v1");
    let compatible = measured(&s, &legacy);
    assert_eq!(&compatible[1..], &rows[..3]);
    assert_eq!(s.json("meter.json")["stepMeters"], 0);
    assert_ne!(s.json("step-usage.json"), json!({}));
    req.metadata["previous_model_usage"]["cachedInputTokens"] = json!(0);
    let retry = measured(&s, &req);
    assert_eq!(retry[4].parts[0].payload, marker.payload);
    let next = s.send(&rows);
    assert_eq!(next[4].parts[0].payload, marker.payload);
    assert_eq!(&next[5..], &rows[3..]);
    let id = s.first()["id"].clone();
    s.edit(|m| m["exclude"] = json!([id]));
    let pruned = s.send(&rows);
    assert_eq!(pruned.len(), 4);
    assert_eq!(&pruned[2..], &rows[3..]);
    assert_eq!(s.json("meter.json")["stepMeters"], 0);
    assert_eq!(s.json("step-usage.json").as_object().unwrap().len(), 1);
    s.edit(|m| m["exclude"] = json!([]));
    let restored = s.send(&rows);
    assert_eq!(restored[4].parts[0].payload, marker.payload);
    assert_eq!(&restored[5..], &rows[3..]);
    // A real history replacement has no matching result: retire the hint.
    s.send(&rows[3..]);
    assert_eq!(s.json("step-usage.json"), json!({}));
    assert!(
        !fs::read_to_string(s.path(&format!("archive/blocks/{}.txt", id.as_str().unwrap())))
            .unwrap()
            .contains("15123")
    );
}

#[test]
fn only_the_matching_end_of_a_complete_parallel_group_can_take_a_receipt() {
    let s = Session::new();
    let rows = conversation();
    let mut req = request(&rows[..3]);
    req.messages.insert(
        2,
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("b", "exec_command", json!({"cmd":"pwd"})),
            }],
        ),
    );
    req.metadata = json!({"proteus/per_result_projection_v1":true,"previous_model_usage":{"resultId":rows[2].id,"inputTokens":512}});
    assert_eq!(measured(&s, &req).len(), 5, "incomplete");
    req.messages.push(
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("b".into(), "ok"),
            }],
        )
        .with_tool_call_id("b".into()),
    );
    assert_eq!(measured(&s, &req).len(), 6, "wrong id");
    req.metadata["previous_model_usage"]["resultId"] = json!(req.messages[4].id);
    req.metadata["previous_model_usage"]["cachedInputTokens"] = json!(513);
    assert_eq!(measured(&s, &req).len(), 6, "impossible cache count");
    req.metadata["previous_model_usage"]["cachedInputTokens"] = Value::Null;
    let full = measured(&s, &req);
    assert_eq!(full.len(), 7);
    assert_eq!(&full[1..6], &req.messages);
    let ContentPart::Context { chunk } = &full[6].parts[0].payload else {
        panic!()
    };
    assert_eq!(chunk.content, "Previous input=512/64000 (0.8%).");
    fs::write(s.path("step-usage.json"), b"broken").unwrap();
    assert_eq!(s.send(&req.messages).len(), 6);
}

#[test]
fn budget_hysteresis_is_independent_from_window_warnings() {
    let s = Session::new();
    let store = Store::open(s.path(""), "abc").unwrap();
    for (projected, expected) in [
        (119_999, false),
        (120_000, true),
        (121_000, false),
        (140_000, true),
        (125_000, false),
        (145_000, false),
        (80_000, false),
        (121_000, true),
    ] {
        let a = store
            .last_meter()
            .budget(None, DEFAULT_TARGET, Cold, projected, 30_000);
        assert_eq!(a.notice.is_some(), expected, "{projected}");
        store.publish(&[],&json!({"windowTokens":null,"targetTokens":DEFAULT_TARGET,"targetBand":a.target_band})).unwrap();
    }
    let a = store
        .last_meter()
        .budget(Some(150000), DEFAULT_TARGET, Cold, 121000, 30000);
    assert!(
        a.notice
            .unwrap()
            .contains("80% full (~121000/150000, ~29000 left; ~30000 selectable)")
    );
}

#[test]
fn a_large_pinned_prefix_does_not_trigger_small_cache_breaking_edits() {
    let session = Session::new();
    let mut rows = conversation();
    rows[0] = CanonicalMessage::text(MessageRole::User, "u".repeat(500_000));
    let send = |rows: &[CanonicalMessage], window| {
        let mut req = request(rows);
        req.limits.max_input_tokens = window;
        measured(&session, &req)
    };
    // 24 KiB of settled text is more than 20,000 bytes, but only ~6k tokens.
    let first = send(&rows, None);
    let meter = session.json("meter.json");
    assert!(meter["projectedInputTokens"].as_u64().unwrap() > 120_000);
    assert!(meter["selectableBytes"].as_u64().unwrap() > 20_000);
    assert!(meter["estimatedSelectableTokens"].as_u64().unwrap() < 7_000);
    assert_eq!(meter["targetBand"], 0);
    assert_eq!(&first[1..], rows.as_slice());

    rows.push(CanonicalMessage::text(
        MessageRole::Assistant,
        "x".repeat(84_000),
    ));
    rows.push(CanonicalMessage::text(MessageRole::User, "next"));
    let proposed = send(&rows, None);
    let notice = serde_json::to_string(proposed.last().unwrap()).unwrap();
    assert!(notice.contains("Working budget") && !notice.contains("80000"));
    assert_eq!(send(&rows, None).len(), rows.len() + 1);
    let index = fs::read_to_string(session.path("index.jsonl")).unwrap();
    let last: Value = serde_json::from_str(index.lines().last().unwrap()).unwrap();
    session.edit(|m| m["exclude"] = json!([last["id"]]));
    let kept = send(&rows, None);
    assert_eq!(kept.last(), rows.last());
    assert_eq!(
        session.json("meter.json")["estimatedSelectableTokens"],
        meter["estimatedSelectableTokens"]
    );
    assert_eq!(session.json("meter.json")["targetBand"], 0);
    // A real safety crossing always wins, regardless of possible savings.
    let warning = send(&rows, Some(160_000));
    assert!(
        serde_json::to_string(warning.last().unwrap())
            .unwrap()
            .contains("% full (~")
    );
    assert_eq!(session.json("meter.json")["excluded"], 1);
}

#[test]
fn soft_goal_never_asks_to_remove_more_than_the_estimated_visible_blocks() {
    let prior = advice::Previous::default();
    let warn = |available| {
        prior
            .budget(None, DEFAULT_TARGET, Cold, 150_000, available)
            .notice
    };
    assert!(warn(19_999).is_none());
    assert!(warn(20_000).unwrap().contains("~130000"));
    assert!(warn(90_000).unwrap().contains("~60000"));
}

#[test]
fn canceled_projection_stops_at_the_working_store_lock_without_consuming_the_draft() {
    use proteus_contracts::model_standard::ModelFailureKind;
    use std::{
        sync::{atomic::AtomicBool, mpsc},
        thread,
        time::Duration,
    };

    struct CancelHost<'a> {
        cancel: &'a AtomicBool,
        checks: AtomicU32,
        queued: mpsc::Sender<()>,
    }
    impl HookModuleHost for CancelHost<'_> {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            if self.checks.fetch_add(1, Ordering::Relaxed) == 1 {
                let _ = self.queued.send(());
            }
            Ok(self.cancel.load(Ordering::Relaxed))
        }
        fn complete_model_json(&self, _: String) -> Result<String, ProcessModuleError> {
            panic!("a direct context projection never requests another model call");
        }
    }

    let session = Session::new();
    let rows = conversation();
    session.send(&rows);
    let id = session.first()["id"].as_str().unwrap().to_owned();
    session.edit(|draft| {
        draft["notes"] = json!("keep exact pending local edit");
        draft["exclude"] = json!([id]);
    });
    let accepted = fs::read(session.path("last-good.json")).unwrap();
    let draft = fs::read(session.path("work/memory.json")).unwrap();
    let meter = fs::read(session.path("meter.json")).unwrap();
    let event = HookEvent::BeforeModel {
        origin: ModelCallOrigin::Direct,
        request: request(&rows),
    };
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let lock = fs::File::open(session.path("context.lock")).unwrap();
        lock.lock().unwrap();
        let (queued, waiting) = mpsc::channel();
        let (respond, response) = mpsc::channel();
        let path = session.path("");
        let cancel = &cancel;
        scope.spawn(move || {
            let mut host = CancelHost {
                cancel,
                checks: AtomicU32::new(0),
                queued,
            };
            let result = invoke(
                &event,
                path,
                "abc",
                &mut host,
                DEFAULT_TARGET,
                &index::Cache::default(),
            );
            let _ = respond.send(result);
        });
        let observed_wait = waiting.recv_timeout(Duration::from_millis(250)).is_ok();
        cancel.store(true, Ordering::Relaxed);
        let result = response.recv_timeout(Duration::from_millis(750));
        drop(lock);
        let error = result
            .expect("canceled context projection remained behind the held file lock")
            .unwrap_err();
        assert!(observed_wait, "the hook did not observe the contested lock");
        assert_eq!(
            error.model_failure.unwrap().kind,
            ModelFailureKind::Interrupted
        );
    });
    for (name, expected) in [
        ("last-good.json", accepted),
        ("work/memory.json", draft),
        ("meter.json", meter),
    ] {
        assert_eq!(fs::read(session.path(name)).unwrap(), expected);
    }
    assert_eq!(
        fs::read_dir(session.path("archive/blocks"))
            .unwrap()
            .count(),
        0
    );
    session.send(&rows);
    assert_eq!(
        session.json("last-good.json")["notes"],
        "keep exact pending local edit"
    );
    assert_eq!(
        fs::read_dir(session.path("archive/blocks"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn working_project_keeps_long_reply_capacity_close_to_live_rows() {
    let s = Session::new();
    let mut rows: Vec<_> = (0..4_096)
        .map(|i| CanonicalMessage::text(MessageRole::User, format!("Saved request {i}")))
        .collect();
    rows.extend(indexed::exchange("fixture", "normal file content"));
    rows.push(CanonicalMessage::text(MessageRole::User, "Keep going"));
    let mut request = request(&rows);
    request.metadata[super::excerpts::CAPABILITY] = json!(true);
    request.metadata["proteus/per_result_projection_v1"] = json!(true);
    let cache = index::Cache::default();
    let run = || {
        let HookResponse::ModelContext {
            messages,
            instructions,
        } = project(
            &request,
            &mut Store::open(s.path(""), "abc").unwrap(),
            DEFAULT_TARGET,
            &cache,
            || Ok(()),
        )
        .unwrap()
        else {
            panic!("expected projection");
        };
        assert!(instructions.is_empty());
        assert!(
            messages.capacity() <= messages.len() + 3,
            "reply held {} slots for {} live rows",
            messages.capacity(),
            messages.len()
        );
        assert!(
            messages
                .iter()
                .filter(|message| message
                    .parts
                    .iter()
                    .all(|part| part.scope == PartScope::Conversation))
                .eq(rows.iter())
        );
        messages
    };
    assert_eq!(run().len(), rows.len() + 1);
    s.edit(|memory| memory["notes"] = json!("Keep the verified workspace facts."));
    let reply = run();
    assert_eq!(reply.len(), rows.len() + 2);
    assert!(reply.iter().any(|message| {
        serde_json::to_string(message)
            .unwrap()
            .contains("Keep the verified workspace facts.")
    }));
}
