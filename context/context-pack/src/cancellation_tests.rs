use super::*;
use proteus_contracts::{
    contracts::ExecutionAttribution,
    domain::new_execution_id,
    process_module::{ContextBuilderModuleHost, ModuleInvocation, ProcessModuleResult},
};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Instant,
};

#[derive(Default)]
struct Host {
    stopped: AtomicBool,
    stop_on: Option<&'static str>,
    fail_on: Option<&'static str>,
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
