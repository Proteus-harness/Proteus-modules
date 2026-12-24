use super::*;
use proteus_contracts::{
    contracts::ExecutionAttribution,
    domain::new_execution_id,
    process_module::{ContextBuilderModuleHost, ModuleInvocation, ProcessModuleResult},
};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};

#[derive(Default)]
struct Host {
    stopped: AtomicBool,
    stop_on: Option<&'static str>,
    fail_on: Option<&'static str>,
    cancel_at_poll: Option<usize>,
    stop_after_search_candidates: Option<usize>,
    stop_after_workspace_bytes: bool,
    search_fixture_hits: Option<(usize, usize)>,
    polls: AtomicUsize,
    calls: Mutex<Vec<String>>,
}

impl ModuleInvocation for Host {
    fn id(&self) -> &str {
        "context-fixture"
    }

    fn deadline(&self) -> Option<Instant> {
        None
    }

    fn is_cancelled(&self) -> bool {
        self.stopped.load(Relaxed)
            || (self.stop_after_workspace_bytes
                && workspace_files::WORKSPACE_READ_BYTES.with(|bytes| bytes.get() > 0))
            || self.stop_after_search_candidates.is_some_and(|limit| {
                retrieval::SEARCH_CANDIDATES_VISITED.with(|count| count.get() >= limit)
            })
            || self
                .cancel_at_poll
                .is_some_and(|stop_at| self.polls.fetch_add(1, Relaxed) + 1 >= stop_at)
    }
}

impl ContextBuilderModuleHost for Host {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        Some(self)
    }

    fn context_provider_json(&self, _: String, _: String) -> ProcessModuleResult<String> {
        unreachable!("fixture uses typed provider callbacks")
    }

    fn context_provider_chunks(
        &self,
        request: ProcessContextProviderInput,
    ) -> ProcessModuleResult<Vec<ContextChunk>> {
        self.calls.lock().unwrap().push(request.provider_id.clone());
        if self.stop_on == Some(request.provider_id.as_str()) {
            self.stopped.store(true, Relaxed);
        }
        if self.fail_on == Some(request.provider_id.as_str()) {
            return Err(ProcessModuleError::new(
                "workspace search fixture unavailable",
            ));
        }
        if request.provider_id == "search_fixture"
            && let Some((count, size)) = self.search_fixture_hits
        {
            return Ok((0..count)
                .map(|_| ContextChunk::new("search_fixture", "z".repeat(size)))
                .collect());
        }
        Ok(vec![ContextChunk::new(
            request.provider_id,
            "ordinary context",
        )])
    }
}

fn input(config: Value) -> String {
    serde_json::to_string(&ContextBuilderModuleInput {
        task: AgentTask::new(
            "Explain WorkspaceIndex RuntimeLookup ContextBuilder",
            ".".into(),
        ),
        config,
        attribution: ExecutionAttribution::detached(new_execution_id()),
    })
    .unwrap()
}

fn ordered_input() -> String {
    input(json!({
        "providers":["search","workspace_notes"],"search_provider":"search_fixture","max_search_results":8
    }))
}

#[test]
fn canceled_context_stops_after_first_search_in_both_ordered_builders() {
    for builder in [ContextBuilder::RepoAware, ContextBuilder::Codex] {
        for fail_on in [None, Some("search_fixture")] {
            let mut host = Host {
                stop_on: Some("search_fixture"),
                fail_on,
                ..Host::default()
            };
            let result = builder.build_json(ordered_input(), &mut host);
            let calls = host.calls.into_inner().unwrap();
            println!("after Stop: {} provider callbacks", calls.len());
            assert_eq!(calls, ["search_fixture"]);
            assert_eq!(result.unwrap_err().message, "context build was canceled");
        }
    }
}

#[test]
fn canceled_simple_context_never_starts_search_after_memory_callback() {
    let mut host = Host {
        stop_on: Some("remembered_notes"),
        ..Host::default()
    };
    let result = ContextBuilder::Simple.build_json(
        input(json!({
            "memory_provider":"remembered_notes",
            "search_provider":"search_fixture",
            "max_search_results":4
        })),
        &mut host,
    );
    assert_eq!(host.calls.into_inner().unwrap(), ["remembered_notes"]);
    assert_eq!(result.unwrap_err().message, "context build was canceled");
}

#[test]
fn ordinary_search_error_still_reports_skip_and_collects_later_context() {
    for builder in [ContextBuilder::RepoAware, ContextBuilder::Codex] {
        let mut host = Host {
            fail_on: Some("search_fixture"),
            ..Host::default()
        };
        let result: Value =
            serde_json::from_str(&builder.build_json(ordered_input(), &mut host).unwrap()).unwrap();
        let chunks = result["chunks"].as_array().unwrap();
        assert!(chunks.iter().any(|chunk| {
            chunk["content"]
                .as_str()
                .unwrap()
                .contains("Workspace search was skipped: workspace search fixture unavailable")
        }));
        assert!(
            chunks
                .iter()
                .any(|chunk| chunk["source"] == "workspace_notes")
        );
        let calls = host.calls.into_inner().unwrap();
        assert_eq!(calls.len(), 5);
        assert_eq!(calls.last().unwrap(), "workspace_notes");
    }
}

#[test]
fn stop_interrupts_wide_workspace_tree_even_with_only_two_output_rows() {
    let root = tempfile::tempdir().unwrap();
    for index in 0..512 {
        std::fs::write(root.path().join(format!("file-{index:04}")), b"").unwrap();
    }
    let input = serde_json::to_string(&ContextBuilderModuleInput {
        task: AgentTask::new("Inspect this workspace", root.path().into()),
        config: json!({"providers": ["repo_tree"], "repo_tree_max_entries": 2}),
        attribution: ExecutionAttribution::detached(new_execution_id()),
    })
    .unwrap();
    for builder in [ContextBuilder::RepoAware, ContextBuilder::Codex] {
        let mut stopped = Host {
            cancel_at_poll: Some(4),
            ..Host::default()
        };
        let error = builder.build_json(input.clone(), &mut stopped).unwrap_err();
        assert_eq!(error.message, "context build was canceled");
        assert_eq!(stopped.polls.load(Relaxed), 4);

        let response = builder
            .build_json(input.clone(), &mut Host::default())
            .unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["chunks"][0]["content"], "file-0000\nfile-0001");
    }
}

#[test]
fn stop_between_git_diff_probes_does_not_publish_a_partial_context() {
    let root = tempfile::tempdir().unwrap();
    let run = |arguments: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(root.path())
                .status()
                .unwrap()
                .success()
        );
    };
    run(&["init", "--quiet"]);
    std::fs::write(root.path().join("fixture.txt"), b"phase one\n").unwrap();
    run(&["add", "--", "fixture.txt"]);
    std::fs::write(root.path().join("fixture.txt"), b"phase two\n").unwrap();
    let input = serde_json::to_string(&ContextBuilderModuleInput {
        task: AgentTask::new("Inspect this workspace", root.path().into()),
        config: json!({"providers": ["git_diff"]}),
        attribution: ExecutionAttribution::detached(new_execution_id()),
    })
    .unwrap();

    let mut stopped = Host {
        cancel_at_poll: Some(4),
        ..Host::default()
    };
    let error = ContextBuilder::Codex
        .build_json(input.clone(), &mut stopped)
        .unwrap_err();
    assert_eq!(error.message, "context build was canceled");
    assert_eq!(stopped.polls.load(Relaxed), 4);

    let response = ContextBuilder::Codex
        .build_json(input, &mut Host::default())
        .unwrap();
    let value: Value = serde_json::from_str(&response).unwrap();
    let content = value["chunks"][0]["content"].as_str().unwrap();
    for heading in [
        "Unstaged diff stat:",
        "Unstaged diff:",
        "Staged diff stat:",
        "Staged diff:",
    ] {
        assert!(content.contains(heading), "{heading}");
    }
    assert!(content.contains("+phase one"));
    assert!(content.contains("+phase two"));
}

#[test]
fn canceled_ordered_context_stops_during_duplicate_search_hits() {
    for builder in [ContextBuilder::RepoAware, ContextBuilder::Codex] {
        for (count, size, max_candidates) in [(512, 1, 128), (32, 256 * 1024, 2)] {
            retrieval::SEARCH_CANDIDATES_VISITED.with(|visited| visited.set(0));
            let mut host = Host {
                search_fixture_hits: Some((count, size)),
                stop_after_search_candidates: Some(1),
                ..Host::default()
            };
            let result = builder.build_json(
                input(json!({
                    "providers": ["search", "workspace_notes"],
                    "search_provider": "search_fixture",
                    "max_search_results": 2048
                })),
                &mut host,
            );
            assert_eq!(
                result.err().expect("Stop during search").message,
                "context build was canceled"
            );
            assert_eq!(host.calls.into_inner().unwrap(), ["search_fixture"]);
            retrieval::SEARCH_CANDIDATES_VISITED.with(|visited| {
                assert_eq!(visited.get(), max_candidates);
            });
        }
    }
}

#[test]
fn canceled_context_does_not_finish_reading_large_workspace_documents() {
    use workspace_files::WORKSPACE_READ_BYTES;
    let root = tempfile::tempdir().unwrap();
    let rules = "project rule. ".repeat(49_152);
    for name in ["AGENTS.md", "Cargo.toml"] {
        std::fs::write(root.path().join(name), &rules).unwrap();
    }
    for builder in [ContextBuilder::RepoAware, ContextBuilder::Codex] {
        for provider in ["project_instructions", "manifest"] {
            let mut config = json!({
                "providers": [provider, "workspace_notes"],
                "max_bytes_per_file": 1024 * 1024,
                "manifest_files": ["Cargo.toml"]
            });
            if matches!(builder, ContextBuilder::Codex) {
                config["project_doc_max_bytes"] = json!(1024 * 1024);
            }
            let request = serde_json::to_string(&ContextBuilderModuleInput {
                task: AgentTask::new("read the project", root.path().into()),
                config,
                attribution: ExecutionAttribution::detached(new_execution_id()),
            })
            .unwrap();
            let mut host = Host {
                stop_after_workspace_bytes: true,
                ..Host::default()
            };
            WORKSPACE_READ_BYTES.with(|bytes| bytes.set(0));
            let result = builder.build_json(request, &mut host);
            assert_eq!(
                result.err().expect("canceled build").message,
                "context build was canceled"
            );
            assert!(host.calls.into_inner().unwrap().is_empty());
            WORKSPACE_READ_BYTES.with(|bytes| assert_eq!(bytes.get(), 64 * 1024));
        }
    }
}
