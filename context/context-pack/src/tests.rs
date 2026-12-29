use super::*;
use crate::search_queries::extract_search_queries;
use proteus_contracts::domain::SearchQuery;
use std::process::Command;

#[test]
fn task_is_available_to_providers_but_not_duplicated_in_context() {
    use proteus_contracts::process_module::{ContextBuilderModuleHost, ProcessModuleResult};

    let text = "Ж🦀".repeat(32_768);
    let len = text.len();
    let input = || AgentTask::new(text.clone(), "fixture-root".into());

    struct FixtureHost(std::sync::atomic::AtomicUsize);
    impl ContextBuilderModuleHost for FixtureHost {
        fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
            unreachable!("uses the typed callback")
        }

        fn context_provider_chunks(
            &self,
            request: proteus_contracts::contracts::ProcessContextProviderInput,
        ) -> ProcessModuleResult<Vec<ContextChunk>> {
            assert_eq!(request.task.text.len(), 192 * 1024);
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(vec![
                ContextChunk::new("tied-fixture", request.task.text).with_score(1.0),
            ])
        }
    }
    let mut host = FixtureHost(std::sync::atomic::AtomicUsize::new(0));
    let simple = input();
    let bundle =
        build_simple_context(simple, &mut host, config_or_default(Value::Null).unwrap()).unwrap();
    assert!(bundle.chunks.is_empty());

    let repo = input();
    let bundle = build_repo_aware_context(
        repo,
        &mut host,
        RepoAwareContextConfig {
            providers: vec!["fixture-provider".into()],
            max_context_bytes: len,
            ..config_or_default(Value::Null).unwrap()
        },
    )
    .unwrap();
    assert_eq!(host.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(bundle.chunks.len(), 1);
    assert_eq!(bundle.chunks[0].source, "tied-fixture");
    assert_eq!(bundle.chunks[0].content, text);
    assert_eq!(bundle.token_estimate, Some(token_estimate(&bundle.chunks)));
}

#[test]
fn context_entrypoints_decode_config_before_calling_providers() {
    use proteus_contracts::process_module::{ContextBuilderModuleHost, ProcessModuleResult};

    #[derive(Default)]
    struct FixtureHost(std::sync::Mutex<Vec<String>>);

    impl ContextBuilderModuleHost for FixtureHost {
        fn context_provider_json(
            &self,
            provider: String,
            _request: String,
        ) -> ProcessModuleResult<String> {
            self.0.lock().unwrap().push(provider);
            Ok("[]".to_owned())
        }
    }

    let task = proteus_contracts::domain::AgentTask::new("inspect the note", "fixture-root".into());
    let invocation = |config| {
        serde_json::to_string(&ContextBuilderModuleInput {
            task: task.clone(),
            config,
            attribution: proteus_contracts::contracts::ExecutionAttribution::detached(
                proteus_contracts::domain::new_execution_id(),
            ),
        })
        .unwrap()
    };
    for (builder, config) in [
        (
            &ContextBuilder::Simple as &dyn ContextBuilderModule,
            json!({"memory_provider":"fixture_provider","max_search_results":0}),
        ),
        (
            &ContextBuilder::RepoAware as &dyn ContextBuilderModule,
            json!({"providers":["fixture_provider"]}),
        ),
        (
            &ContextBuilder::Codex as &dyn ContextBuilderModule,
            json!({"providers":["fixture_provider"]}),
        ),
    ] {
        let mut host = FixtureHost::default();
        let error = builder
            .build_json(invocation(json!({"fixture_typo":true})), &mut host)
            .unwrap_err();
        assert!(error.message.contains("unknown field `fixture_typo`"));
        assert!(host.0.lock().unwrap().is_empty());
        builder.build_json(invocation(config), &mut host).unwrap();
        assert_eq!(host.0.into_inner().unwrap(), ["fixture_provider"]);
    }
}

#[test]
fn context_configs_reject_unknown_keys_and_keep_known_limits() {
    for invalid in [
        serde_json::from_value::<SimpleContextConfig>(json!({"max_search_results": 0, "typo": 1}))
            .is_err(),
        serde_json::from_value::<RepoAwareContextConfig>(
            json!({"max_search_results": 0, "typo": 1}),
        )
        .is_err(),
        serde_json::from_value::<CodexContextConfig>(json!({"max_search_results": 0, "typo": 1}))
            .is_err(),
    ] {
        assert!(invalid);
    }
    assert_eq!(
        serde_json::from_value::<SimpleContextConfig>(json!({"max_search_results": 0}))
            .unwrap()
            .max_search_results,
        0
    );
    assert_eq!(
        serde_json::from_value::<RepoAwareContextConfig>(json!({"max_search_results": 0}))
            .unwrap()
            .max_search_results,
        0
    );
    assert_eq!(
        serde_json::from_value::<CodexContextConfig>(json!({"max_search_results": 0}))
            .unwrap()
            .max_search_results,
        0
    );
}

#[test]
fn zero_search_limit_skips_host_search_in_all_builders() {
    use proteus_contracts::process_module::{ContextBuilderModuleHost, ProcessModuleResult};

    struct NoSearchHost;
    impl ContextBuilderModuleHost for NoSearchHost {
        fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
            panic!("disabled retrieval must not call a provider")
        }
    }
    let input = AgentTask::new("Find approval policy", PathBuf::from("/ws"));
    let mut host = NoSearchHost;
    let simple = build_simple_context(
        input.clone(),
        &mut host,
        SimpleContextConfig {
            max_search_results: 0,
            search_provider: Some("search-fixture".into()),
            ..config_or_default(Value::Null).unwrap()
        },
    )
    .unwrap();
    assert!(simple.chunks.is_empty());
    let repo = build_repo_aware_context(
        input.clone(),
        &mut host,
        RepoAwareContextConfig {
            providers: vec!["search".into()],
            max_search_results: 0,
            search_provider: Some("search-fixture".into()),
            ..config_or_default(Value::Null).unwrap()
        },
    )
    .unwrap();
    assert!(repo.chunks.is_empty());
    let codex = build_codex_context(
        input,
        &mut host,
        CodexContextConfig {
            providers: vec!["search".into()],
            max_search_results: 0,
            search_provider: Some("search-fixture".into()),
            ..config_or_default(Value::Null).unwrap()
        },
    )
    .unwrap();
    assert!(codex.chunks.is_empty());
}

#[test]
fn both_profiles_honor_manifest_and_tree_limits() {
    use proteus_contracts::process_module::{ContextBuilderModuleHost, ProcessModuleResult};

    struct NoHost;
    impl ContextBuilderModuleHost for NoHost {
        fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
            panic!("file collectors must not call a provider")
        }
    }

    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("Manifest.txt"), "abcdefgh").unwrap();
    std::fs::write(root.path().join("Ignored.txt"), "ignore me").unwrap();
    std::fs::create_dir(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/nested.txt"), "nested").unwrap();

    let input = serde_json::to_string(&ContextBuilderModuleInput {
        task: proteus_contracts::domain::AgentTask::new("inspect", root.path().into()),
        attribution: proteus_contracts::contracts::ExecutionAttribution::detached(
            proteus_contracts::domain::new_execution_id(),
        ),
        config: json!({
            "providers": ["manifest", "repo_tree"],
            "manifest_files": ["Manifest.txt"],
            "max_bytes_per_file": 4,
            "repo_tree_max_entries": 4,
            "repo_tree_max_depth": 0,
            "repo_tree_skip_entries": ["Ignored.txt"],
        }),
    })
    .unwrap();
    for (builder, profile) in [
        (
            &ContextBuilder::RepoAware as &dyn ContextBuilderModule,
            "repo_aware",
        ),
        (
            &ContextBuilder::Codex as &dyn ContextBuilderModule,
            "codex_context",
        ),
    ] {
        let bundle: ContextBundle =
            serde_json::from_str(&builder.build_json(input.clone(), &mut NoHost).unwrap()).unwrap();
        let collectors = &bundle.chunks;
        assert_eq!(collectors.len(), 2);
        assert_eq!(collectors[0].source, format!("{profile}:manifest"));
        assert_eq!(collectors[0].content, "abcd");
        assert_eq!(collectors[1].source, format!("{profile}:repo_tree"));
        assert_eq!(collectors[1].content, "Manifest.txt\nsrc/");
    }
}

#[test]
fn exact_byte_budget_keeps_every_chunk_in_provider_order() {
    let chunks = vec![
        ContextChunk::new("low", "я").with_score(0.1),
        ContextChunk::new("rules", "a").with_metadata(json!({"provider": "project_instructions"})),
        ContextChunk::new("high", "").with_score(1.0),
    ];
    let (retained, estimate) = apply_byte_budget(chunks.clone(), 3).unwrap();
    assert_eq!(retained, chunks);
    assert_eq!(estimate, token_estimate(&retained));
}

#[test]
fn byte_budget_prefers_higher_score_and_restores_original_order() {
    let chunks = vec![
        ContextChunk::new("low", "11111").with_score(0.1),
        ContextChunk::new("high_a", "22222").with_score(0.9),
        ContextChunk::new("high_b", "33333").with_score(0.8),
    ];

    let (selected, estimate) = apply_byte_budget(chunks, 10).unwrap();
    assert_eq!(estimate, token_estimate(&selected));

    assert_eq!(
        selected
            .iter()
            .map(|chunk| chunk.source.as_str())
            .collect::<Vec<_>>(),
        vec!["high_a", "high_b"]
    );
}

#[test]
fn regression_context_budget_keeps_project_instructions_before_ranked_evidence() {
    let instructions = chunk(
        "repo_aware:project_instructions",
        None,
        "rules".into(),
        0.95,
        "project_instructions",
        "project instruction file",
    );
    let (selected, estimate) = apply_byte_budget(
        vec![
            ContextChunk::new("search", "noise").with_score(1.0),
            instructions,
        ],
        5,
    )
    .unwrap();
    assert_eq!(estimate, token_estimate(&selected));
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].content, "rules");
}

#[test]
fn context_budget_reports_project_instruction_overflow_instead_of_dropping_rules() {
    for limit in [0, 4] {
        let instructions = chunk(
            "repo_aware:project_instructions",
            None,
            "rules".into(),
            0.95,
            "project_instructions",
            "project instruction file",
        );
        let error = apply_byte_budget(vec![instructions], limit).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot fit loaded project instructions")
        );
    }
}

#[test]
fn byte_budget_keeps_tie_score_order() {
    let chunks = vec![
        ContextChunk::new("first", "11111").with_score(0.5),
        ContextChunk::new("second", "22222").with_score(0.5),
        ContextChunk::new("third", "33333").with_score(0.5),
    ];

    let (selected, estimate) = apply_byte_budget(chunks, 10).unwrap();
    assert_eq!(estimate, token_estimate(&selected));

    assert_eq!(
        selected
            .iter()
            .map(|chunk| chunk.source.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second"]
    );
}

#[test]
fn bounded_workspace_read_reads_only_limit() {
    let dir = tempfile::tempdir().expect("workspace");
    let path = dir.path().join("large.txt");
    std::fs::write(&path, "abcdef").expect("large file");

    let content = read_bounded_workspace_utf8_file(dir.path(), &path, 3, &|| Ok(()))
        .expect("bounded read")
        .expect("content");

    assert_eq!(content, "abc");
}

#[cfg(unix)]
#[test]
fn bounded_workspace_read_rejects_symlink_escape() {
    let dir = tempfile::tempdir().expect("workspace");
    let outside = tempfile::tempdir().expect("outside");
    let outside_file = outside.path().join("secret.txt");
    std::fs::write(&outside_file, "secret").expect("outside file");
    let link = dir.path().join("AGENTS.md");
    std::os::unix::fs::symlink(&outside_file, &link).expect("symlink");

    let content =
        read_bounded_workspace_utf8_file(dir.path(), &link, 100, &|| Ok(())).expect("bounded read");

    assert!(content.is_none());
}

#[test]
fn project_instruction_chunks_layer_root_to_cwd_and_use_override_first() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    let service = root.join("services");
    let cwd = service.join("payments");
    std::fs::create_dir_all(&cwd).expect("nested cwd");
    std::fs::write(root.join("AGENTS.md"), "root rules\n").expect("root agents");
    std::fs::write(service.join("AGENTS.md"), "service rules\n").expect("service agents");
    std::fs::write(cwd.join("AGENTS.md"), "base payment rules\n").expect("cwd agents");
    std::fs::write(cwd.join("AGENTS.override.md"), "override payment rules\n")
        .expect("cwd override");
    let config = config_or_default(Value::Null).unwrap();

    let chunks =
        project_instruction_chunks_from_root(&cwd, root, ProjectProfile::Repo(&config), &|| Ok(()))
            .expect("chunks");

    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk.path.as_deref())
            .collect::<Vec<_>>(),
        vec![
            Some(Path::new("AGENTS.md")),
            Some(Path::new("services/AGENTS.md")),
            Some(Path::new("services/payments/AGENTS.override.md")),
        ]
    );
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk.content.as_str())
            .collect::<Vec<_>>(),
        vec![
            "root rules\n",
            "service rules\n",
            "override payment rules\n",
        ]
    );
}

#[test]
fn project_instruction_chunks_skip_empty_override_for_fallback_file() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("AGENTS.override.md"), "").expect("empty override");
    std::fs::write(dir.path().join("AGENTS.md"), "fallback rules\n").expect("agents");
    let config = config_or_default(Value::Null).unwrap();

    let chunks = project_instruction_chunks_from_root(
        dir.path(),
        dir.path(),
        ProjectProfile::Repo(&config),
        &|| Ok(()),
    )
    .expect("chunks");

    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].path.as_deref(), Some(Path::new("AGENTS.md")));
    assert_eq!(chunks[0].content, "fallback rules\n");
}

#[test]
fn project_instruction_root_uses_git_root_when_available() {
    let dir = tempfile::tempdir().expect("workspace");
    let status = Command::new("git")
        .arg("init")
        .arg("-q")
        .current_dir(dir.path())
        .status();
    let Ok(status) = status else {
        return;
    };
    if !status.success() {
        return;
    }
    let cwd = dir.path().join("services/payments");
    std::fs::create_dir_all(&cwd).expect("nested cwd");

    let root = project_instruction_root(&cwd).expect("instruction root");

    assert_eq!(root, dir.path().canonicalize().expect("canonical root"));
}

#[test]
fn environment_chunk_reports_current_platform_and_sh() {
    let chunk = environment_chunk(Path::new("/ws"));

    assert_eq!(chunk.source, "repo_aware:environment");
    let content = &chunk.content;
    assert!(content.starts_with(ENVIRONMENT_CONTEXT_TAG), "{content}");
    assert!(content.contains("<cwd>/ws</cwd>"), "{content}");
    assert!(
        content.contains(&format!(
            "<operating_system>{}</operating_system>",
            std::env::consts::OS
        )),
        "{content}"
    );
    assert!(
        content.contains(&format!(
            "<architecture>{}</architecture>",
            std::env::consts::ARCH
        )),
        "{content}"
    );
    assert!(
        content.contains(&format!("<shell>{EXEC_SHELL}</shell>")),
        "{content}"
    );
}

#[test]
fn extract_search_queries_keeps_domain_lowercase_terms() {
    let queries = extract_search_queries("почему approval не работает где shell policy?");

    assert_eq!(queries, vec!["approval", "shell", "policy"]);
}

#[test]
fn extract_search_queries_skips_common_lowercase_stopwords() {
    let queries = extract_search_queries("what should this context workflow inspect");

    assert_eq!(queries, vec!["context", "workflow", "inspect"]);
}

#[test]
fn extract_search_queries_dedupes_case_insensitively() {
    let queries = extract_search_queries("Workflow workflow ToolSafety tool_safety");

    assert_eq!(queries, vec!["Workflow", "ToolSafety", "tool_safety"]);
}

#[test]
fn extract_search_queries_splits_filenames_before_selecting_terms() {
    assert_eq!(
        extract_search_queries("Cargo.toml lib.rs guide.md"),
        vec!["Cargo", "toml", "guide"]
    );
    assert_eq!(extract_search_queries(" lib.rs "), vec!["lib.rs"]);
}

#[test]
fn provider_enrichment_preserves_metadata_precedence_and_non_object_handling() {
    use proteus_contracts::{
        contracts::ExecutionAttribution,
        domain::{AgentTask, new_execution_id},
        process_module::{ContextBuilderModuleHost, ProcessModuleResult},
    };

    struct FixtureHost;
    impl ContextBuilderModuleHost for FixtureHost {
        fn context_provider_json(
            &self,
            provider_id: String,
            request: String,
        ) -> ProcessModuleResult<String> {
            let request: ProcessContextProviderInput = serde_json::from_str(&request).unwrap();
            assert_eq!(request.provider_id, provider_id);
            let object = json!({
                "provider": "provided",
                "reason": "from fixture",
                "query": "stale",
                "context_profile": "original",
                "nested": {"examples": ["Пример🙂", null, 17]}
            });
            let chunks = match provider_id.as_str() {
                "memory-fixture" => {
                    let query: MemoryQuery = serde_json::from_value(request.metadata).unwrap();
                    assert_eq!(query.limit, 11);
                    vec![
                        ContextChunk::new("memory:fact", "object").with_metadata(object),
                        ContextChunk::new("memory:preference", "array")
                            .with_metadata(json!([1, 2])),
                    ]
                }
                "search-fixture" => {
                    let query: SearchQuery = serde_json::from_value(request.metadata).unwrap();
                    assert_eq!(query.max_results, 3);
                    vec![
                        ContextChunk::new("rg", "matched line")
                            .with_path("src/fixture.rs".into())
                            .with_metadata(object),
                        ContextChunk::new("rg", "matched line")
                            .with_path("src/fixture.rs".into())
                            .with_metadata(json!({"should_be_deduped": true})),
                    ]
                }
                "external-fixture" => vec![
                    ContextChunk::new("other", "scalar").with_metadata(json!("text")),
                    ContextChunk::new("repo_aware:other", "external object").with_metadata(object),
                ],
                _ => panic!("unexpected fixture provider {provider_id}"),
            };
            Ok(serde_json::to_string(&chunks).unwrap())
        }
    }

    let config = json!({
        "providers": ["memory", "search", "external-fixture"],
        "memory_provider": "memory-fixture",
        "search_provider": "search-fixture",
        "memory_limit": 11,
        "max_search_results": 3,
    });
    let input = serde_json::to_string(&ContextBuilderModuleInput {
        task: AgentTask::new("needle", PathBuf::from("fixture")),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        config,
    })
    .unwrap();

    let codex: ContextBundle = serde_json::from_str(
        &ContextBuilder::Codex
            .build_json(input.clone(), &mut FixtureHost)
            .unwrap(),
    )
    .unwrap();
    let repo: ContextBundle = serde_json::from_str(
        &ContextBuilder::RepoAware
            .build_json(input, &mut FixtureHost)
            .unwrap(),
    )
    .unwrap();
    let expected = json!({
        "provider": "provided",
        "reason": "from fixture",
        "query": "stale",
        "context_profile": "codex_context",
        "nested": {"examples": ["Пример🙂", null, 17]}
    });
    assert_eq!(codex.chunks.len(), 5);
    assert_eq!(codex.chunks[0].metadata, expected);
    assert_eq!(
        codex.chunks[1].metadata,
        json!({"provider": "memory", "reason": "memory recall", "context_profile": "codex_context"})
    );
    assert_eq!(codex.chunks[2].metadata["query"], "needle");
    assert_eq!(codex.chunks[2].metadata["provider"], "provided");
    assert_eq!(codex.chunks[2].metadata["nested"], expected["nested"]);
    assert_eq!(
        codex.chunks[3].metadata,
        json!({"context_profile": "codex_context"})
    );
    assert_eq!(codex.chunks[4].source, "codex_context:other");
    assert_eq!(codex.chunks[4].metadata, expected);
    assert_eq!(repo.chunks.len(), 5);
    assert_eq!(repo.chunks[0].metadata["context_profile"], "original");
    assert_eq!(repo.chunks[2].metadata["query"], "needle");
    assert_eq!(repo.chunks[3].metadata, "text");
    assert_eq!(repo.chunks[4].metadata["context_profile"], "original");
}

#[test]
fn search_terms_keep_request_order_and_utf8_fallback() {
    use proteus_contracts::{
        contracts::ExecutionAttribution,
        domain::{AgentTask, new_execution_id},
        process_module::{ContextBuilderModuleHost, ProcessModuleResult},
    };

    #[derive(Default)]
    struct Capture(std::sync::Mutex<Vec<(String, ProcessContextProviderInput)>>);
    impl ContextBuilderModuleHost for Capture {
        fn context_provider_json(
            &self,
            provider: String,
            request: String,
        ) -> ProcessModuleResult<String> {
            self.0
                .lock()
                .unwrap()
                .push((provider, serde_json::from_str(&request).unwrap()));
            Ok("[]".to_owned())
        }
    }

    let utf8 = "🍀я".repeat(40);
    for (text, terms, limit) in [
        (
            "--Build-Index--,build-index! CI Cargo.toml?".to_owned(),
            vec!["Build-Index", "Cargo", "toml"],
            4,
        ),
        (format!("\u{2003}{utf8}🦀\t"), vec![utf8.as_str()], 10),
    ] {
        let input = ContextBuilderModuleInput {
            task: AgentTask::new(text, "fixture-root".into()),
            config: json!({}),
            attribution: ExecutionAttribution::detached(new_execution_id()),
        };
        let mut host = Capture::default();
        assert!(
            search_chunks(&input.task, &mut host, Some("inert-search"), 10)
                .unwrap()
                .is_empty()
        );
        let calls = host.0.into_inner().unwrap();
        assert_eq!(calls.len(), terms.len());
        for ((provider, call), term) in calls.into_iter().zip(terms) {
            assert_eq!(provider, "inert-search");
            assert_eq!(call.provider_id, "inert-search");
            assert_eq!(
                serde_json::to_value(call.task).unwrap(),
                serde_json::to_value(&input.task).unwrap()
            );
            assert_eq!(
                call.metadata.to_string(),
                serde_json::to_value(
                    SearchQuery::new(term, input.task.cwd.clone(), limit)
                        .with_use_case("repo_aware_context"),
                )
                .unwrap()
                .to_string()
            );
        }
    }
}
std::thread_local! {
    static COUNT_EXACT_ALLOCATIONS: std::cell::Cell<(usize, usize)> = const {
        std::cell::Cell::new((0, 0))
    };
}

#[test]
fn unfit_context_payloads_are_released_before_the_next_provider() {
    use proteus_contracts::process_module::{ContextBuilderModuleHost, ProcessModuleResult};
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    struct ProbeAlloc;
    static TRACKED: AtomicUsize = AtomicUsize::new(0);
    #[global_allocator]
    static ALLOCATOR: ProbeAlloc = ProbeAlloc;

    // Track only the fixture string's own allocation, not process or suite heap.
    unsafe impl GlobalAlloc for ProbeAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = COUNT_EXACT_ALLOCATIONS.try_with(|tracked| {
                let (size, count) = tracked.get();
                if size == layout.size() {
                    tracked.set((size, count + 1));
                }
            });
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let _ = TRACKED.compare_exchange(ptr as usize, 0, Relaxed, Relaxed);
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let new = unsafe { System.realloc(ptr, layout, size) };
            if !new.is_null() {
                let _ = TRACKED.compare_exchange(ptr as usize, new as usize, Relaxed, Relaxed);
            }
            new
        }
    }

    const LARGE: usize = 4 * 1024 * 1024;
    struct FixtureHost {
        calls: AtomicUsize,
        live_bytes: AtomicUsize,
        overflow_rules: bool,
    }
    impl ContextBuilderModuleHost for FixtureHost {
        fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
            unreachable!("uses the typed callback")
        }
        fn context_provider_chunks(
            &self,
            req: ProcessContextProviderInput,
        ) -> ProcessModuleResult<Vec<ContextChunk>> {
            match (self.calls.fetch_add(1, Relaxed), req.provider_id.as_str()) {
                (0, "first") => {
                    let content = "x".repeat(LARGE);
                    TRACKED.store(content.as_ptr() as usize, Relaxed);
                    let mut impossible = ContextChunk::new("huge", content).with_score(1.0);
                    if self.overflow_rules {
                        impossible =
                            impossible.with_metadata(json!({"provider":"project_instructions"}));
                    }
                    Ok(vec![
                        impossible,
                        ContextChunk::new("first-small", "ab").with_score(0.5),
                    ])
                }
                (1, "next") => {
                    self.live_bytes
                        .store(if TRACKED.load(Relaxed) == 0 { 0 } else { LARGE }, Relaxed);
                    Ok(vec![
                        ContextChunk::new("next-ranked", "é").with_score(0.9),
                        ContextChunk::new("rules", "123")
                            .with_metadata(json!({"provider":"project_instructions"})),
                        ContextChunk::new("empty", ""),
                    ])
                }
                _ => panic!("provider order changed"),
            }
        }
    }

    for (builder, expected_profile) in [
        (ContextBuilder::RepoAware, None),
        (ContextBuilder::Codex, Some("codex_context")),
    ] {
        for overflow_rules in [false, true] {
            let mut host = FixtureHost {
                calls: AtomicUsize::new(0),
                live_bytes: AtomicUsize::new(0),
                overflow_rules,
            };
            let input = ContextBuilderModuleInput {
                task: AgentTask::new("inspect", ".".into()),
                config: json!({"providers":["first","next"],"max_context_bytes":5}),
                attribution: proteus_contracts::contracts::ExecutionAttribution::detached(
                    proteus_contracts::domain::new_execution_id(),
                ),
            };
            let result = builder.build_json(serde_json::to_string(&input).unwrap(), &mut host);
            assert_eq!(host.calls.load(Relaxed), 2);
            assert_eq!(
                TRACKED.load(Relaxed),
                0,
                "must release payload at completion"
            );
            if overflow_rules {
                assert_eq!(host.live_bytes.load(Relaxed), LARGE);
                assert!(result.unwrap_err().message.contains(
                    "max_context_bytes (5) cannot fit loaded project instructions (4194304 bytes)",
                ));
            } else {
                let bundle: Value = serde_json::from_str(&result.unwrap()).unwrap();
                let chunks = bundle["chunks"].as_array().unwrap();
                assert_eq!(chunks.len(), 3);
                assert_eq!(chunks[0]["source"], "next-ranked");
                assert_eq!(chunks[1]["source"], "rules");
                assert_eq!(chunks[2]["source"], "empty");
                assert_eq!(
                    chunks[0]["metadata"]["context_profile"].as_str(),
                    expected_profile
                );
                assert_eq!(bundle["token_estimate"], 3);
                let bytes = host.live_bytes.load(Relaxed);
                println!("between providers, still-live unfit content: {bytes} bytes");
                assert_eq!(bytes, 0, "previous provider's oversized payload still live");
            }
        }
    }
}

#[test]
fn wide_workspace_tree_uses_bounded_skip_lookup_with_exact_basename_and_path_rules() {
    struct NoContextHost;
    impl proteus_contracts::process_module::ContextBuilderModuleHost for NoContextHost {
        fn context_provider_json(
            &self,
            _: String,
            _: String,
        ) -> Result<String, ProcessModuleError> {
            unreachable!("only local tree is enabled")
        }
    }
    use proteus_contracts::{contracts::ExecutionAttribution, domain::new_execution_id};
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::create_dir(root.join("src")).unwrap();
    for name in [
        "src/hidden.rs",
        "src/keep.rs",
        "hidden.rs",
        "omit-anywhere.rs",
        "src/omit-anywhere.rs",
    ] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut expected = vec!["hidden.rs".to_owned()];
    for index in 0..512 {
        let name = format!("item-{index:04}.rs");
        std::fs::write(root.join(&name), "").unwrap();
        expected.push(name);
    }
    expected.extend(["src/".to_owned(), "src/keep.rs".to_owned()]);
    let mut skips: Vec<_> = (0..1024).map(|i| format!("absent-{i:04}")).collect();
    skips.extend(["src/hidden.rs".to_owned(), "omit-anywhere.rs".to_owned()]);
    for builder in [ContextBuilder::RepoAware, ContextBuilder::Codex] {
        let input = serde_json::to_string(&ContextBuilderModuleInput {
            task: AgentTask::new("inspect tree", root.into()),
            config: json!({
                "providers": ["repo_tree"],
                "repo_tree_max_entries": 1024,
                "repo_tree_skip_entries": skips
            }),
            attribution: ExecutionAttribution::detached(new_execution_id()),
        })
        .unwrap();
        workspace_files::TREE_SKIP_PROBES.with(|count| count.set(0));
        let output = builder.build_json(input, &mut NoContextHost).unwrap();
        let output: Value = serde_json::from_str(&output).unwrap();
        let tree = output["chunks"][0]["content"].as_str().unwrap();
        assert!(tree.lines().eq(expected.iter().map(String::as_str)));
        workspace_files::TREE_SKIP_PROBES.with(|count| assert_eq!(count.get(), 520));
    }
}

#[test]
fn memory_provider_allocates_query_text_once_with_its_exact_wire_shape() {
    use proteus_contracts::process_module::{ContextBuilderModuleHost, ProcessModuleResult};

    const SIZE: usize = 1024 * 1024 + 357;
    struct MemoryHost;
    impl ContextBuilderModuleHost for MemoryHost {
        fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
            unreachable!("typed callback")
        }
        fn context_provider_chunks(
            &self,
            request: ProcessContextProviderInput,
        ) -> ProcessModuleResult<Vec<ContextChunk>> {
            assert_eq!(request.provider_id, "memory-provider");
            assert_eq!(request.task.text.len(), SIZE);
            assert!(request.metadata["text"].as_str() == Some(&request.task.text));
            assert_eq!(request.metadata["limit"], 5);
            assert_eq!(request.metadata.as_object().unwrap().len(), 2);
            let query: proteus_contracts::domain::MemoryQuery =
                serde_json::from_value(request.metadata).unwrap();
            assert!(query.text == request.task.text);
            assert_eq!(query.limit, 5);
            Ok(Vec::new())
        }
    }

    let task = AgentTask::new("x".repeat(SIZE), ".".into());
    COUNT_EXACT_ALLOCATIONS.with(|count| count.set((SIZE, 0)));
    let result = recall_memory(&task, &mut MemoryHost, Some("memory-provider"), 5);
    let (_, allocations) = COUNT_EXACT_ALLOCATIONS.with(|count| count.replace((0, 0)));
    assert!(result.unwrap().is_empty());
    assert_eq!(allocations, 2);
}

#[test]
fn workspace_search_provider_does_not_copy_the_whole_query_twice() {
    use proteus_contracts::process_module::{ContextBuilderModuleHost, ProcessModuleResult};
    const SIZE: usize = 2 * 1024 * 1024 + 349;
    struct SearchHost(Option<usize>);
    impl ContextBuilderModuleHost for SearchHost {
        fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
            unreachable!("typed callback")
        }
        fn context_provider_chunks(
            &self,
            request: ProcessContextProviderInput,
        ) -> ProcessModuleResult<Vec<ContextChunk>> {
            assert_eq!(request.provider_id, "search-fixture");
            if let Some(original) = self.0 {
                assert_eq!(request.task.text.as_ptr() as usize, original);
            }
            assert_eq!(request.metadata.as_object().unwrap().len(), 6);
            let query: SearchQuery = serde_json::from_value(request.metadata).unwrap();
            assert_eq!(query.text.len(), SIZE);
            assert!(query.text == request.task.text);
            assert_eq!(query.max_results, 11);
            assert_eq!(query.cwd, request.task.cwd);
            assert_eq!(query.use_case.as_deref(), Some("simple_context"));
            assert!(query.starts_with.is_empty() && query.ends_with.is_empty());
            Ok(Vec::new())
        }
    }

    let task = AgentTask::new("a".repeat(SIZE), ".".into());
    COUNT_EXACT_ALLOCATIONS.with(|count| count.set((SIZE, 0)));
    let result = search_best_effort(
        std::borrow::Cow::Borrowed(&task),
        &mut SearchHost(None),
        "search-fixture",
        Some(&task.text),
        11,
        "simple_context",
    );
    let (_, allocations) = COUNT_EXACT_ALLOCATIONS.with(|count| count.replace((0, 0)));
    assert!(result.unwrap().is_empty());
    assert_eq!(allocations, 2);

    let original = task.text.as_ptr() as usize;
    let result = search_best_effort(
        std::borrow::Cow::Owned(task),
        &mut SearchHost(Some(original)),
        "search-fixture",
        None,
        11,
        "simple_context",
    );
    assert!(result.unwrap().is_empty());
}

#[test]
fn builder_admits_late_small_context_after_a_tight_ranked_prefix() {
    use proteus_contracts::{
        contracts::ExecutionAttribution,
        domain::new_execution_id,
        process_module::{ContextBuilderModuleHost, ProcessModuleResult},
    };

    struct WideProvider;
    impl ContextBuilderModuleHost for WideProvider {
        fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
            unreachable!("context pack uses the typed provider callback");
        }

        fn context_provider_chunks(
            &self,
            request: ProcessContextProviderInput,
        ) -> ProcessModuleResult<Vec<ContextChunk>> {
            assert_eq!(request.provider_id, "wide-fixture");
            let mut chunks = vec![
                ContextChunk::new("rules", "project")
                    .with_metadata(json!({"provider":"project_instructions"})),
            ];
            chunks.extend((0..4096).map(|i| {
                if i == 233 {
                    ContextChunk::new("best", "b".repeat(70)).with_score(5000.0)
                } else {
                    ContextChunk::new("candidate", "a".repeat(40 + i % 39))
                        .with_score(((i * 293) % 4096) as f32)
                }
            }));
            chunks.push(ContextChunk::new("late", "c".repeat(18)).with_score(-1.0));
            chunks.push(ContextChunk::new("empty", "").with_score(-2.0));
            Ok(chunks)
        }
    }

    for builder in [ContextBuilder::RepoAware, ContextBuilder::Codex] {
        let input = ContextBuilderModuleInput {
            task: AgentTask::new("inspect wide fixture", ".".into()),
            config: json!({"providers":["wide-fixture"],"max_context_bytes":97}),
            attribution: ExecutionAttribution::detached(new_execution_id()),
        };
        let wire = builder
            .build_json(serde_json::to_string(&input).unwrap(), &mut WideProvider)
            .unwrap();
        let bundle: ContextBundle = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            bundle
                .chunks
                .iter()
                .map(|c| c.source.as_str())
                .collect::<Vec<_>>(),
            ["rules", "best", "late", "empty"],
        );
        assert_eq!(bundle.token_estimate, Some(26));
    }
}
