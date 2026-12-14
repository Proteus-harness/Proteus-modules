use super::*;
use futures_util::StreamExt;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

async fn read_body(socket: &mut TcpStream) -> Value {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        headers.push(socket.read_u8().await.expect("fixture request headers"));
        assert!(headers.len() < 16 * 1024);
    }
    let headers = String::from_utf8(headers).unwrap();
    assert!(headers.starts_with("POST /responses HTTP/1.1\r\n"));
    let length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .unwrap()
        .1
        .trim()
        .parse::<usize>()
        .unwrap();
    assert!(length < 64 * 1024);
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn exercise_transport_failure(fallback: bool, fallback_fails: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let mut server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let first = read_body(&mut socket).await;
        // Invalid UTF-8 causes an SSE transport error rather than a clean EOF.
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1\r\nConnection: close\r\n\r\n\xff").await.unwrap();
        drop(socket);
        let mut bodies = vec![first];
        if fallback {
            let (mut socket, _) = listener.accept().await.unwrap();
            bodies.push(read_body(&mut socket).await);
            let (status, body) = if fallback_fails {
                (
                    "400 Bad Request",
                    json!({"error":{"message":"fixture fallback rejected"}}),
                )
            } else {
                ("200 OK", json!({"status":"completed","output":[]}))
            };
            let body = body.to_string();
            socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
        bodies
    });
    let mut client = OpenAiResponsesClient::from_provider_config(json!({
        "base_url": endpoint,
        "api_key": "local-fixture-only",
        "http1_only": true,
        "stream_error_fallback": fallback,
        "supports_compaction": true,
        "request_max_retries": 0,
    }))
    .unwrap();
    client.http = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .build()
        .unwrap();
    let request = CanonicalModelRequest::new(
        ModelRef::new("openai", "fixture"),
        vec![
            CanonicalMessage::text(MessageRole::User, "Юникод\n preserved"),
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![
                    ContentPart::ToolCall {
                        call: ToolCall::new("call", "fixture", json!({}))
                            .with_raw_arguments(" {bad "),
                    },
                    ContentPart::ToolCall {
                        call: ToolCall::new("note", "fixture_note", json!({"input":"  π\n🦀\t"}))
                            .with_surface(ToolCallSurface::Freeform),
                    },
                    ContentPart::Opaque {
                        format: compaction::FORMAT.into(),
                        data: json!({"type":"compaction","encrypted_content":"opaque+/=","extra":[1,2]}),
                    },
                ],
            ),
        ],
    ).with_tools(vec![ToolSpec::new(
        "fixture",
        "Read a line: π",
        json!({"type":"object","properties":{"line":{"type":"integer"}}}),
        crate::domain::ToolSafety::ReadOnly,
    )]);
    let expected_first = client.request_body(&request, true).unwrap();
    let expected_fallback = client.request_body(&request, false).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        let prior_owners = Arc::strong_count(&client.client_lifetime);
        let stream = client.stream_response(request).await.unwrap();
        assert_eq!(
            Arc::strong_count(&client.client_lifetime),
            prior_owners + usize::from(fallback),
            "only diagnostic replay needs to retain the adapter"
        );
        let events = stream
            .inspect(|_| {
                assert_eq!(
                    Arc::strong_count(&client.client_lifetime),
                    prior_owners,
                    "the terminal event must not retain the diagnostic client"
                );
            })
            .collect::<Vec<_>>()
            .await;
        let bodies = (&mut server).await.unwrap();
        (events, bodies)
    })
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            server.abort();
            panic!("local transport fixture timed out: {error}");
        }
    };
    let (events, bodies) = outcome;
    assert_eq!(bodies[0], expected_first);
    if fallback {
        assert_eq!(bodies, vec![expected_first, expected_fallback]);
    } else {
        assert_eq!(bodies.len(), 1);
    }
    assert_eq!(events.len(), 1, "exactly one terminal event");
    match events.into_iter().next().unwrap().unwrap() {
        ModelStreamEvent::Response { .. } => assert!(fallback && !fallback_fails),
        ModelStreamEvent::Error { failure } => {
            assert!(!fallback || fallback_fails);
            assert!(failure.message.starts_with("sse transport error:"));
            if fallback {
                assert_eq!(failure.kind, ModelFailureKind::Other);
                assert!(failure.message.contains("non-stream fallback failed:"));
                assert!(failure.message.contains("fixture fallback rejected"));
            } else {
                assert_eq!(failure.kind, ModelFailureKind::StreamDisconnected);
            }
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn transport_failure_without_fallback_emits_one_error_without_replay() {
    exercise_transport_failure(false, false).await;
}

#[tokio::test]
async fn diagnostic_fallback_replays_the_request_without_streaming() {
    exercise_transport_failure(true, false).await;
}

#[tokio::test]
async fn diagnostic_fallback_preserves_both_transport_and_completion_errors() {
    exercise_transport_failure(true, true).await;
}

#[tokio::test]
async fn completed_stream_moves_saved_items_only_when_terminal_output_is_empty() {
    use crate::adapters::test_http::server;

    let unknown = json!({"id":"provider-only", "type":"provider_only",
        "data":{"payload":"ж".repeat(64 * 1024)}});
    let message = json!({"id":"saved", "type":"message", "role":"assistant",
        "content":[{"type":"output_text", "text":"сохранено"}]});
    let authoritative = json!({"id":"actual", "type":"message", "role":"assistant",
        "content":[{"type":"output_text", "text":"из терминала"}]});
    for (output, fails) in [
        (json!([]), false),
        (json!([authoritative]), false),
        (json!([]), true),
    ] {
        let mut terminal = json!({"status":"completed","output":output,"end_turn":false,
            "usage":{"input_tokens":17,"output_tokens":9}});
        if fails {
            terminal["error"] = json!("fixture rejected");
        }
        let events = [
            json!({"type":"response.output_item.done","item":unknown,"output_index":0}),
            json!({"type":"response.output_item.done","item":message,"output_index":1}),
            json!({"type":"response.completed","response":terminal}),
            json!({"type":"response.error","error":{"message":"unreachable sentinel"}}),
        ];
        // Only the JSON envelope controls dispatch, not the SSE event name.
        let mut sse = String::from("data: malformed\n\n");
        for event in events {
            sse.push_str(&format!("event: ignored\nid: 7\ndata: {event}\n\n"));
        }
        let (endpoint, requests) = server(vec![(200, "text/event-stream", sse)]).await;
        let mut client = OpenAiResponsesClient::from_provider_config(json!({
            "base_url":endpoint,"api_key":"local-fixture-only","http1_only":true,
            "request_max_retries":0,"stream_error_fallback":true
        }))
        .unwrap();
        client.http = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .build()
            .unwrap();
        let request = CanonicalModelRequest::new(
            ModelRef::new("openai", "fixture"),
            vec![CanonicalMessage::text(MessageRole::User, "hello")],
        );
        let owners = Arc::strong_count(&client.client_lifetime);
        let events = tokio::time::timeout(Duration::from_secs(5), async {
            client
                .stream_response(request)
                .await
                .unwrap()
                .inspect(|event| {
                    if matches!(
                        event,
                        Ok(ModelStreamEvent::Response { .. } | ModelStreamEvent::Error { .. })
                    ) {
                        assert_eq!(Arc::strong_count(&client.client_lifetime), owners);
                    }
                })
                .collect::<Vec<_>>()
                .await
        })
        .await
        .unwrap()
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        assert_eq!(requests.await.unwrap().len(), 1);
        let [
            ModelStreamEvent::MessageCompleted { message: completed },
            last,
        ] = events.as_slice()
        else {
            panic!("expected one completed item and one terminal result");
        };
        match last {
            ModelStreamEvent::Response { response } if !fails => {
                if output.as_array().unwrap().is_empty() {
                    assert_eq!(response.messages[0].id, completed.id);
                    terminal["output"] = json!([unknown, message]);
                }
                assert_eq!(response.provider_metadata, terminal);
                assert_eq!(response.end_turn, Some(false));
                let usage = response.usage.as_ref().unwrap();
                assert_eq!((usage.input_tokens, usage.output_tokens), (17, 9));
            }
            ModelStreamEvent::Error { failure } if fails => assert_eq!(
                failure.message,
                "failed to parse final response: OpenAI API error: \"fixture rejected\""
            ),
            _ => panic!("unexpected terminal result"),
        }
    }
}

#[tokio::test]
async fn truncated_stream_releases_diagnostic_request_before_error_delivery() {
    let (endpoint, requests) = crate::adapters::test_http::server(vec![(
        200,
        "text/event-stream",
        "data: {\"type\":\"response.created\"}\n\n".into(),
    )])
    .await;
    let mut client = OpenAiResponsesClient::from_provider_config(json!({
        "base_url": endpoint, "api_key": "local-fixture-only", "stream_error_fallback": true,
        "request_max_retries": 0
    }))
    .unwrap();
    client.http = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = CanonicalModelRequest::new(
        ModelRef::new("openai", "fixture"),
        vec![CanonicalMessage::text(MessageRole::User, "hello")],
    );
    let owners = Arc::strong_count(&client.client_lifetime);
    let mut stream = client.stream_response(request).await.unwrap();
    assert_eq!(Arc::strong_count(&client.client_lifetime), owners + 1);
    let ModelStreamEvent::Error { failure } = stream.next().await.unwrap().unwrap() else {
        panic!("expected a terminal error");
    };
    assert_eq!(failure.kind, ModelFailureKind::StreamDisconnected);
    assert_eq!(Arc::strong_count(&client.client_lifetime), owners);
    assert!(stream.next().await.is_none());
    assert_eq!(requests.await.unwrap().len(), 1);
}
