//! Exercise the actual serialized HTTP bodies without contacting a provider.
use super::{codex_catalog_tests::remote_model, codex_tests::auth_file, *};
use crate::adapters::test_http;
use futures_util::StreamExt;
use std::time::Duration;

fn request(model: &str, effort: &str) -> CanonicalModelRequest {
    let mut request = CanonicalModelRequest::new(
        ModelRef::new("subscription", model),
        vec![
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::Reasoning {
                    text: "prior summary".into(),
                    signature: Some("opaque+/=".into()),
                }],
            ),
            CanonicalMessage::text(MessageRole::User, "next"),
        ],
    );
    request.reasoning.effort = Some(effort.to_owned());
    request.reasoning.summary = true;
    request
}

fn complete() -> (u16, &'static str, String) {
    test_http::sse(json!({"status":"completed","output":[]}))
}

async fn run(client: &OpenAiResponsesClient, request: CanonicalModelRequest, stream: bool) {
    let mut events = client.stream_with_mode(request, stream).await.unwrap();
    let mut completed = false;
    while let Some(event) = events.next().await {
        if matches!(event.unwrap(), ModelStreamEvent::Response { .. }) {
            completed = true;
        }
    }
    assert!(completed);
}

fn body(request: &test_http::Request) -> Value {
    assert_eq!(request.target, "POST /responses HTTP/1.1");
    serde_json::from_str(&request.body).unwrap()
}

fn catalog(models: Vec<Value>) -> (u16, &'static str, String) {
    (
        200,
        "application/json",
        json!({"models": models}).to_string(),
    )
}

#[tokio::test]
async fn persistent_keeps_the_selection_and_adds_subscription_hint_on_the_wire() {
    let root = tempfile::tempdir().unwrap();
    let (url, server) = test_http::server(vec![complete(), complete(), complete()]).await;
    let client = OpenAiResponsesClient::from_codex_config(json!({
        "auth_file":auth_file(root.path()), "base_url":url
    }))
    .unwrap();
    let request = request("a", "persistent");
    // Replay the canonical representation independently for both delivery modes.
    let canonical = serde_json::to_vec(&request).unwrap();
    for stream in [true, false] {
        let replay: CanonicalModelRequest = serde_json::from_slice(&canonical).unwrap();
        assert_eq!(replay.reasoning.effort.as_deref(), Some("persistent"));
        run(&client, replay, stream).await;
    }
    let mut summary_only = request.clone();
    summary_only.reasoning.effort = None;
    run(&client, summary_only, true).await;
    let requests = server.await.unwrap();
    let expected = client.request_body(&request, true).unwrap();
    assert_eq!(request.reasoning.effort.as_deref(), Some("persistent"));
    assert_eq!(expected["reasoning"]["effort"], "disabled");
    assert_eq!(expected["input"][0]["role"], "developer");
    assert!(
        expected["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("<persistent_mode>")
    );
    assert_eq!(expected["input"][1]["encrypted_content"], "opaque+/=");
    assert_eq!(expected["reasoning"]["summary"], "auto");
    assert_eq!(expected["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body(&requests[0]), expected);
    assert_eq!(body(&requests[1]), expected);
    assert_eq!(body(&requests[2])["reasoning"], json!({"summary":"auto"}));
    let codex = client.subscription();
    assert!(codex.catalog.lock().await.is_none());
}

#[tokio::test]
async fn ultra_uses_supported_preferences_then_max_then_last_non_ultra_or_medium() {
    let cases: &[(&str, &[&str], Option<&str>, &str)] = &[
        ("preferred", &["high", "max", "ultra"], Some("high"), "high"),
        ("max", &["max", "high", "ultra"], None, "max"),
        (
            "recursive",
            &["high", "xhigh", "ultra"],
            Some("ultra"),
            "xhigh",
        ),
        (
            "unsupported",
            &["high", "xhigh", "ultra"],
            Some("low"),
            "xhigh",
        ),
        ("custom", &["future", "max"], Some("future"), "future"),
        ("last", &["xhigh", "low", "ultra"], None, "low"),
        (
            "alias",
            &["high", "persistent", "ultra"],
            Some("persistent"),
            "high",
        ),
        ("alone", &["ultra"], None, "medium"),
        ("empty", &[], None, "medium"),
    ];
    let models = cases
        .iter()
        .map(|(id, levels, preferred, _)| {
            let mut model = remote_model(id, 1, false, levels);
            model["multi_agent_reasoning_effort"] = json!(preferred);
            if *id == "preferred" {
                model["default_reasoning_level"] = json!("ultra");
            }
            model
        })
        .collect();
    let root = tempfile::tempdir().unwrap();
    let mut replies = vec![catalog(models), (503, "application/json", "{}".into())];
    replies.extend((0..=cases.len()).map(|_| complete()));
    let (url, server) = test_http::server(replies).await;
    let client = OpenAiResponsesClient::from_codex_config(json!({
        "auth_file":auth_file(root.path()), "base_url":url, "request_max_retries":1
    }))
    .unwrap();
    for (id, _, _, _) in cases {
        run(&client, request(id, "ultra"), true).await;
    }
    run(&client, request("unknown", "ultra"), false).await;
    let public = client.catalog().await.unwrap().unwrap();
    assert_eq!(public.models[0].reasoning_efforts, ["high", "max", "ultra"]);
    assert_eq!(
        public.models[0].default_reasoning_effort.as_deref(),
        Some("ultra")
    );
    assert!(
        !serde_json::to_string(&public)
            .unwrap()
            .contains("multi_agent_reasoning_effort")
    );
    let requests = server.await.unwrap();
    assert!(requests[0].target.starts_with("GET /models?"));
    assert_eq!(
        requests[1].body, requests[2].body,
        "HTTP retry reuses the exact wire body"
    );
    for ((id, _, _, expected), sent) in cases.iter().zip(&requests[2..]) {
        let sent = body(sent);
        assert_eq!(sent["model"], *id);
        assert_eq!(
            sent["reasoning"],
            json!({"summary":"auto", "effort":expected})
        );
    }
    assert_eq!(
        body(requests.last().unwrap())["reasoning"]["effort"],
        "medium"
    );
}

#[tokio::test]
async fn profiles_do_not_share_effort_metadata_and_failed_refresh_never_uses_stale_effort() {
    let root = tempfile::tempdir().unwrap();
    let auth = auth_file(root.path());
    let models = |level| catalog(vec![remote_model("a", 1, false, &[level, "ultra"])]);
    let (url, server) = test_http::server(vec![
        models("high"),
        complete(),
        models("max"),
        complete(),
        (429, "application/json", "{}".into()),
        complete(),
    ])
    .await;
    let profile = |version: &str| {
        OpenAiResponsesClient::from_codex_config(json!({
            "auth_file":auth, "base_url":url, "client_version":version
        }))
        .unwrap()
    };
    let first = profile("1.0.0");
    let second = profile("2.0.0");
    first.catalog().await.unwrap();
    run(&first, request("a", "ultra"), true).await;
    run(&second, request("a", "ultra"), false).await;
    let codex = first.subscription();
    codex.catalog.lock().await.as_mut().unwrap().0 -= Duration::from_secs(301);
    let error = first.stream(request("a", "ultra")).await.err().unwrap();
    assert!(error.to_string().contains("429"));
    assert!(codex.catalog.lock().await.is_none());
    run(&second, request("a", "ultra"), true).await;
    let sent = server.await.unwrap();
    assert_eq!(sent[0].target, "GET /models?client_version=1.0.0 HTTP/1.1");
    assert_eq!(body(&sent[1])["reasoning"]["effort"], "high");
    assert_eq!(sent[2].target, "GET /models?client_version=2.0.0 HTTP/1.1");
    assert_eq!(body(&sent[3])["reasoning"]["effort"], "max");
    assert_eq!(sent[4].target, sent[0].target);
    assert_eq!(body(&sent[5])["reasoning"]["effort"], "max");
}

#[tokio::test]
async fn compatible_api_keeps_both_aliases_and_subscription_preserves_ordinary_values() {
    let root = tempfile::tempdir().unwrap();
    let ordinary = [
        "none", "minimal", "low", "medium", "high", "xhigh", "max", "future",
    ];
    let api = ["ultra", "persistent"];
    let (url, server) = test_http::server(
        (0..ordinary.len() + api.len())
            .map(|_| complete())
            .collect(),
    )
    .await;
    let subscription = OpenAiResponsesClient::from_codex_config(json!({
        "auth_file":auth_file(root.path()), "base_url":url
    }))
    .unwrap();
    let compatible = OpenAiResponsesClient::from_provider_config(json!({
        "api_key":"fixture-key", "base_url":url
    }))
    .unwrap();
    for effort in ordinary {
        run(&subscription, request("a", effort), true).await;
    }
    for effort in api {
        run(&compatible, request("a", effort), true).await;
    }
    let sent = server.await.unwrap();
    for (expected, sent) in ordinary.into_iter().chain(api).zip(sent) {
        assert_eq!(body(&sent)["reasoning"]["effort"], expected);
    }
}

fn with_agents(request: CanonicalModelRequest) -> CanonicalModelRequest {
    request.with_tools(vec![ToolSpec::new(
        "spawn_agent",
        "Delegate a task",
        json!({"type":"object","properties":{}}),
        crate::domain::ToolSafety::WritesFiles,
    )])
}

#[tokio::test]
async fn public_astra_clock_and_deadline_survive_streamed_history_and_complete() {
    let timing = json!([
        {"type":"reasoning_deadline","id":"rd","deadline":"2026-12-08T14:00:00Z","reason":"activated"},
        {"type":"current_time_reminder","id":"ctr","current_time":"2026-12-07T14:00:00Z"},
        {"type":"clock_call","id":"cc","call_id":"clock_1"},
        {"type":"clock_call_output","id":"cco","call_id":"clock_1","output":"2026-12-07T14:20:00Z"}
    ]);
    let (url, server) = test_http::server(vec![
        test_http::sse(json!({"status":"completed","output":timing})),
        (
            200,
            "application/json",
            json!({"status":"completed","output":[]}).to_string(),
        ),
    ])
    .await;
    // Resolve the official API profile, then redirect only the socket to our fixture.
    let mut client = OpenAiResponsesClient::from_provider_config(json!({
        "api_key":"fixture-key", "base_url":"https://api.openai.com/v1/"
    }))
    .unwrap();
    client.base_url = url;
    let request = request("gpt-6.3-astra", "persistent");
    let mut stream = client
        .stream_with_mode(request.clone(), true)
        .await
        .unwrap();
    let ModelStreamEvent::Response { response } = stream.next().await.unwrap().unwrap() else {
        panic!("expected completed response");
    };
    assert_eq!(response.messages.len(), 4);
    let mut next = with_agents(request);
    next.messages.extend(response.messages);
    let replay: CanonicalModelRequest =
        serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap();
    assert_eq!(replay.reasoning.effort.as_deref(), Some("persistent"));
    run(&client, replay, false).await;

    let sent = server.await.unwrap();
    for request in &sent {
        let body = body(request);
        assert_eq!(
            body["reasoning"],
            json!({"experimental":{"persistent":{"deadline":"24h"}},"summary":"auto"})
        );
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][0]["encrypted_content"], "opaque+/=");
    }
    assert_eq!(body(&sent[0])["tools"], json!([{"type":"clock"}]));
    let resumed = body(&sent[1]);
    assert_eq!(resumed["tools"][0]["name"], "spawn_agent");
    assert_eq!(resumed["tools"][1], json!({"type":"clock"}));
    assert_eq!(
        &resumed["input"].as_array().unwrap()[2..],
        timing.as_array().unwrap()
    );
    next.model.model = "other".into();
    assert!(
        client
            .request_body(&next, true)
            .unwrap_err()
            .to_string()
            .contains("gpt-6.3-astra")
    );
    next.reasoning.effort = Some("high".into());
    assert_eq!(
        client.request_body(&next, true).unwrap()["input"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn ultra_prompts_only_with_available_delegation_and_preserves_regular_efforts() {
    let root = tempfile::tempdir().unwrap();
    let (url, server) = test_http::server(vec![
        catalog(vec![remote_model("a", 0, false, &["high", "ultra"])]),
        complete(),
        complete(),
        complete(),
        complete(),
        complete(),
    ])
    .await;
    let subscription = OpenAiResponsesClient::from_codex_config(json!({
        "auth_file":auth_file(root.path()), "base_url":url,
    }))
    .unwrap();
    let mut api =
        OpenAiResponsesClient::from_provider_config(json!({"api_key":"fixture-key"})).unwrap();
    api.base_url = url;
    run(&subscription, with_agents(request("a", "ultra")), true).await;
    run(&api, with_agents(request("gpt-6.3-astra", "ultra")), true).await;
    run(&api, request("gpt-6.3-astra", "ultra"), true).await;
    run(&api, with_agents(request("gpt-6.3-astra", "max")), true).await;
    let mut other = with_agents(request("other", "ultra"));
    other.reasoning.summary = false;
    other.tool_choice = ToolChoice::None;
    run(&api, other, true).await;
    let sent = server.await.unwrap();
    for (i, effort) in [(1, "high"), (2, "max"), (3, "max"), (4, "max")] {
        let body = body(&sent[i]);
        assert_eq!(body["reasoning"]["effort"], effort);
        if i < 3 {
            assert_eq!(body["input"][0]["role"], "developer");
            assert!(
                body["input"][0]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("<multi_agent_mode>")
            );
        } else {
            assert_eq!(body["input"][0]["type"], "reasoning");
        }
    }
    assert!(body(&sent[5]).get("reasoning").is_none());
    assert_eq!(body(&sent[5])["input"][0]["type"], "reasoning");
}

#[test]
fn gateway_modes_require_explicit_opt_in() {
    for enabled in [true, false] {
        let client = OpenAiResponsesClient::from_provider_config(json!({
            "implementation":"openai_compatible", "base_url":"https://gateway.invalid/v1",
            "codex_gateway":enabled,"capabilities":{"supports_reasoning_config":true}
        }))
        .unwrap();
        let encode = |level| {
            client
                .request_body(&request("gpt-6.3-astra", level), true)
                .unwrap()
        };
        assert_eq!(encode("high")["reasoning"]["effort"], "high");
        let persistent = encode("persistent");
        if enabled {
            assert_eq!(
                persistent["reasoning"]["experimental"]["persistent"]["deadline"],
                "24h"
            );
            assert!(persistent["reasoning"].get("effort").is_none());
            assert_eq!(persistent["tools"][0]["type"], "clock");
            assert_eq!(encode("ultra")["reasoning"]["effort"], "max");
        } else {
            assert_eq!(persistent["reasoning"]["effort"], "persistent");
            assert_eq!(encode("ultra")["reasoning"]["effort"], "ultra");
        }
    }
}
