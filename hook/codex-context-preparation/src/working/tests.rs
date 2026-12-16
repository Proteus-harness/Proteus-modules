use super::*;
use proteus_contracts::{
    contracts::{ContextPreparationInput, ContextPreparationOutput},
    domain::{ModelRef, ToolCall, ToolResult},
    model_standard::{CanonicalModelResponse, FinishReason, PartScope},
};
use serde_json::Value;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{fs, os::unix::fs::PermissionsExt};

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
        let mut store = Store::open(self.path(""), "abc").unwrap();
        let HookResponse::ModelContext { messages, .. } =
            project(request(messages), &mut store).unwrap()
        else {
            panic!("expected request-local context")
        };
        messages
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
    assert!(project(request(&history), &mut store).is_err());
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
    let HookResponse::ModelContext { messages, .. } = project(request, &mut store).unwrap() else {
        panic!()
    };
    let meter = session.json("meter.json");
    assert_eq!(meter["blocks"], 5500);
    assert_eq!(meter["atLeast80Percent"], true);
    assert!(
        serde_json::to_string(messages.last().unwrap())
            .unwrap()
            .contains("80% full")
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
