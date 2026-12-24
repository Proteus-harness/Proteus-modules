use super::*;
mod schema_token_count;

use proteus_contracts::{
    contracts::{ToolSelectionInput, ToolSelectionRequest},
    domain::{
        AgentTask, HostedToolConfig, ToolSafety, ToolSpec, ToolSurface, WebSearchHostedToolConfig,
    },
};

#[test]
fn selector_rejects_unknown_or_malformed_export_config() {
    for config in [
        json!({"max_hot_tools":"oops"}),
        json!({"always_include":[42]}),
        json!({"typo":true}),
        json!({"max_hot_tools":0}),
    ] {
        assert!(
            DynamicSelectionConfig::from_value(&config).is_err(),
            "{config}"
        );
    }
}

fn spec(name: &str, description: &str, safety: ToolSafety) -> ToolSpec {
    ToolSpec::new(name, description, json!({ "type": "object" }), safety)
}

fn control_spec(name: &str, safety: ToolSafety) -> ToolSpec {
    spec(name, "Collaboration control", safety).with_metadata(json!({
        "hot": true,
        "category": "proteus_agent_control"
    }))
}

fn hosted_web_search_spec() -> ToolSpec {
    spec("web_search", "Search the web", ToolSafety::Network).with_surface(
        ToolSurface::provider_hosted(HostedToolConfig::WebSearch {
            config: WebSearchHostedToolConfig::default(),
        }),
    )
}

fn select(query: &str, max_tools: usize, candidates: Vec<ToolSpec>) -> ToolSelectionOutput {
    let task = AgentTask::new(query.to_owned(), std::env::current_dir().unwrap());
    let request = ToolSelectionRequest::new(task)
        .with_query(query)
        .with_max_tools(max_tools);
    let input = ToolSelectionInput::new(request, candidates);
    select_with_input(input)
}

fn select_with_input(input: ToolSelectionInput) -> ToolSelectionOutput {
    select_with_config(input, json!({}))
}

fn select_with_config(input: ToolSelectionInput, config: Value) -> ToolSelectionOutput {
    let output = ToolSelectionOutput::new(input.candidates.clone());
    select_with_preceding(input, output, config)
}

fn select_with_preceding(
    input: ToolSelectionInput,
    output: ToolSelectionOutput,
    config: Value,
) -> ToolSelectionOutput {
    struct Host;
    impl HookModuleHost for Host {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(false)
        }
    }
    let hook = HookInput {
        event: HookEvent::BeforeToolSelection { input, output },
        attribution: proteus_contracts::contracts::ExecutionAttribution::detached(
            proteus_contracts::domain::new_execution_id(),
        ),
        cwd: std::env::current_dir().unwrap(),
        conversation: None,
    };
    let module = DynamicToolSelectionHook {
        config: DynamicSelectionConfig::from_value(&config).unwrap(),
    };
    let output_json = module
        .invoke_json(serde_json::to_string(&hook).unwrap(), &mut Host)
        .unwrap();
    assert!(!module.needs_conversation());
    let typed = module.invoke(&hook, &mut Host).unwrap();
    assert_eq!(typed, serde_json::from_str(&output_json).unwrap());
    match typed {
        HookResponse::ToolSelection { output } => output,
        other => panic!("unexpected selection hook response: {other:?}"),
    }
}

#[test]
fn dynamic_selector_keeps_user_input_and_boosts_intent_tools() {
    let output = select(
        "fix code and run tests",
        5,
        vec![
            spec("request_user_input", "Ask user", ToolSafety::ReadOnly),
            spec("shell", "Run commands", ToolSafety::RunsCommands),
            spec("git_diff", "Show git diff", ToolSafety::ReadOnly),
            spec("read_file", "Read a file", ToolSafety::ReadOnly),
            spec("grep", "Search files", ToolSafety::ReadOnly),
            spec("apply_patch", "Apply patch", ToolSafety::WritesFiles),
            spec("remember_fact", "Remember fact", ToolSafety::ReadOnly),
        ],
    );

    let names = output
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "request_user_input",
            "shell",
            "apply_patch",
            "read_file",
            "grep"
        ]
    );
    assert_eq!(output.metadata["selector"], "tool_selection.dynamic");
    assert_eq!(
        output.metadata["selected_tool_reasons"]["request_user_input"],
        "always_include"
    );
    assert_eq!(
        output.metadata["selected_tool_reasons"]["shell"],
        "intent_match"
    );
    assert_eq!(output.metadata["hidden_count"], 2);
}

#[test]
fn dynamic_selector_penalizes_non_read_only_tools_in_plan_phase() {
    let task = AgentTask::new(
        "fix code and run tests".to_owned(),
        std::env::current_dir().unwrap(),
    );
    let request = ToolSelectionRequest::new(task)
        .with_query("fix code and run tests")
        .with_max_tools(3)
        .with_phase("plan");
    // Пустой always_include, чтобы проверить именно скоринг.
    let input = ToolSelectionInput::new(
        request,
        vec![
            spec("shell", "Run commands", ToolSafety::RunsCommands),
            spec("apply_patch", "Apply patch", ToolSafety::WritesFiles),
            spec("read_file", "Read a file", ToolSafety::ReadOnly),
            spec("grep", "Search files", ToolSafety::ReadOnly),
            spec("git_diff", "Show git diff", ToolSafety::ReadOnly),
            spec("list_dir", "List directory", ToolSafety::ReadOnly),
        ],
    );

    let output = select_with_config(input, json!({ "always_include": ["read_file"] }));

    let names = output
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert!(!names.contains(&"shell"), "{names:?}");
    assert!(!names.contains(&"apply_patch"), "{names:?}");
    assert_eq!(output.metadata["phase"], json!("plan"));
}

#[test]
fn dynamic_selector_never_invents_tools_when_all_candidates_fit() {
    let output = select(
        "read files",
        10,
        vec![
            spec("read_file", "Read a file", ToolSafety::ReadOnly),
            spec("grep", "Search files", ToolSafety::ReadOnly),
        ],
    );

    let names = output
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["read_file", "grep"]);
    assert_eq!(
        output.metadata["selected_tool_reasons"]["read_file"],
        "all_candidates_fit"
    );
    assert_eq!(output.metadata["hidden_count"], 0);
    let expected = json!(estimate_tool_schema_tokens(&output.tools));
    assert_eq!(output.metadata["estimated_schema_tokens_before"], expected);
    assert_eq!(output.metadata["estimated_schema_tokens_after"], expected);
    assert_eq!(output.metadata["estimated_schema_tokens_saved"], 0);
    let preceding = vec![spec("grep", "Search files", ToolSafety::ReadOnly)];
    let input = ToolSelectionInput::new(
        ToolSelectionRequest::new(AgentTask::new("read", std::env::current_dir().unwrap())),
        vec![
            spec("read_file", "Read a file", ToolSafety::ReadOnly),
            preceding[0].clone(),
        ],
    );
    let narrowed = select_with_preceding(
        input,
        ToolSelectionOutput::new(preceding.clone()),
        json!({}),
    );
    assert_eq!(
        narrowed.tools, preceding,
        "selector cannot restore an earlier hook omission"
    );
}

#[test]
fn dynamic_selector_uses_export_config() {
    let task = AgentTask::new("read files".to_owned(), std::env::current_dir().unwrap());
    let request = ToolSelectionRequest::new(task);
    let input = ToolSelectionInput::new(
        request,
        vec![
            spec("git_status", "Show git status", ToolSafety::ReadOnly),
            spec("read_file", "Read a file", ToolSafety::ReadOnly),
            spec("grep", "Search files", ToolSafety::ReadOnly),
        ],
    );

    let output = select_with_config(
        input,
        json!({
            "max_hot_tools": 2,
            "always_include": ["git_status"],
        }),
    );
    let names = output
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["git_status", "read_file"]);
    assert_eq!(output.metadata["max_tools"], 2);
    assert_eq!(
        output.metadata["selected_tool_reasons"]["git_status"],
        "always_include"
    );
}

#[test]
fn collaboration_control_group_is_atomic_and_preserves_hot_tool_budget() {
    let task = AgentTask::new("stable", std::env::current_dir().unwrap());
    let request = ToolSelectionRequest::new(task).with_max_tools(3);
    let input = ToolSelectionInput::new(
        request,
        vec![
            spec("request_user_input", "Ask", ToolSafety::ReadOnly),
            control_spec("spawn_agent", ToolSafety::WritesFiles),
            control_spec("list_agents", ToolSafety::ReadOnly),
            control_spec("wait_agent", ToolSafety::ReadOnly),
            control_spec("interrupt_agent", ToolSafety::ReadOnly),
            control_spec("send_message", ToolSafety::WritesFiles),
            control_spec("followup_task", ToolSafety::WritesFiles),
            spec("read_file", "Read", ToolSafety::ReadOnly),
            spec("grep", "Search", ToolSafety::ReadOnly),
            spec("remember_fact", "Remember", ToolSafety::ReadOnly),
        ],
    );

    let output = select_with_input(input);
    let names = output
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    for required in [
        "request_user_input",
        "spawn_agent",
        "list_agents",
        "wait_agent",
        "interrupt_agent",
        "send_message",
        "followup_task",
        "read_file",
        "grep",
    ] {
        assert!(names.contains(required), "missing {required}: {names:?}");
    }
    assert_eq!(output.metadata["max_tools"], 9);
    assert_eq!(
        output.metadata["selected_tool_reasons"]["followup_task"],
        "control_group"
    );
}

#[test]
fn implicit_task_text_keeps_cache_stable_hot_set() {
    let candidates = vec![
        spec("shell", "Run commands", ToolSafety::RunsCommands),
        spec("apply_patch", "Apply patch", ToolSafety::WritesFiles),
        spec("read_file", "Read a file", ToolSafety::ReadOnly),
        spec("grep", "Search files", ToolSafety::ReadOnly),
    ];
    let select_task = |text: &str| {
        let task = AgentTask::new(text, std::env::current_dir().unwrap());
        let request = ToolSelectionRequest::new(task).with_max_tools(2);
        select_with_input(ToolSelectionInput::new(request, candidates.clone()))
    };

    let run = select_task("run the tests in a shell");
    let edit = select_task("apply a patch to the code");
    let names = |output: &ToolSelectionOutput| {
        output
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()
    };

    assert_eq!(names(&run), names(&edit));
    assert_eq!(run.metadata["query"], "");
    assert_eq!(run.metadata["query_source"], "stable_hot_set");
}

#[test]
fn plan_phase_filters_writes_even_when_all_candidates_fit() {
    let task = AgentTask::new("plan changes", std::env::current_dir().unwrap());
    let request = ToolSelectionRequest::new(task)
        .with_max_tools(10)
        .with_phase("plan");
    let output = select_with_input(ToolSelectionInput::new(
        request,
        vec![
            spec("read_file", "Read", ToolSafety::ReadOnly),
            spec("write_file", "Write", ToolSafety::WritesFiles),
            spec("shell", "Run", ToolSafety::RunsCommands),
        ],
    ));

    assert_eq!(
        output
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["read_file"]
    );
    assert_eq!(
        output.metadata["estimated_schema_tokens_after"],
        json!(estimate_tool_schema_tokens(&output.tools))
    );
    assert!(
        output.metadata["estimated_schema_tokens_saved"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn always_include_is_deduplicated_and_can_clear_defaults() {
    let task = AgentTask::new("stable", std::env::current_dir().unwrap());
    let request = ToolSelectionRequest::new(task).with_max_tools(2);
    let candidates = vec![
        spec("request_user_input", "Ask", ToolSafety::ReadOnly),
        spec("read_file", "Read", ToolSafety::ReadOnly),
        spec("grep", "Search", ToolSafety::ReadOnly),
    ];
    let deduplicated = select_with_config(
        ToolSelectionInput::new(request.clone(), candidates.clone()),
        json!({
            "always_include": ["request_user_input", "request_user_input"]
        }),
    );
    assert_eq!(deduplicated.tools.len(), 2);
    assert_eq!(deduplicated.tools[0].name, "request_user_input");

    let cleared = select_with_config(
        ToolSelectionInput::new(request, candidates),
        json!({ "always_include": [] }),
    );
    assert_eq!(cleared.tools[0].name, "read_file");
    assert!(
        !cleared
            .tools
            .iter()
            .any(|tool| tool.name == "request_user_input")
    );
}

#[test]
fn provider_hosted_tool_stays_direct_outside_hot_tool_budget() {
    let output = select(
        "stable",
        1,
        vec![
            spec("read_file", "Read", ToolSafety::ReadOnly),
            hosted_web_search_spec(),
            spec("remember_fact", "Remember", ToolSafety::WritesFiles),
        ],
    );
    let names = output
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();

    assert!(names.contains(&"web_search"), "{names:?}");
    assert_eq!(output.metadata["max_tools"], 2);
    assert_eq!(
        output.metadata["selected_tool_reasons"]["web_search"],
        "provider_hosted_direct"
    );
}

#[test]
fn scoring_preserves_weights_and_reason_precedence() {
    let cases = [
        (
            "shell",
            "",
            ToolSafety::RunsCommands,
            false,
            "TEST",
            101.5,
            "intent_match",
        ),
        (
            "apply_patch",
            "",
            ToolSafety::WritesFiles,
            false,
            "FIX",
            94.0,
            "intent_match",
        ),
        (
            "write_file",
            "",
            ToolSafety::WritesFiles,
            false,
            "CREATE",
            73.0,
            "intent_match",
        ),
        (
            "remember_fact",
            "",
            ToolSafety::ReadOnly,
            false,
            "MEMORY",
            56.5,
            "intent_match",
        ),
        (
            "shell",
            "",
            ToolSafety::RunsCommands,
            true,
            "TEST",
            126.5,
            "metadata_hot",
        ),
        (
            "read_file",
            "",
            ToolSafety::ReadOnly,
            false,
            "READ_FILE",
            18.5,
            "codex_hot_set",
        ),
        (
            "extra",
            "Needle NEEDLE",
            ToolSafety::ReadOnly,
            false,
            "needle",
            2.5,
            "lexical_match",
        ),
        (
            "extra",
            "needle",
            ToolSafety::ReadOnly,
            true,
            "needle",
            27.5,
            "metadata_hot",
        ),
        (
            "extra",
            "",
            ToolSafety::ReadOnly,
            false,
            "",
            0.5,
            "codex_hot_set",
        ),
        (
            "extra",
            "",
            ToolSafety::Network,
            false,
            "",
            -1.0,
            "codex_hot_set",
        ),
        (
            "extra",
            "needle",
            ToolSafety::Dangerous,
            false,
            "needle",
            0.0,
            "lexical_match",
        ),
        (
            "extra",
            "",
            ToolSafety::ReadOnly,
            false,
            "object",
            1.5,
            "lexical_match",
        ),
    ];
    for (name, description, safety, hot, query, expected_score, expected_reason) in cases {
        let tool = spec(name, description, safety).with_metadata(json!({"hot": hot}));
        let actual = score_tool(&tool, &tokenize(query));
        assert_eq!(actual.score, expected_score, "{name}: {query:?}");
        assert_eq!(actual.reason, expected_reason, "{name}: {query:?}");
    }

    let tool = spec("extra", "", ToolSafety::ReadOnly)
        .with_metadata(json!({"needle": ["NEEDLE", {"tags": ["needle"]}]}));
    let actual = score_tool(&tool, &tokenize("Needle needle"));
    assert_eq!(actual.score, 2.5);
    assert_eq!(actual.reason, "lexical_match");

    let tool = ToolSpec::new(
        "needle",
        "Needle needle 中",
        json!({"NEEDLE": ["needle", "中"]}),
        ToolSafety::ReadOnly,
    )
    .with_metadata(json!({"needle": ["NEEDLE", {"中": ["中", "needle"]}]}));
    let actual = score_tool(&tool, &tokenize("Needle NEEDLE 中"));
    // Name 6, description 4, schema 2, metadata 4, read-only 0.5.
    assert_eq!(actual.score, 16.5);
    assert_eq!(actual.reason, "lexical_match");
}

#[test]
fn selector_preserves_empty_unicode_queries_and_case_sensitive_ties() {
    let candidates = ["zeta", "alpha", "Alpha"]
        .into_iter()
        .map(|name| spec(name, "École 中 stanbul ___ read_file", ToolSafety::ReadOnly))
        .collect::<Vec<_>>();
    for (query, lexical_match) in [
        ("", false),
        (" \t\n", false),
        ("é ab __ !", false),
        ("read file", false),
        ("ÉCOLE école", true),
        ("中 中", true),
        ("İSTANBUL", true),
        ("READ_FILE read_file", true),
        ("___", true),
    ] {
        let output = select(query, 2, candidates.clone());
        assert_eq!(
            output.tools,
            vec![candidates[2].clone(), candidates[1].clone()]
        );
        let expected_reason = if lexical_match {
            "lexical_match"
        } else {
            "codex_hot_set"
        };
        assert_eq!(
            output.metadata["selected_tool_reasons"],
            json!({"Alpha": expected_reason, "alpha": expected_reason}),
            "{query:?}"
        );
        let effective_query = if query.trim().is_empty() { "" } else { query };
        assert_eq!(output.metadata["query"], effective_query);
        assert_eq!(
            output.metadata["query_source"],
            if effective_query.is_empty() {
                "stable_hot_set"
            } else {
                "explicit"
            }
        );
    }
}

#[test]
fn selector_keeps_input_order_when_score_and_name_both_tie() {
    let first =
        spec("duplicate", "needle", ToolSafety::ReadOnly).with_metadata(json!({"ordinal": 1}));
    let second =
        spec("duplicate", "needle", ToolSafety::ReadOnly).with_metadata(json!({"ordinal": 2}));
    let output = select("needle", 1, vec![first.clone(), second]);
    assert_eq!(output.tools, vec![first]);
    assert_eq!(
        output.metadata["selected_tool_reasons"]["duplicate"],
        "lexical_match"
    );
}

#[test]
fn selector_reports_the_last_ranked_reason_without_deduplicating_rows() {
    let hot = spec("duplicate", "", ToolSafety::ReadOnly).with_metadata(json!({"hot": true}));
    let lexical = spec("duplicate", "needle", ToolSafety::ReadOnly);
    let candidates = vec![
        lexical.clone(),
        spec("other", "", ToolSafety::Network),
        hot.clone(),
    ];

    let ranked = select("needle", 2, candidates.clone());
    assert_eq!(ranked.tools, [hot, lexical]);
    assert_eq!(
        ranked.metadata["selected_tools"],
        json!(["duplicate", "duplicate"])
    );
    assert_eq!(
        ranked.metadata["selected_tool_reasons"],
        json!({"duplicate": "lexical_match"})
    );

    let all_fit = select("needle", 3, candidates.clone());
    assert_eq!(all_fit.tools, candidates);
    assert_eq!(
        all_fit.metadata["selected_tools"],
        json!(["duplicate", "other", "duplicate"])
    );
    assert_eq!(
        all_fit.metadata["selected_tool_reasons"],
        json!({"duplicate": "all_candidates_fit", "other": "all_candidates_fit"})
    );
}

#[test]
fn selector_ranks_only_the_needed_prefix_of_a_large_catalog() {
    let tools: Vec<_> = (0..4096)
        .map(|i| {
            let id = (i * 1553) % 4096;
            spec(&format!("catalog_{id:04}"), "needle", ToolSafety::ReadOnly)
        })
        .collect();
    let request = ToolSelectionRequest::new(AgentTask::new("needle", ".".into()))
        .with_query("needle")
        .with_max_tools(5);
    let config = DynamicSelectionConfig::from_value(&json!({"always_include":[]})).unwrap();
    RANK_COMPARISONS.set(0);
    let output = select_tools(&request, &tools, &config);
    assert_eq!(
        output
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        [
            "catalog_0000",
            "catalog_0001",
            "catalog_0002",
            "catalog_0003",
            "catalog_0004"
        ]
    );
    let comparisons = RANK_COMPARISONS.get();
    eprintln!("ranking comparisons: {comparisons}");
    assert!(comparisons < 20_000);
}

#[test]
fn selector_indexes_a_large_required_name_list_without_changing_order() {
    let tools: Vec<_> = (0..4096)
        .map(|i| {
            spec(
                &format!("tool_{i:04}"),
                "catalog tool",
                ToolSafety::ReadOnly,
            )
        })
        .collect();
    let required: Vec<_> = tools[3968..]
        .iter()
        .rev()
        .map(|tool| tool.name.clone())
        .collect();
    let request = ToolSelectionRequest::new(AgentTask::new("select tools", ".".into()))
        .with_max_tools(required.len());
    let config = DynamicSelectionConfig::from_value(&json!({"always_include": required})).unwrap();
    REQUIRED_PROBES.set(0);
    let output = select_tools(&request, &tools, &config);
    assert!(
        output
            .tools
            .iter()
            .map(|tool| &tool.name)
            .eq(required.iter())
    );
    let probes = REQUIRED_PROBES.get();
    eprintln!("required-name probes: {probes}");
    assert!(probes <= 8192);
}

#[test]
fn owned_tool_selection_does_not_copy_large_selected_schema() {
    let body = "documentation text 🙂\n".repeat(32_768);
    let preferred = ToolSpec::new(
        "preferred",
        "needle",
        json!({"description": body}),
        ToolSafety::ReadOnly,
    );
    let pointer = preferred.input_schema["description"]
        .as_str()
        .unwrap()
        .as_ptr();
    let tools = vec![spec("later", "", ToolSafety::ReadOnly), preferred];
    let request = ToolSelectionRequest::new(AgentTask::new("needle", ".".into()))
        .with_query("needle")
        .with_max_tools(1);
    let config = DynamicSelectionConfig::from_value(&json!({"always_include":[]})).unwrap();
    let expected = select_tools(&request, &tools, &config);
    let actual = select_owned_tools(&request, tools, &config);
    assert!(actual == expected);
    assert_eq!(
        actual.tools[0].input_schema["description"]
            .as_str()
            .unwrap()
            .as_ptr(),
        pointer
    );
}

#[test]
fn selector_reuses_required_name_index_when_the_budget_must_expand() {
    let tools: Vec<_> = (0..4096)
        .map(|i| {
            spec(
                &format!("tool_{i:04}"),
                "catalog tool",
                ToolSafety::ReadOnly,
            )
        })
        .collect();
    let required: Vec<_> = tools[3968..]
        .iter()
        .rev()
        .map(|tool| tool.name.clone())
        .collect();
    let request =
        ToolSelectionRequest::new(AgentTask::new("select tools", ".".into())).with_max_tools(2);
    let config = DynamicSelectionConfig::from_value(&json!({"always_include": required})).unwrap();
    REQUIRED_PROBES.set(0);
    let output = select_tools(&request, &tools, &config);
    assert_eq!(output.metadata["max_tools"], 128);
    assert!(
        output
            .tools
            .iter()
            .map(|tool| &tool.name)
            .eq(required.iter())
    );
    let probes = REQUIRED_PROBES.get();
    eprintln!("expanded-budget required-name probes: {probes}");
    assert!(probes <= 8192);
}
