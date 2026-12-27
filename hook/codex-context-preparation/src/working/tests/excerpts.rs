use super::*;
use proteus_contracts::model_standard::PartProvenance;

fn exchange(id: &str, body: &str, meta: Value) -> [CanonicalMessage; 2] {
    let [mut a, mut b] = indexed::exchange(id, body);
    if let ContentPart::ToolCall { call } = &mut a.parts[0].payload {
        call.args = json!({"cmd":format!("cat file-{id}")});
    }
    if let ContentPart::ToolResult { result } = &mut b.parts[0].payload {
        result.metadata = meta;
    }
    [a, b]
}
fn project_rows(s: &Session, rows: &[CanonicalMessage]) -> Vec<CanonicalMessage> {
    let mut req = request(rows);
    req.metadata =
        json!({(super::super::excerpts::CAPABILITY):true,"proteus/per_result_projection_v1":true});
    req.limits.max_input_tokens = None;
    measured(s, &req)
}
fn result(row: &CanonicalMessage) -> &ToolResult {
    let ContentPart::ToolResult { result } = &row.parts[0].payload else {
        panic!()
    };
    result
}
fn original_output(s: &Session, projected: &str) -> PathBuf {
    let file = projected
        .split_once("$PROTEUS_CONTEXT/")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    s.path(file)
}
#[test]
fn steering_never_leaves_the_request_and_only_the_output_is_archived() {
    let s = Session::new();
    let text = format!(
        "Process exited with code 0\nOutput:\n{}end",
        "中😀".repeat(8000)
    );
    let [a, b] = exchange(
        "a",
        &text,
        json!({"exited":true,"exit_code":0,"private":"opaque"}),
    );
    let rows = [
        CanonicalMessage::text(MessageRole::User, "first"),
        a,
        CanonicalMessage::text(MessageRole::User, "steer"),
        b,
    ];
    let saved = rows.clone();
    assert_eq!(&s.send(&rows)[1..], &rows); // legacy host
    let view = project_rows(&s, &rows);
    assert_eq!(view.len(), 5);
    assert_eq!(&view[1..4], &rows[..3]);
    let row = &view[4];
    assert_eq!(row.id, rows[3].id);
    assert_eq!(row.tool_call_id, rows[3].tool_call_id);
    assert_ne!(row.parts[0].part_id, rows[3].parts[0].part_id);
    assert_eq!(row.parts[0].scope, PartScope::Request);
    assert_eq!(row.parts[0].provenance, PartProvenance::ContextBuilder);
    let short = result(row);
    assert_eq!(short.metadata, result(&rows[3]).metadata);
    assert!(
        short.output.starts_with("Process exited with code 0") && short.output.ends_with("end")
    );
    assert!(short.output.len() < 17_000);
    let archive = original_output(&s, &short.output);
    assert_eq!(fs::read_to_string(&archive).unwrap(), text);
    fs::write(&archive, "?".repeat(text.len())).unwrap();
    assert_eq!(result(&project_rows(&s, &rows)[4]), short);
    assert_eq!(fs::read_to_string(&archive).unwrap(), text);
    assert_eq!(s.json("meter.json")["excerptedResults"], 1);
    assert_eq!(s.json("meter.json")["blocks"], 0);
    assert_eq!(s.json("meter.json")["windowTokens"], Value::Null);
    assert_eq!(rows, saved);
    fs::remove_dir_all(s.path("archive/blocks")).unwrap();
    assert_eq!(&project_rows(&s, &rows)[1..], &rows);
    assert_eq!(s.json("meter.json")["excerptUnavailable"], 1);
}

#[test]
fn parallel_process_requires_matching_generation_and_handle_not_rendered_status() {
    let s = Session::new();
    let gen_id = proteus_contracts::domain::new_execution_id();
    let [a, b] = exchange(
        "launch",
        &"running".repeat(5000),
        json!({"session_id":42,"exited":false,"exec_generation":gen_id}),
    );
    let [c, d] = exchange("quick", &"done".repeat(8192), json!({"exited":true}));
    let mut rows = vec![
        CanonicalMessage::text(MessageRole::User, "first"),
        a,
        c,
        d,
        b,
    ];
    let view = project_rows(&s, &rows);
    assert!(result(&view[4]).output.contains("middle omitted"));
    assert_eq!(view[5], rows[4]);
    let [mut poll, exit] = exchange(
        "poll",
        "done",
        json!({"exited":true,"exec_generation":gen_id}),
    );
    let call = |n| ContentPart::ToolCall {
        call: ToolCall::new("poll", "write_stdin", json!({"session_id":n,"chars":""})),
    };
    poll.parts[0].payload = call(43);
    rows.extend([
        poll,
        exit,
        CanonicalMessage::text(MessageRole::Assistant, "verified"),
        CanonicalMessage::text(MessageRole::User, "next"),
    ]);
    assert_eq!(project_rows(&s, &rows)[5], rows[4]);
    assert!(blocks::scan(&rows).iter().all(|b| b.range.start > 4));
    rows[5].parts[0].payload = call(42);
    let view = project_rows(&s, &rows);
    // The exit allows explicit retirement, not a retroactive rewrite.
    assert_eq!(view[5], rows[4]);
    assert_eq!(view[7], rows[6]);
    assert_eq!(blocks::scan(&rows)[0].range, 1..5);
    let id = s.first()["id"].clone();
    s.edit(|m| m["exclude"] = json!([id]));
    let hidden = project_rows(&s, &rows);
    assert_eq!(&hidden[2..], &rows[5..]);
    s.edit(|m| m["exclude"] = json!([]));
    assert_eq!(result(&project_rows(&s, &rows)[5]), result(&view[5]));
}

#[test]
fn do_not_excerpt_protected_ambiguous_failed_or_unconfirmed_results() {
    let s = Session::new();
    let text = "private".repeat(5000);
    for case in [
        "secret",
        "unconfirmed",
        "control",
        "repair",
        "duplicate",
        "mismatch",
        "mixed",
        "failed",
    ] {
        let [mut a, mut b] = exchange("a", &text, json!({"exited":true}));
        if let ContentPart::ToolCall { call } = &mut a.parts[0].payload
            && case == "control"
        {
            call.name = "request_permissions".into();
        }
        if let ContentPart::ToolResult { result } = &mut b.parts[0].payload {
            match case {
                "secret" => result.metadata["secret"] = true.into(),
                "unconfirmed" => result.metadata["exited"] = false.into(),
                "failed" => result.ok = false,
                "mixed" => {
                    result.content = vec![proteus_contracts::domain::ToolContent::Text {
                        text: "other".into(),
                    }]
                }
                "mismatch" => result.call_id = "bad".into(),
                _ => (),
            }
        }
        if case == "repair" {
            b.parts[0].scope = PartScope::Request;
        }
        let mut rows = vec![CanonicalMessage::text(MessageRole::User, "start"), a, b];
        if case == "duplicate" {
            rows.push(exchange("a", "second", json!({}))[1].clone());
        }
        assert_eq!(&project_rows(&s, &rows)[1..], &rows, "{case}");
    }
    assert_eq!(fs::read_dir(s.path("archive/blocks")).unwrap().count(), 0);
}

#[test]
fn prior_views_survive_64_and_96_tools_without_rewriting_the_prefix() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "first")];
    let mut previous = Vec::<CanonicalMessage>::new();
    for n in 0..97 {
        let bytes = [6_000, 16_000, 26_000, 4_096][n % 4];
        rows.extend(exchange(
            &n.to_string(),
            &"z".repeat(bytes),
            json!({"exited":true}),
        ));
        if ![0, 1, 2, 3, 62, 63, 64, 94, 95, 96].contains(&n) {
            continue;
        }
        let view = project_rows(&s, &rows);
        // Transient budget warnings may disappear. Compare every actual
        // payload, including first-view excerpts, across worker reopens.
        for (x, y) in previous.iter().zip(&view) {
            assert_eq!(
                x.parts[0].payload,
                y.parts[0].payload,
                "after {} tools",
                n + 1
            );
        }
        assert_eq!(view[3], rows[2]);
        if n >= 2 {
            assert!(result(&view[5]).output.len() < 8300);
            assert!(result(&view[7]).output.len() < 16500);
        }
        previous = view[..rows.len() + 1].to_vec();
    }
    let index = fs::read_to_string(s.path("index.jsonl")).unwrap();
    let entries: Vec<Value> = index
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // Last call has no following model response yet, hence no index row.
    assert_eq!(entries.len(), 96);
    // The protected tail is bounded by projected text, not the raw 26k reads.
    let mut tokens = 0;
    for (i, row) in previous.iter().skip(3).step_by(2).enumerate().rev() {
        tokens += result(row).output.len().div_ceil(4);
        if let Some(entry) = entries.get(i) {
            assert_eq!(entry["keepRecent"], tokens <= 50_000, "row {i}");
        }
    }
}

#[test]
fn oversized_results_keep_at_least_eight_and_never_split_a_group() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "go")];
    let pair = |id: &str| reading(id, "cat log # CCM_FULL", &"z".repeat(32_000));
    rows.extend(pair("old"));
    let [a, x] = pair("a");
    let [b, y] = pair("b");
    rows.extend([a, b, x, y]);
    for i in 0..7 {
        rows.extend(pair(&format!("last-{i}")));
    }
    let view = project_rows(&s, &rows);
    assert_eq!(&view[1..], &rows);
    let entries: Vec<Value> = fs::read_to_string(s.path("index.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries.len(), 8);
    assert_eq!(entries[0]["keepRecent"], false);
    assert_eq!(entries[1]["label"], "2 tools");
    assert!(entries[1..].iter().all(|b| b["keepRecent"] == true));
}

#[test]
fn initial_size_uses_local_evidence_and_respects_diagnostics_and_opt_out() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "first")];
    let repeated = "same line\n".repeat(800);
    rows.extend(reading("a", "cat f", &repeated));
    rows.extend(reading("b", "cat g # CCM_FULL", &"d".repeat(30_000)));
    rows.extend(exchange(
        "c",
        &"error".repeat(6000),
        json!({"exited":true,"exit_code":1}),
    ));
    rows.extend(exchange(
        "d",
        &"late".repeat(8000),
        json!({"exited":true,"timed_out":true}),
    ));
    let view = project_rows(&s, &rows);
    assert!(result(&view[3]).output.len() < 1700);
    assert_eq!(&view[4..], &rows[3..]);
    assert_eq!(s.json("meter.json")["excerptedResults"], 1);
}

#[test]
fn different_commands_overlapping_ranges_warn_once_without_echo_or_crossing_user() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "read")];
    for n in 0..4 {
        let body = (n..n + 24)
            .map(|i| format!("source_line_{i}: some text\n"))
            .collect::<String>();
        let body = format!("Wall time: {n} seconds\nProcess exited with code 0\nOutput:\n{body}");
        rows.extend(exchange(
            &n.to_string(),
            &body,
            json!({"exited":true,"exit_code":0}),
        ));
        let view = project_rows(&s, &rows);
        assert_eq!(s.json("meter.json")["repeatedOutput"], n == 2);
        if n == 2 {
            let alert = serde_json::to_string(view.last().unwrap()).unwrap();
            assert!(alert.contains("Recent reads") && !alert.contains("source_line"));
        }
        if n == 1 {
            let mut steered = rows.clone();
            steered.push(CanonicalMessage::text(MessageRole::User, "again"));
            steered.extend(exchange("new", &body, json!({"exited":true})));
            project_rows(&s, &steered);
            assert_eq!(s.json("meter.json")["repeatedOutput"], false);
        }
    }
}

#[test]
fn preflight_uses_a_verified_window_and_never_compacts_a_preview() {
    use proteus_contracts::model_standard::ModelCapabilities;
    let [a, b] = exchange("a", &"row!".repeat(20_000), json!({"exited":true}));
    let rows = vec![
        CanonicalMessage::text(MessageRole::User, "question"),
        a,
        b,
        CanonicalMessage::text(MessageRole::User, "continue"),
    ];
    let saved = rows.clone();
    for (case, compacts) in [
        ("preview", false),
        ("no_limit", false),
        ("no_archive", true),
        ("manual", true),
        ("observed", true),
        ("lower_request_limit", true),
        ("legacy", true),
    ] {
        let s = Session::new();
        let mut req = request(&rows);
        req.limits.max_input_tokens = (case == "lower_request_limit").then_some(3000);
        if case != "legacy" {
            req.metadata[super::super::excerpts::CAPABILITY] = json!(true);
        }
        if case == "observed" {
            ContextTokenEstimateSource::Observed.write_metadata(&mut req.metadata);
        }
        if case == "no_archive" {
            fs::remove_dir(s.path("archive/blocks")).unwrap();
            // Split by steering so there is no block archive required for the checkpoint.
        }
        let mut input = ContextPreparationInput::from_request(req)
            .with_reason(if case == "manual" {
                "manual"
            } else {
                "before_model_request"
            })
            .with_token_estimate(Some(20_000));
        if case == "no_archive" {
            input
                .messages
                .insert(2, CanonicalMessage::text(MessageRole::User, "steer"));
        }
        let output = ContextPreparationOutput::unchanged(input.messages.clone());
        let mut host = Host::default();
        let event = HookEvent::BeforeContext {
            input,
            output,
            target: None,
            model_capabilities: (case != "no_limit")
                .then(|| ModelCapabilities::empty().with_max_input_tokens(Some(10000))),
        };
        let response = invoke(
            &event,
            s.path(""),
            "abc",
            &mut host,
            DEFAULT_TARGET,
            &index::Cache::default(),
        )
        .unwrap();
        assert_eq!(
            host.0.load(Ordering::Relaxed),
            u32::from(compacts),
            "{case}"
        );
        if compacts {
            assert!(
                matches!(response, HookResponse::ContextPreparation { .. }),
                "{case}"
            );
        } else {
            let HookResponse::ContextPreparationDiagnostics { diagnostics } = response else {
                panic!("{case}")
            };
            assert_eq!(
                diagnostics.trigger_tokens,
                (case == "preview").then_some(9000)
            );
            if case == "preview" {
                assert!(diagnostics.token_estimate.unwrap() < 9000);
            }
        }
        assert_eq!(rows, saved);
    }
}

fn reading(id: &str, cmd: &str, body: &str) -> [CanonicalMessage; 2] {
    let [mut call, output] = exchange(id, body, json!({"exited":true,"exit_code":0}));
    let ContentPart::ToolCall { call: tool } = &mut call.parts[0].payload else {
        unreachable!()
    };
    tool.args = json!({"cmd":cmd});
    [call, output]
}

#[test]
fn identical_read_recovers_only_the_new_result_and_replays_its_view() {
    let s = Session::new();
    let output = |elapsed: &str| {
        let prefix = format!("Wall time: {elapsed} seconds\nProcess exited with code 0\nOutput:\n");
        format!("{prefix}{}", "x".repeat(32_000 - prefix.len()))
    };
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "inspect")];
    rows.extend(reading("old", "cat src/lib.rs", &output("0.0001")));
    let first = project_rows(&s, &rows);
    assert!(result(&first[3]).output.contains("middle omitted"));
    let saved = s.json("meter.json")["excerptSavedBytes"].clone();
    rows.extend(reading("new", "cat src/lib.rs", &output("0.0040")));
    let original = rows.clone();
    for _ in 0..2 {
        let view = project_rows(&s, &rows);
        assert_eq!(result(&view[3]), result(&first[3]));
        assert_eq!(view[5], original[4]);
        assert_eq!(s.json("meter.json")["excerptedResults"], 1);
        assert_eq!(s.json("meter.json")["excerptSavedBytes"], saved);
    }
    rows.push(CanonicalMessage::text(MessageRole::User, "next"));
    assert_eq!(project_rows(&s, &rows)[5], original[4]);
    assert_eq!(&rows[..5], original.as_slice());
    // CCM matches the most recent visible excerpt, not just the last read.
    rows.extend(reading("third", "cat src/lib.rs", &output("0.0002")));
    let view = project_rows(&s, &rows);
    assert_eq!(view[5], original[4]);
    assert_eq!(view[8], rows[7]);
    assert_eq!(result(&view[3]), result(&first[3]));
    assert_eq!(s.json("meter.json")["recoveredRead"], true);
    // No age-based rewrite, including deliberately recovered full copies.
    for i in 3..64 {
        rows.extend(exchange(
            &format!("filler-{i}"),
            "x",
            json!({"exited":true}),
        ));
    }
    let aged = project_rows(&s, &rows);
    assert_eq!(aged[5], original[4]);
    assert_eq!(aged[8], rows[7]);
    assert_eq!(result(&aged[3]), result(&first[3]));
}

#[test]
fn reread_requires_the_same_plain_command_location_and_complete_body() {
    let body = "é".repeat(16_000);
    for case in [
        "different_path",
        "workdir",
        "middle",
        "fake_header",
        "too_large",
        "nonzero",
        "truncated",
        "pipe",
        "substitution",
        "redirect",
        "follow",
        "mutation",
        "sed_script",
        "quoted_follow",
    ] {
        let s = Session::new();
        let cmd = match case {
            "pipe" => "cat f | sh",
            "substitution" => "cat $(touch f)",
            "redirect" => "cat f > copy",
            "follow" => "tail -f file",
            "mutation" => "sed -i s/a/b/ f",
            "sed_script" => "sed -n '1w output' f",
            "quoted_follow" => "tail '--follow' file",
            _ => "cat f",
        };
        let mut old = body.clone();
        if case == "too_large" {
            old.push('!');
        }
        if case == "fake_header" {
            old.replace_range(..12, "a\nOutput:\n");
        }
        let mut new = old.clone();
        if case == "middle" {
            new.replace_range(16_000..16_002, "ø");
        }
        if case == "fake_header" {
            new.replace_range(..1, "b");
        }
        let mut rows = vec![CanonicalMessage::text(MessageRole::User, "read")];
        rows.extend(reading("old", cmd, &old));
        project_rows(&s, &rows);
        let [a, mut b] = reading(
            "new",
            if case == "different_path" {
                "cat g"
            } else {
                cmd
            },
            &new,
        );
        if let ContentPart::ToolResult { result } = &mut b.parts[0].payload {
            match case {
                "workdir" => result.metadata["workdir"] = json!("other"),
                "nonzero" => result.metadata["exit_code"] = json!(1),
                "truncated" => result.metadata["truncated"] = json!(true),
                _ => (),
            }
        }
        rows.extend([a, b]);
        let view = project_rows(&s, &rows);
        if case == "nonzero" {
            assert_eq!(view[5], rows[4]);
            assert_eq!(s.json("meter.json")["recoveredRead"], false);
        } else {
            assert!(result(&view[5]).output.contains("middle omitted"), "{case}");
        }
    }
}

#[test]
fn only_an_earlier_visible_excerpt_counts_not_a_parallel_peer_or_hidden_read() {
    let s = Session::new();
    let body = "x".repeat(28_000);
    let [a, b] = reading("first", "cat f", &body);
    let [c, d] = reading("second", "cat f", &body);
    let mut rows = vec![
        CanonicalMessage::text(MessageRole::User, "read"),
        a,
        c,
        b,
        d,
    ];
    for _ in 0..2 {
        project_rows(&s, &rows);
        assert_eq!(s.json("meter.json")["excerptedResults"], 2);
    }
    rows.push(CanonicalMessage::text(MessageRole::User, "again"));
    project_rows(&s, &rows);
    let id = s.first()["id"].clone();
    s.edit(|m| m["exclude"] = json!([id]));
    rows.extend(reading("third", "cat f", &body));
    let view = project_rows(&s, &rows);
    assert_eq!(s.json("meter.json")["excluded"], 1);
    assert!(
        result(view.last().unwrap())
            .output
            .contains("middle omitted")
    );
}

#[test]
fn a_changed_read_supersedes_older_matches_and_first_recovery_is_not_a_loop() {
    let s = Session::new();
    let text = (0..900)
        .map(|i| format!("source_line_{i:04}: some more text\n"))
        .collect::<String>();
    assert!((25_000..=32_000).contains(&text.len()));
    let mut other = text.clone();
    other.replace_range(14_000..14_001, "!");
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "read")];
    for (id, body) in [("a", &other), ("b", &text), ("c", &text)] {
        rows.extend(reading(id, "cat f", body));
        let view = project_rows(&s, &rows);
        if id == "c" {
            assert_eq!(view.last(), rows.last());
            assert_eq!(s.json("meter.json")["repeatedCheck"], false);
            assert_eq!(s.json("meter.json")["repeatedOutput"], false);
        } else {
            assert!(
                result(view.last().unwrap())
                    .output
                    .contains("middle omitted")
            );
        }
    }
    rows.extend(reading("d", "cat f", &other));
    assert!(
        result(&project_rows(&s, &rows)[9])
            .output
            .contains("middle omitted")
    );
}

#[test]
fn preflight_counts_recovered_text_before_deciding_to_compact() {
    let s = Session::new();
    let body = "x".repeat(30_000);
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "read")];
    rows.extend(reading("old", "sed -n '1,300p' f", &body));
    project_rows(&s, &rows);
    rows.extend(reading("new", "sed -n '1,300p' f", &body));
    let mut req = request(&rows);
    req.metadata[super::super::excerpts::CAPABILITY] = json!(true);
    // Two excerpts fit in 9k tokens. One excerpt and a full reread do not.
    let input = ContextPreparationInput::from_request(req)
        .with_reason("before_model_request")
        .with_window_tokens(Some(10_000))
        .with_token_estimate(Some(15_000));
    let output = ContextPreparationOutput::unchanged(input.messages.clone());
    let mut host = Host::default();
    let event = HookEvent::BeforeContext {
        input,
        output,
        target: None,
        model_capabilities: None,
    };
    let response = invoke(
        &event,
        s.path(""),
        "abc",
        &mut host,
        DEFAULT_TARGET,
        &index::Cache::default(),
    )
    .unwrap();
    assert!(matches!(response, HookResponse::ContextPreparation { .. }));
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
}

#[test]
fn one_shot_file_reads_match_by_range_but_not_in_a_bulk_drain() {
    let body = "x".repeat(28_000);
    let file = |id: &str, start: usize| {
        let [mut call, output] = exchange(id, &body, json!({"path":"/repo/file"}));
        call.parts[0].payload = ContentPart::ToolCall {
            call: ToolCall::new(id, "read_file", json!({"path":"file","start_line":start})),
        };
        [call, output]
    };
    for (count, start, full) in [(1, 2, false), (7, 1, true), (8, 1, false)] {
        let s = Session::new();
        let mut rows = vec![CanonicalMessage::text(MessageRole::User, "inspect")];
        rows.extend(file("old", 1));
        project_rows(&s, &rows);
        let [a, b] = file("new", start);
        rows.push(a);
        let mut drain = vec![b];
        for n in 1..count {
            let [a, b] = exchange(&format!("other-{n}"), "other", json!({"exited":true}));
            rows.push(a);
            drain.push(b);
        }
        let at = rows.len();
        rows.extend(drain);
        assert_eq!(project_rows(&s, &rows)[at + 1] == rows[at], full);
    }
}

#[test]
fn an_active_launch_or_unpublished_excerpt_cannot_unlock_a_read() {
    let body = "x".repeat(28_000);
    for active in [true, false] {
        let s = Session::new();
        let mut rows = vec![CanonicalMessage::text(MessageRole::User, "inspect")];
        let [a, mut b] = reading("old", "cat f", &body);
        if active && let ContentPart::ToolResult { result } = &mut b.parts[0].payload {
            result.metadata = json!({"exited":false, "session_id":42});
        }
        rows.extend([a, b]);
        if active {
            assert_eq!(project_rows(&s, &rows)[3], rows[2]);
        } else {
            let store = Store::open(s.path(""), "abc").unwrap();
            let mut preview = rows.clone();
            assert_eq!(
                super::super::excerpts::apply(
                    &rows,
                    &mut preview,
                    &Selection::default(),
                    &store,
                    DEFAULT_TARGET
                )
                .count,
                1
            );
        }
        rows.extend(reading("new", "cat f", &body));
        for _ in 0..2 {
            let view = project_rows(&s, &rows);
            assert!(result(&view[5]).output.contains("middle omitted"));
        }
    }
}

#[test]
fn hiding_the_source_excerpt_keeps_the_recovered_copy_in_the_recent_tail() {
    let s = Session::new();
    let body = "original".repeat(3600);
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "inspect")];
    rows.extend(reading("first", "cat f", &body));
    project_rows(&s, &rows);
    rows.extend(reading("second", "cat f", &body));
    assert_eq!(project_rows(&s, &rows).last(), rows.last());
    assert_eq!(s.json("meter.json")["recoveredRead"], true);
    let id = s.first()["id"].clone();
    s.edit(|m| m["exclude"] = json!([id]));
    rows.extend(reading("third", "cat f", &body));
    let view = project_rows(&s, &rows);
    assert_eq!(view[3], rows[4]);
    assert!(result(&view[5]).output.contains("middle omitted"));
    assert_eq!(s.json("meter.json")["recoveredRead"], false);
    assert!(
        !fs::read_to_string(s.path("short-reads.json"))
            .unwrap()
            .contains("original")
    );
}

#[test]
fn unified_exec_capture_headers_are_verified_and_only_the_body_is_compared() {
    let captured = |id: &str, handle: &str, prefix: &str| {
        let text = format!("{prefix}\nOutput:\n{}", "x".repeat(28_000));
        let rendered = format!(
            "Wall time: 0.0001 seconds\nProcess exited with code 0\nSource capture: {handle} (state=sealed, complete_stream=true); use read_exec_capture to inspect status or read a sealed retained prefix. This is independent of the command exit code.\nOutput:\n{text}"
        );
        let [a, mut b] = reading(id, "cat f", &rendered);
        let ContentPart::ToolResult { result } = &mut b.parts[0].payload else {
            unreachable!()
        };
        result.metadata["source_capture"] =
            json!({"handle": handle, "storage_state":"sealed", "complete_stream":true});
        result.metadata["output_bytes"] = json!(text.len());
        [a, b]
    };
    for case in ["same", "body", "handle", "length", "missing", "extra"] {
        let s = Session::new();
        let mut rows = vec![CanonicalMessage::text(MessageRole::User, "inspect")];
        rows.extend(captured("a", "capture:0001", "first"));
        let first = project_rows(&s, &rows);
        let [a, mut b] = captured(
            "b",
            "capture:0002",
            if case == "body" { "other" } else { "first" },
        );
        let ContentPart::ToolResult { result: new } = &mut b.parts[0].payload else {
            unreachable!()
        };
        match case {
            "handle" => new.metadata["source_capture"]["handle"] = json!("capture:0001"),
            "length" => new.metadata["output_bytes"] = json!(1),
            "missing" => {
                new.metadata
                    .as_object_mut()
                    .unwrap()
                    .remove("source_capture");
            }
            "extra" => new.output = new.output.replacen("\nOutput:", "\nextra\nOutput:", 1),
            _ => (),
        }
        rows.extend([a, b]);
        let view = project_rows(&s, &rows);
        assert_eq!(result(&view[3]), result(&first[3]));
        assert_eq!(view[5] == rows[4], case == "same", "{case}");
    }
}

#[test]
fn review_uses_newest_unique_visible_reads_and_never_edits_the_selection() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(
        MessageRole::User,
        "u".repeat(240_000),
    )];
    for i in 0..85 {
        if i == 53 {
            // This retained 40k user turn and the 24k protected tail both
            // need replay, even though neither is a candidate.
            rows.push(CanonicalMessage::text(
                MessageRole::User,
                "u".repeat(160_000),
            ));
        }
        let cmd = match i {
            48 | 50 => "cat same".to_string(),
            _ => format!("cat f{i}"),
        };
        let body = match i {
            46 => format!("error: problem\n{}", "e".repeat(8000)),
            47 => "y".repeat(28_000), // already excerpted
            53.. => "x".repeat(3000), // the recent 32 fit in half the target
            _ => "x".repeat(8000),
        };
        rows.extend(reading(&format!("read{i}"), &cmd, &body));
    }
    let model = project_rows(&s, &rows);
    let meter = s.json("meter.json");
    let review = &meter["cacheReview"];
    assert_eq!(review["blocks"], 25);
    assert!(review["savedTokens"].as_u64().unwrap() >= 50_000);
    assert!(review["replayTokens"].as_u64().unwrap() >= 64_000);
    assert!(
        review["coldRequestsAt20x"].as_u64().unwrap()
            > review["paybackRequestsAt20x"].as_u64().unwrap()
    );
    let index = fs::read_to_string(s.path("index.jsonl")).unwrap();
    let selected: Vec<_> = index
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let entry: Value = serde_json::from_str(line).unwrap();
            (entry["reviewCandidate"] == true).then_some(i)
        })
        .collect();
    let expected: Vec<usize> = (24..53).filter(|n| ![46, 47, 48, 50].contains(n)).collect();
    assert_eq!(selected, expected);
    assert!(
        serde_json::to_string(model.last().unwrap())
            .unwrap()
            .contains("pay back")
    );
    assert_eq!(s.json("work/memory.json")["exclude"], json!([]));
    assert_eq!(s.json("last-good.json")["exclude"], json!([]));
    // Hide a recent batch explicitly. Earlier still-visible results move into
    // the protected window. Neither the draft nor the old payloads are edited.
    let ids = blocks::scan(&rows)
        .into_iter()
        .skip(69)
        .map(|b| b.id)
        .collect::<Vec<_>>();
    s.edit(|m| m["exclude"] = json!(ids));
    project_rows(&s, &rows);
    let index = fs::read_to_string(s.path("index.jsonl")).unwrap();
    for (i, line) in index.lines().enumerate() {
        let entry: Value = serde_json::from_str(line).unwrap();
        assert_eq!(entry["keepRecent"], (38..69).contains(&i), "row {i}");
        if i >= 38 {
            assert!(entry.get("reviewCandidate").is_none());
        }
    }
}

#[test]
fn compound_shell_steps_get_a_budget_even_without_a_read_plan() {
    for window in [Some(300_000), None] {
        let s = Session::new();
        let mut req = request(&[CanonicalMessage::text(MessageRole::User, "inspect")]);
        req.limits.max_input_tokens = window;
        let steps = proteus_contracts::contracts::MODEL_STEPS_KEY;
        req.metadata = json!({(super::super::excerpts::CAPABILITY):true,
            "proteus/per_result_projection_v1":true, (steps):{}});
        // ~110k input. None of these completed commands is a plain file read.
        for i in 0..110 {
            if i == 70 {
                req.messages
                    .push(CanonicalMessage::text(MessageRole::User, "next task"));
            }
            req.messages.extend(reading(
                &format!("cmd-{i}"),
                &format!("cd src; rg -n name{i} . | head -60"),
                &"x".repeat(4000),
            ));
        }
        let first = measured(&s, &req);
        let draft = s.json("work/memory.json");
        for (i, input, expected) in [(0, 120_000, true), (1, 140_000, false), (2, 160_000, true)] {
            let [a, b] = reading(&format!("tail-{i}"), "git diff --stat | head", "result");
            req.metadata[steps][a.id.to_string()] = json!({"input":input,"cached":input-500});
            req.messages.extend([a, b]);
            let view = measured(&s, &req);
            let meter = s.json("meter.json");
            assert_eq!(view[0].parts[0].payload, first[0].parts[0].payload);
            assert!(meter["cacheReview"].is_null());
            assert!(meter["estimatedSelectableTokens"].as_u64().unwrap() > 70_000);
            // The unread last result is not indexed at all.
            assert_eq!(meter["keepRecentBlocks"], 31);
            assert_eq!(meter["softBatchTokens"], 40_000);
            let notice = serde_json::to_string(view.last().unwrap()).unwrap();
            assert_eq!(
                notice.contains("Working budget"),
                expected,
                "{window:?} at {input}"
            );
            assert_eq!(notice.contains("userTurn (current: 2)"), expected);
            assert!(!notice.contains("reviewCandidate"));
            let retry = measured(&s, &req);
            assert!(
                !serde_json::to_string(retry.last().unwrap())
                    .unwrap()
                    .contains("Working budget")
            );
            assert_eq!(s.json("meter.json"), meter);
        }
        assert_eq!(s.json("work/memory.json"), draft);
        assert_eq!(s.json("meter.json")["excluded"], 0);
    }
}

#[test]
fn a_measured_batch_below_the_read_plan_minimum_still_gets_one_reminder() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(
        MessageRole::User,
        "u".repeat(208_000),
    )];
    for i in 0..54 {
        rows.extend(exchange(
            &i.to_string(),
            &"x".repeat(if i < 22 { 8000 } else { 4000 }),
            json!({"exited":true}),
        ));
    }
    project_rows(&s, &rows);
    assert_eq!(s.json("meter.json")["targetBand"], 0);
    rows.extend(exchange("next", "ok", json!({"exited":true})));
    let mut req = request(&rows);
    req.limits.max_input_tokens = None;
    req.metadata = json!({(super::super::excerpts::CAPABILITY):true,"proteus/per_result_projection_v1":true,
        "previous_model_usage":{"resultId":rows.last().unwrap().id,"inputTokens":145000,"cachedInputTokens":144000}});
    for first in [true, false] {
        let view = measured(&s, &req);
        let meter = s.json("meter.json");
        let available = meter["estimatedSelectableTokens"].as_u64().unwrap();
        assert!((40_000..50_000).contains(&available));
        assert!(meter["cacheReview"].is_null());
        assert_eq!(meter["targetBand"], 2);
        let text = serde_json::to_string(view.last().unwrap()).unwrap();
        assert_eq!(text.contains("Working budget"), first);
    }
    req.limits.max_input_tokens = Some(140_000);
    let view = measured(&s, &req);
    assert!(
        serde_json::to_string(view.last().unwrap())
            .unwrap()
            .contains("% full (~")
    );
}

#[test]
fn no_soft_prune_for_repeated_reads_without_usage_even_at_crossings() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "first")];
    for i in 0..98 {
        rows.extend(reading(&format!("r{i}"), "cat same", &"z".repeat(6000)));
    }
    let mut req = request(&rows);
    req.metadata[super::super::excerpts::CAPABILITY] = json!(true);
    req.limits.max_input_tokens = Some(200_000);
    let output = measured(&s, &req);
    let meter = s.json("meter.json");
    assert!(meter["estimatedSelectableTokens"].as_u64().unwrap() > 50_000);
    assert!(meter["cacheReview"].is_null());
    assert_eq!(meter["targetBand"], 0);
    assert_eq!(output.last(), rows.last());
    req.limits.max_input_tokens = Some(170_000);
    assert!(
        serde_json::to_string(measured(&s, &req).last().unwrap())
            .unwrap()
            .contains("% full (~")
    );
}

#[test]
fn visible_budget_agrees_with_index_after_hiding_a_recent_excerpt_and_answer() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "start")];
    for i in 0..40 {
        let len = if i == 0 || i == 39 { 28_000 } else { 128 };
        rows.extend(exchange(
            &i.to_string(),
            &"x".repeat(len),
            json!({"exited":true}),
        ));
        if i >= 37 {
            rows.push(CanonicalMessage::text(
                MessageRole::Assistant,
                format!("reply {i}"),
            ));
            rows.push(CanonicalMessage::text(MessageRole::User, "continue"));
        }
    }
    project_rows(&s, &rows);
    let blocks = blocks::scan(&rows);
    let last = blocks.len() - 1;
    s.edit(|m| m["exclude"] = json!([blocks[last - 1].id, blocks[last].id]));
    let view = project_rows(&s, &rows);
    let meter = s.json("meter.json");
    let mut selectable = 0;
    for (i, line) in fs::read_to_string(s.path("index.jsonl"))
        .unwrap()
        .lines()
        .enumerate()
    {
        let entry: Value = serde_json::from_str(line).unwrap();
        assert_eq!(entry["id"], blocks[i].id);
        let visible = entry["visibleBytes"].as_u64().unwrap();
        if i >= last - 1 {
            assert_eq!(entry["excluded"], true);
            assert_eq!(visible, 0);
        } else if i == 0 {
            let saved = 28_000 - result(&view[3]).output.len();
            assert!(saved > 0);
            assert_eq!(visible as usize, blocks[i].bytes - saved);
        } else {
            assert_eq!(visible as usize, blocks[i].bytes);
        }
        assert_eq!(entry["keepRecent"], (7..last - 1).contains(&i));
        if i < 7 {
            selectable += visible;
        }
    }
    assert_eq!(meter["excluded"], 2);
    assert_eq!(meter["keepRecentBlocks"], 34);
    assert_eq!(meter["selectableBytes"], selectable);
}

#[test]
#[ignore = "local OCM projection measurement; no timing threshold"]
fn measure_working_projection() {
    let s = Session::new();
    let mut rows = vec![CanonicalMessage::text(MessageRole::User, "start")];
    for i in 0..1024 {
        rows.extend(exchange(
            &i.to_string(),
            &"x".repeat(256),
            json!({"exited":true}),
        ));
    }
    rows.push(CanonicalMessage::text(MessageRole::User, "next"));
    let mut req = request(&rows);
    req.limits.max_input_tokens = Some(300_000);
    req.metadata =
        json!({(super::super::excerpts::CAPABILITY):true,"proteus/per_result_projection_v1":true});
    let cache = index::Cache::default();
    for hidden in [0, 512] {
        if hidden > 0 {
            let ids: Vec<_> = blocks::scan(&rows)
                .into_iter()
                .take(hidden)
                .map(|b| b.id)
                .collect();
            s.edit(|m| m["exclude"] = json!(ids));
        }
        let mut store = Store::open(s.path(""), "abc").unwrap();
        let mut run = || {
            let HookResponse::ModelContext { messages, .. } =
                project(&req, &mut store, DEFAULT_TARGET, &cache, || Ok(())).unwrap()
            else {
                panic!()
            };
            assert_eq!(messages.len(), rows.len() + 1 - hidden * 2);
        };
        run();
        let mut samples = [0; 21];
        for sample in &mut samples {
            let start = std::time::Instant::now();
            run();
            *sample = start.elapsed().as_micros();
        }
        samples.sort_unstable();
        let meter = s.json("meter.json");
        assert_eq!(meter["excluded"], hidden);
        assert_eq!(meter["keepRecentBlocks"], 32);
        eprintln!(
            "OCM: blocks=1024 excluded={hidden} median_us={}",
            samples[10]
        );
    }
}

#[test]
fn preflight_sizes_the_same_excerpts_without_changing_visible_history() {
    use super::super::{
        Selection,
        excerpts::{apply, preview_tokens},
    };
    use crate::remote_history::estimate_messages;

    let mut original = vec![
        CanonicalMessage::text(MessageRole::User, "question"),
        CanonicalMessage::new(MessageRole::Assistant, vec![]),
    ];
    for (id, body, meta) in [
        ("short", "tiny".to_owned(), json!({"exited":true})),
        (
            "unicode",
            format!("a{}🦀", "中é🦀".repeat(4700)),
            json!({"exited":true}),
        ),
        (
            "active",
            "running".repeat(7000),
            json!({"exited":false,"session_id":3}),
        ),
        ("hidden", "hidden".repeat(8000), json!({"exited":true})),
        ("last", "last".repeat(7200), json!({"exited":true})),
    ] {
        original.extend(exchange(id, &body, meta));
    }
    original.push(CanonicalMessage::text(MessageRole::User, "next"));
    let saved = original.clone();
    let mut visible = original.clone();
    visible.remove(9); // result "hidden" is not part of the projected history
    let mut materialized = visible.clone();

    let a = Session::new();
    let b = Session::new();
    let a_store = Store::open(a.path(""), "abc").unwrap();
    let b_store = Store::open(b.path(""), "abc").unwrap();
    assert_eq!(
        apply(
            &original,
            &mut materialized,
            &Selection::default(),
            &a_store,
            8_000
        )
        .count,
        2
    );
    assert_eq!(
        preview_tokens(&original, &visible, &b_store),
        Some(estimate_messages(&materialized)),
    );
    assert_eq!(b_store.short_reads(), Default::default()); // no model receipt
    for entry in fs::read_dir(a.path("archive/blocks")).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(
            fs::read(entry.path()).unwrap(),
            fs::read(b.path("archive/blocks").join(entry.file_name())).unwrap(),
        );
    }
    assert_eq!(fs::read_dir(b.path("archive/blocks")).unwrap().count(), 2);
    assert_eq!(visible[5], original[5]); // UTF-8 source row remains untouched
    assert_eq!(original, saved);

    let missing = Session::new();
    fs::remove_dir(missing.path("archive/blocks")).unwrap();
    let store = Store::open(missing.path(""), "abc").unwrap();
    assert_eq!(preview_tokens(&original, &visible, &store), None);
    assert_eq!(preview_tokens(&original, &visible[..2], &store), None);
}
