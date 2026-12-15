//! Terminal summary failures keep the completed tool/history; no fake summary.
use std::cell::Cell;

use super::*;
use proteus_contracts::{contracts::CancellationToken, model_standard::ModelFailureKind};

#[derive(Clone, Copy, Debug)]
enum Failure {
    RetryExhausted,
    MinimalPrompt,
    Cancel,
}

async fn serve_failure(
    listener: TcpListener,
    failure: Failure,
    cancel: CancellationToken,
) -> Vec<Value> {
    let (mut socket, _) = listener.accept().await.unwrap();
    let _ = read_json_request(&mut socket).await;
    let FixtureReply::Json(first) = scripted_replies(false).remove(0) else {
        unreachable!()
    };
    reply(&mut socket, 200, first).await;
    let mut summaries = Vec::new();
    loop {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let request = read_json_request(&mut socket).await;
        let minimal = request["input"].as_array().unwrap().len() == 1;
        assert_eq!(
            text_at(request["input"].as_array().unwrap().last().unwrap()),
            COMPACTION_PROMPT
        );
        summaries.push(request);
        assert!(summaries.len() < 16, "context trimming must terminate");
        if matches!(failure, Failure::Cancel) {
            cancel.cancel();
            let mut byte = [0; 1];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(3), socket.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
            break;
        }
        let overflow = matches!(failure, Failure::MinimalPrompt);
        reply(
            &mut socket,
            if overflow { 400 } else { 500 },
            json!({"error": {
                "code": if overflow {"context_length_exceeded"} else {"server_error"},
                "message": "fixture summary exhausted"
            }}),
        )
        .await;
        if (overflow && minimal) || (!overflow && summaries.len() == 2) {
            break;
        }
    }
    summaries
}

async fn reply(socket: &mut TcpStream, status: u16, body: Value) {
    let body = body.to_string();
    socket.write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

struct FixtureTask(tokio::task::JoinHandle<Vec<Value>>);

impl Drop for FixtureTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn check(failure: Failure, workflow: &str) {
    let stage = Cell::new("fixture setup");
    // The turn's existing deadline does not cover worker setup, the local
    // HTTP server's first request, or opening the completed session again.
    tokio::time::timeout(
        Duration::from_secs(45),
        check_inner(failure, workflow, &stage),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "recovery {failure:?} ({workflow}) timed out during {}",
            stage.get()
        )
    });
}

async fn check_inner(failure: Failure, workflow: &str, stage: &Cell<&'static str>) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("probe.txt"),
        "known tool result\n".repeat(1000),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config(&format!("http://{}", listener.local_addr().unwrap()));
    config
        .module_config
        .get_mut("hook")
        .unwrap()
        .get_mut("codex_compact")
        .unwrap()["stream_max_retries"] = json!(1);
    config
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("openai")
        .unwrap()["request_max_retries"] = json!(0);
    config.modules.workflow = Some(workflow.into());
    let mut component = serde_json::to_value(config.components.get("fixture").unwrap()).unwrap();
    component["exports"]["workflow"] = json!({workflow: {}});
    config
        .components
        .insert("fixture".into(), serde_json::from_value(component).unwrap());
    let config_path = root.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let cancel = CancellationToken::new();
    let mut server = FixtureTask(tokio::spawn(serve_failure(
        listener,
        failure,
        cancel.clone(),
    )));
    stage.set("runtime startup");
    let runtime = AgentRuntime::builder(config.clone(), root.path().to_owned())
        .with_config_path(Some(&config_path))
        .build_async()
        .await
        .unwrap();
    stage.set("active turn");
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        runtime.run_with_cancellation(USER_TASK.into(), cancel),
    )
    .await
    .unwrap_or_else(|_| panic!("recovery {failure:?} ({workflow}): active turn timed out"));
    let err = result.expect_err("fixture summary failure");
    stage.set("loopback fixture completion");
    let requests = tokio::time::timeout(Duration::from_secs(5), &mut server.0)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "recovery {failure:?} ({workflow}): loopback fixture did not finish after {err:#}"
            )
        })
        .unwrap();
    match failure {
        Failure::RetryExhausted => {
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0], requests[1]);
        }
        Failure::MinimalPrompt => {
            assert!(requests.len() > 1);
            assert!(
                requests
                    .windows(2)
                    .all(|pair| pair[1]["input"].as_array().unwrap().len()
                        < pair[0]["input"].as_array().unwrap().len())
            );
            assert_eq!(
                requests.last().unwrap()["input"].as_array().unwrap().len(),
                1
            );
        }
        Failure::Cancel => assert_eq!(requests.len(), 1),
    }
    stage.set("journal projection");
    let session = runtime.session_dir().unwrap().to_owned();
    let projection = crate::session_storage::open(session.clone())
        .unwrap()
        .load_projection()
        .unwrap();
    assert_eq!(projection.history, runtime.history().await.unwrap());
    assert!(projection.history.iter().any(|message| message.parts.iter().any(|part|
        matches!(&part.payload, ContentPart::ToolResult { result } if result.call_id == "call_read" && result.ok))));
    assert!(!projection.records.iter().any(|record| matches!(&record.entry,
        JournalEntry::HistoryMutated(mutation) if mutation.compaction.as_ref().is_some_and(|report| report.changed))));
    let status = if matches!(failure, Failure::Cancel) {
        TurnSettlementStatus::Canceled
    } else {
        TurnSettlementStatus::Error
    };
    let turn_id = projection
        .records
        .iter()
        .find_map(|record| match &record.entry {
            JournalEntry::TurnOpened(_) => record.turn_id,
            _ => None,
        })
        .expect("original turn");
    if !matches!(failure, Failure::Cancel) {
        let mut origins = vec![ModelCallOrigin::Direct];
        origins.resize(requests.len() + 1, ModelCallOrigin::Auxiliary);
        let (tools, settled) =
            check_recorded_exchanges(&projection.records, turn_id, &origins, requests.len());
        let [tool] = tools.as_slice() else {
            panic!("summary failure must not repeat the completed tool: {tools:?}");
        };
        assert_eq!(tool.call_id, "call_read");
        assert!(tool.ok);
        assert!(tool.output.contains("known tool result"));
        assert_eq!(settled.status, status);
        assert!(settled.output.is_none());
        assert_eq!(settled.error.as_deref(), Some(format!("{err:#}").as_str()));
    } else {
        assert!(projection.records.iter().any(|record| matches!(&record.entry,
            JournalEntry::TurnSettled(settled) if record.turn_id == Some(turn_id) && settled.status == status)));
    }
    if !matches!(failure, Failure::Cancel) {
        let kind = if matches!(failure, Failure::MinimalPrompt) {
            ModelFailureKind::ContextWindowExceeded
        } else {
            ModelFailureKind::Retryable {
                retry_delay_ms: None,
            }
        };
        assert!(projection.records.iter().any(|record| matches!(&record.entry,
            JournalEntry::ModelResponseRecorded(outcome) if matches!(&outcome.outcome, ModelResponseOutcome::Error { failure } if failure.kind == kind))));
    }
    stage.set("runtime shutdown");
    drop(runtime);
    let journal = session.join(proteus_core::core::JOURNAL_FILE);
    let journal_before_resume = std::fs::read(&journal).unwrap();
    stage.set("cold session launch");
    let cold = proteus_core::app_server::AgentAppServer::launch_resumed(
        config.clone(),
        root.path().to_owned(),
        Some(&config_path),
        session.clone(),
    )
    .await
    .unwrap();
    stage.set("cold transcript");
    assert!(cold.transcript().await.unwrap().iter().any(|item| {
        item.tool
            .as_ref()
            .is_some_and(|tool| tool.call_id == "call_read" && tool.status == "done")
    }));
    stage.set("cold session shutdown");
    drop(cold);
    assert_eq!(std::fs::read(journal).unwrap(), journal_before_resume);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_summary_retries_preserve_completed_tool_and_cold_history() {
    for workflow in [
        "coding.codex_loop",
        "coding.single_loop",
        "coding.plan_execute_review",
    ] {
        check(Failure::RetryExhausted, workflow).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_only_overflow_is_terminal_and_preserves_completed_tool() {
    for workflow in [
        "coding.codex_loop",
        "coding.single_loop",
        "coding.plan_execute_review",
    ] {
        check(Failure::MinimalPrompt, workflow).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_summary_closes_connection_and_preserves_completed_tool() {
    for workflow in [
        "coding.codex_loop",
        "coding.single_loop",
        "coding.plan_execute_review",
    ] {
        check(Failure::Cancel, workflow).await;
    }
}
