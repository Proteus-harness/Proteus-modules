use super::{AnthropicMessagesClient, OpenAiResponsesClient, test_http};
use crate::{
    contracts::Model,
    domain::ModelRef,
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, InstructionBlock, InstructionKind, MessageRole,
        ModelStreamEvent,
    },
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, net::TcpListener};

#[tokio::test]
async fn openai_transport_fallback_preserves_the_owned_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let streaming = test_http::read(&mut socket).await;
        // A truncated HTTP body forces a transport error after SSE has started.
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 999\r\nConnection: close\r\n\r\ndata: {}\n\n").await.unwrap();
        drop(socket);
        let (mut socket, _) = listener.accept().await.unwrap();
        let fallback = test_http::read(&mut socket).await;
        let response = json!({"status":"completed", "output":[{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"recovered"}]}]});
        test_http::reply(&mut socket, 200, "application/json", &response.to_string()).await;
        (streaming, fallback)
    });
    let config = json!({
        "base_url":endpoint, "api_key":"local-fixture-only",
        "stream":true, "stream_error_fallback":true, "http1_only":true,
    });
    let client = OpenAiResponsesClient::from_provider_config(config).unwrap();
    let request = CanonicalModelRequest::new(
        ModelRef::new("fixture", "fixture-model"),
        vec![CanonicalMessage::text(
            MessageRole::User,
            "preserve this prompt",
        )],
    )
    .with_instructions(vec![InstructionBlock::new(
        InstructionKind::System,
        "preserve instructions",
        100,
    )]);
    let events = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        client
            .stream(request)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
    })
    .await
    .unwrap();
    let [Ok(ModelStreamEvent::Response { response })] = events.as_slice() else {
        panic!("one recovered terminal response expected: {events:?}");
    };
    assert_eq!(response.messages[0].display_text(), "recovered");
    let (streaming, fallback) = server.await.unwrap();
    assert_eq!(streaming.target, fallback.target);
    let mut streaming: Value = serde_json::from_str(&streaming.body).unwrap();
    let mut fallback: Value = serde_json::from_str(&fallback.body).unwrap();
    assert_eq!(streaming["stream"], true);
    assert_ne!(fallback["stream"], true);
    streaming.as_object_mut().unwrap().remove("stream");
    fallback.as_object_mut().unwrap().remove("stream");
    assert_eq!(streaming, fallback);
}

#[tokio::test]
async fn anthropic_stream_failure_does_not_start_another_inference() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        test_http::read(&mut socket).await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 999\r\nConnection: close\r\n\r\nevent: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n").await.unwrap();
        drop(socket);
        listener.accept().await.unwrap();
    };
    let client = AnthropicMessagesClient::from_provider_config(
        json!({"base_url":endpoint,"api_key":"fixture","http1_only":true,"stream":true}),
    )
    .unwrap();
    let inference = async {
        client
            .stream(CanonicalModelRequest::new(
                ModelRef::new("fixture", "model"),
                vec![CanonicalMessage::text(MessageRole::User, "hello")],
            ))
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
    };
    // A fallback belongs to this stream. Observe the listener until the
    // stream is drained, and reject a second connection even if it is ready
    // on the same poll as stream completion.
    let events = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            biased;
            () = server => panic!("unexpected second inference request"),
            events = inference => events,
        }
    })
    .await
    .expect("local stream fixture timed out");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ModelStreamEvent::Error { .. })))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ModelStreamEvent::Response { .. })))
    );
}
