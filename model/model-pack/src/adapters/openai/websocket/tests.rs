use super::*;
use crate::{
    contracts::Model,
    domain::ModelRef,
    model_standard::{CanonicalMessage, CanonicalModelRequest, MessageRole},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::accept_async;

fn request() -> CanonicalModelRequest {
    CanonicalModelRequest::new(
        ModelRef::new("test", "fixture"),
        vec![CanonicalMessage::text(
            MessageRole::User,
            "x".repeat(128 * 1024),
        )],
    )
    .with_client_metadata(BTreeMap::from([
        ("session_id".into(), "s".into()),
        ("thread_id".into(), "t".into()),
        ("turn_id".into(), "u".into()),
    ]))
}
fn client(listener: &TcpListener) -> OpenAiResponsesClient {
    OpenAiResponsesClient::from_provider_config(json!({"implementation":"openai_compatible","base_url":format!("http://{}",listener.local_addr().unwrap()),"api_key":"dummy","stream":true,"responses_websocket":true,"stream_idle_timeout_ms":3000})).unwrap()
}
type Peer = WebSocketStream<TcpStream>;
async fn next(socket: &mut Peer) -> Value {
    let frame = socket.next().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(v["type"], "response.create");
    assert!(v.get("stream").is_none());
    assert_eq!(v["store"], false);
    v
}
async fn finish(socket: &mut Peer, id: &str) {
    let data = json!({"type":"response.completed","response":{"status":"completed","id":id,"output":[{"type":"reasoning","summary":[{"type":"summary_text","text":"brief"}],"encrypted_content":"encrypted-fixture"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}]}});
    socket
        .send(Message::Text(data.to_string().into()))
        .await
        .unwrap()
}
async fn advance(c: &OpenAiResponsesClient, r: &mut CanonicalModelRequest) {
    let mut stream = c.stream(r.clone()).await.unwrap();
    let ModelStreamEvent::Response { response } = stream.next().await.unwrap().unwrap() else {
        panic!("not completed")
    };
    r.messages.extend(response.messages);
    r.messages
        .push(CanonicalMessage::text(MessageRole::User, "next"));
}

#[tokio::test]
async fn sends_only_new_items_and_resets_on_edit_or_lost_reference() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = client(&listener);
    let server = tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let first = next(&mut socket).await;
        assert_eq!(first["input"].as_array().unwrap().len(), 1);
        assert!(first.get("previous_response_id").is_none());
        finish(&mut socket, "r1").await;
        let second = next(&mut socket).await;
        assert_eq!(second["previous_response_id"], "r1");
        assert_eq!(second["client_metadata"]["turn_id"], "turn-1");
        assert_eq!(second["input"].as_array().unwrap().len(), 1);
        assert!(second.to_string().len() < 1024);
        finish(&mut socket, "r2").await;
        let third = next(&mut socket).await;
        assert_eq!(third["previous_response_id"], "r2");
        assert_eq!(third["input"], second["input"]);
        socket
            .send(Message::Text(
                json!({"type":"error","status":400,"error":{"code":"previous_response_not_found"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let retry = next(&mut socket).await;
        assert!(retry.get("previous_response_id").is_none());
        assert_eq!(retry["input"].as_array().unwrap().len(), 7);
        assert_eq!(retry["input"][1]["encrypted_content"], "encrypted-fixture");
        finish(&mut socket, "r3").await;
        let changed = next(&mut socket).await;
        assert!(changed.get("previous_response_id").is_none());
        assert_eq!(changed["input"][0]["content"][0]["text"], "edited");
        finish(&mut socket, "r4").await;
    });
    let mut req = request();
    for i in 0..3 {
        req.client_metadata
            .insert("turn_id".into(), format!("turn-{i}"));
        advance(&c, &mut req).await;
    }
    req.messages[0] = CanonicalMessage::text(MessageRole::User, "edited");
    advance(&c, &mut req).await;
    server.await.unwrap();
}

#[tokio::test]
async fn excluding_a_late_block_preserves_the_prefix_but_requires_one_full_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = client(&listener);
    let server = tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let first = next(&mut socket).await;
        assert_eq!(first["input"].as_array().unwrap().len(), 3);
        assert_eq!(first["prompt_cache_key"], "stable-session");
        finish(&mut socket, "initial").await;

        // The last assistant block was removed, not just appended to. Sending
        // a delta here would reintroduce excluded history through the parent.
        let edited = next(&mut socket).await;
        assert!(edited.get("previous_response_id").is_none());
        assert_eq!(edited["prompt_cache_key"], first["prompt_cache_key"]);
        assert_eq!(edited["instructions"], first["instructions"]);
        assert_eq!(edited["tools"], first["tools"]);
        assert_eq!(edited["input"][0], first["input"][0]);
        assert_eq!(edited["input"][1], first["input"][2]);
        assert!(!edited.to_string().contains("settled-block"));
        finish(&mut socket, "after-edit").await;

        let continued = next(&mut socket).await;
        assert_eq!(continued["previous_response_id"], "after-edit");
        assert_eq!(continued["input"].as_array().unwrap().len(), 1);
        finish(&mut socket, "continued").await;
    });
    let mut req = request()
        .with_cache(crate::domain::CacheHints::new(true, true).with_routing_key("stable-session"));
    req.messages.extend([
        CanonicalMessage::text(MessageRole::Assistant, "settled-block"),
        CanonicalMessage::text(MessageRole::User, "continue"),
    ]);
    advance(&c, &mut req).await;
    req.messages.remove(1);
    advance(&c, &mut req).await;
    advance(&c, &mut req).await;
    server.await.unwrap();
}

#[tokio::test]
async fn never_reuses_a_different_session_or_replays_after_output() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = client(&listener);
    let server = tokio::spawn(async move {
        let mut s = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        next(&mut s).await;
        finish(&mut s, "one").await;
        let mut fresh = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        assert!(next(&mut fresh).await.get("previous_response_id").is_none());
        finish(&mut fresh, "two").await;
        assert_eq!(next(&mut fresh).await["previous_response_id"], "two");
        for frame in [
            json!({"type":"response.output_text.delta","delta":"received"}),
            json!({"type":"error","status":400,"error":{"code":"previous_response_not_found","message":"gone"}}),
        ] {
            fresh
                .send(Message::Text(frame.to_string().into()))
                .await
                .unwrap();
        }
        assert!(!matches!(fresh.next().await, Some(Ok(Message::Text(_)))));
    });
    let mut req = request();
    advance(&c, &mut req).await;
    req.client_metadata
        .insert("session_id".into(), "another".into());
    advance(&c, &mut req).await;
    let mut stream = c.stream(req).await.unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Ok(ModelStreamEvent::TextDelta { .. }))
    ));
    assert!(matches!(
        stream.next().await,
        Some(Ok(ModelStreamEvent::Error { .. }))
    ));
    drop(stream);
    server.await.unwrap();
}

#[tokio::test]
async fn upgrade_refused_posts_full_input_once_and_uses_cooldown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = client(&listener);
    let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        let n = tcp.read(&mut buf).await.unwrap();
        assert!(buf[..n].starts_with(b"GET /responses "));
        tcp.write_all(
            b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        drop(tcp);
        for _ in 0..2 {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            loop {
                let n = tcp.read(&mut buf).await.unwrap();
                assert!(n > 0);
                received.extend_from_slice(&buf[..n]);
                if let Some(i) = received.windows(4).position(|w| w == b"\r\n\r\n")
                    && let Ok(body) = serde_json::from_slice::<Value>(&received[i + 4..])
                {
                    assert!(received.starts_with(b"POST /responses "));
                    assert_eq!(
                        body["input"][0]["content"][0]["text"]
                            .as_str()
                            .unwrap()
                            .len(),
                        128 * 1024
                    );
                    assert!(body.get("previous_response_id").is_none());
                    break;
                }
            }
            tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n").await.unwrap();
        }
    });
    for _ in 0..2 {
        advance(&c, &mut request()).await;
    }
    server.await.unwrap();
}

#[tokio::test]
async fn interrupted_stream_defers_websocket_and_posts_only_the_next_request() {
    use crate::adapters::test_http;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    for partial in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = client(&listener);
        let server = tokio::spawn(async move {
            let mut socket = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            next(&mut socket).await;
            if partial {
                let delta = json!({"type":"response.output_text.delta","delta":"partial"});
                socket
                    .send(Message::Text(delta.to_string().into()))
                    .await
                    .unwrap();
            }
            socket
                .close(Some(CloseFrame {
                    code: CloseCode::Size,
                    reason: "private peer message".into(),
                }))
                .await
                .unwrap();
            drop(socket);

            let (mut tcp, _) = listener.accept().await.unwrap();
            let http = test_http::read(&mut tcp).await;
            assert!(
                http.target.starts_with("POST /responses "),
                "{}",
                http.target
            );
            let body: Value = serde_json::from_str(&http.body).unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(body["input"][0]["content"][0]["text"], "next request");
            assert!(body.get("previous_response_id").is_none());
            let (status, kind, body) = test_http::sse(json!({"status":"completed","output":[]}));
            test_http::reply(&mut tcp, status, kind, &body).await;
        });
        let mut stream = client.stream(request()).await.unwrap();
        if partial {
            assert!(matches!(
                stream.next().await,
                Some(Ok(ModelStreamEvent::TextDelta { .. }))
            ));
        }
        let Some(Ok(ModelStreamEvent::Error { failure })) = stream.next().await else {
            panic!("a disconnected request must terminate without transport replay");
        };
        assert_eq!(failure.kind, ModelFailureKind::StreamDisconnected);
        assert!(failure.message.contains("1009"));
        assert!(!failure.message.contains("private peer message"));
        assert!(stream.next().await.is_none());
        let mut req = request();
        req.messages = vec![CanonicalMessage::text(MessageRole::User, "next request")];
        tokio::time::timeout(Duration::from_secs(5), advance(&client, &mut req))
            .await
            .unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn between_turns_answers_ping_and_probes_before_reusing_an_old_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = client(&listener);
    let (ready, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        next(&mut socket).await;
        finish(&mut socket, "one").await;
        socket
            .send(Message::Ping(b"server".as_slice().into()))
            .await
            .unwrap();
        assert!(matches!(socket.next().await, Some(Ok(Message::Pong(v))) if v.as_ref()==b"server"));
        ready.send(()).unwrap();
        assert!(matches!(socket.next().await, Some(Ok(Message::Ping(_)))));
        socket.flush().await.unwrap();
        let second = next(&mut socket).await;
        assert_eq!(second["previous_response_id"], "one");
        assert_eq!(second["client_metadata"]["turn_id"], "two");
        finish(&mut socket, "two").await;
        let third = next(&mut socket).await;
        assert!(third.get("previous_response_id").is_none());
        finish(&mut socket, "three").await;
    });
    let mut req = request();
    advance(&c, &mut req).await;
    tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .unwrap()
        .unwrap();
    let pool = c.websocket.as_ref().unwrap();
    let parked = pool.idle.lock().unwrap().take().unwrap();
    let mut socket = parked.take().await.unwrap();
    socket.touched = Instant::now() - Duration::from_secs(90);
    *pool.idle.lock().unwrap() = Some(Parked::new(socket));
    req.client_metadata.insert("turn_id".into(), "two".into());
    advance(&c, &mut req).await;
    req.client_metadata
        .insert("context_revision".into(), "changed".into());
    advance(&c, &mut req).await;
    server.await.unwrap();
}

#[test]
fn overloaded_gateway_backs_off_until_websocket_success_without_blocking_http() {
    let mut now = Instant::now();
    let mut cooldown = Cooldown::default();
    for minutes in [5, 10, 20, 40, 60, 60] {
        assert!(!cooldown.active(now));
        cooldown.defer(now, true);
        let deadline = now + Duration::from_secs(minutes * 60);
        // Another in-flight socket can end while the cooldown is active.
        cooldown.completed(now);
        cooldown.defer(now, false);
        assert!(cooldown.active(deadline - Duration::from_millis(1)));
        assert!(!cooldown.active(deadline));
        now = deadline;
    }
    cooldown.completed(now);
    cooldown.defer(now, true);
    assert_eq!(cooldown.until, Some(now + Duration::from_secs(300)));
}

#[tokio::test]
async fn try_again_later_defers_probes_but_never_replays_a_sent_request() {
    tokio::time::timeout(Duration::from_secs(10), overloaded_gateway())
        .await
        .unwrap();
}

async fn overloaded_gateway() {
    use crate::adapters::test_http;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = client(&listener);
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let mut socket = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            assert_eq!(
                next(&mut socket).await["input"][0]["content"][0]["text"],
                "websocket"
            );
            socket
                .close(Some(CloseFrame {
                    code: CloseCode::Again,
                    reason: "not public".into(),
                }))
                .await
                .unwrap();
            drop(socket);
            let (mut tcp, _) = listener.accept().await.unwrap();
            let http = test_http::read(&mut tcp).await;
            assert!(http.target.starts_with("POST /responses "));
            let body: Value = serde_json::from_str(&http.body).unwrap();
            assert_eq!(body["input"][0]["content"][0]["text"], "next HTTP");
            let (status, kind, body) = test_http::sse(json!({"status":"completed","output":[]}));
            test_http::reply(&mut tcp, status, kind, &body).await;
        }
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        next(&mut socket).await;
        finish(&mut socket, "recovered").await;
    });
    let pool = client.websocket.as_ref().unwrap();
    let mut req = request();
    for minutes in [5, 10] {
        req.messages = vec![CanonicalMessage::text(MessageRole::User, "websocket")];
        let start = Instant::now();
        let mut stream = client.stream(req.clone()).await.unwrap();
        let Some(Ok(ModelStreamEvent::Error { failure })) = stream.next().await else {
            panic!("the workflow owns recovery after sending");
        };
        assert_eq!(failure.kind, ModelFailureKind::StreamDisconnected);
        assert_eq!(
            failure.message,
            "Responses WebSocket disconnected (close code 1013)"
        );
        assert!(stream.next().await.is_none());
        let end = Instant::now();
        let delay = Duration::from_secs(minutes * 60);
        let until = pool.cooldown.lock().unwrap().until.unwrap();
        assert!((start + delay..=end + delay).contains(&until));
        req.messages = vec![CanonicalMessage::text(MessageRole::User, "next HTTP")];
        advance(&client, &mut req).await;
        // Move only the test deadline, not the consecutive overload count.
        pool.cooldown.lock().unwrap().until = Some(Instant::now());
    }
    advance(&client, &mut req).await;
    server.await.unwrap();
    assert_eq!(pool.cooldown.lock().unwrap().overload_delay, Duration::ZERO);
}

#[tokio::test]
async fn recent_traffic_does_not_extend_connection_lifetime() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = client(&listener);
    let server = tokio::spawn(async move {
        let mut s = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        next(&mut s).await;
        finish(&mut s, "before").await;
        // Reusing the old connection must not race the parked socket's timer.
        assert!(!matches!(s.next().await, Some(Ok(Message::Text(_)))));
        let mut fresh = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let body = next(&mut fresh).await;
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
        finish(&mut fresh, "after").await;
    });
    let mut r = request();
    advance(&c, &mut r).await;
    let pool = c.websocket.as_ref().unwrap();
    let parked = pool.idle.lock().unwrap().take().unwrap();
    let mut socket = parked.take().await.unwrap();
    socket.opened = Instant::now() - MAX_REUSE_AGE;
    socket.touched = Instant::now();
    *pool.idle.lock().unwrap() = Some(Parked::new(socket));
    advance(&c, &mut r).await;
    server.await.unwrap();
}

#[tokio::test]
async fn expiry_after_progress_returns_to_checkpoint_owner_without_cooldown_or_wire_replay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = client(&listener);
    let server = tokio::spawn(async move {
        let mut s = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        next(&mut s).await;
        finish(&mut s, "one").await;
        assert_eq!(next(&mut s).await["previous_response_id"], "one");
        for frame in [
            json!({"type":"response.output_text.delta","delta":"websocket_connection_limit_reached"}),
            json!({"type":"error","error":{"code":"websocket_connection_limit_reached"}}),
        ] {
            s.send(Message::Text(frame.to_string().into()))
                .await
                .unwrap();
        }
        assert!(!matches!(s.next().await, Some(Ok(Message::Text(_)))));
        let mut fresh = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let body = next(&mut fresh).await;
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
        finish(&mut fresh, "two").await;
    });
    let mut r = request();
    advance(&c, &mut r).await;
    let mut stream = c.stream(r.clone()).await.unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Ok(ModelStreamEvent::TextDelta { .. }))
    ));
    let Some(Ok(ModelStreamEvent::Error { failure })) = stream.next().await else {
        panic!("expected expiry")
    };
    assert_eq!(failure.kind, ModelFailureKind::StreamDisconnected);
    assert!(stream.next().await.is_none());
    advance(&c, &mut r).await;
    server.await.unwrap();
}

#[test]
fn expiration_requires_a_matching_error_envelope() {
    let notice = "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.";
    let is_expiry = |event: Value| connection_limit(&event.to_string(), &event);
    assert!(is_expiry(
        json!({"type":"error","error":{"message":notice}})
    ));
    assert!(is_expiry(
        json!({"type":"response.failed","response":{"error":{"code":"websocket_connection_limit_reached"}}})
    ));
    assert!(!is_expiry(
        json!({"type":"error","error":{"code":"rate_limit_exceeded","message":notice}})
    ));
    assert!(!is_expiry(
        json!({"type":"response.completed","response":{"output":[notice]}})
    ));
    let escaped = r#"{"type":"error","error":{"code":"websocket_connection_limit_\u0072eached"}}"#;
    assert!(!connection_limit(
        escaped,
        &serde_json::from_str(escaped).unwrap()
    ));
}

#[tokio::test]
async fn receives_large_unicode_frames_without_reinterpreting_error_words() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = client(&listener);
    let text = "проверка 🦀 websocket_connection_limit_reached previous_response_not_found "
        .repeat(16 * 1024);
    let expected = text.clone();
    let server = tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        next(&mut socket).await;
        // Keep the prior tolerant handling of malformed provider events.
        socket.send(Message::Text("{".into())).await.unwrap();
        let delta = json!({"type":"response.output_text.delta", "delta":text, "output_index":0});
        socket
            .send(Message::Text(delta.to_string().into()))
            .await
            .unwrap();
        let final_event = json!({"type":"response.completed","response":{"id":"wide","output":[]}});
        socket
            .send(Message::Text(final_event.to_string().into()))
            .await
            .unwrap();
    });
    let mut response = client.stream(request()).await.unwrap();
    let Some(Ok(ModelStreamEvent::TextDelta { text, .. })) = response.next().await else {
        panic!("expected a text delta");
    };
    assert!(text == expected);
    let Some(Ok(ModelStreamEvent::Response { response: done })) = response.next().await else {
        panic!("expected the repaired terminal response");
    };
    assert_eq!(done.messages.len(), 1);
    assert!(matches!(&done.messages[0].parts[0].payload,
        crate::model_standard::ContentPart::Text { text } if text == &expected
    ));
    assert!(response.next().await.is_none());
    server.await.unwrap();
}
