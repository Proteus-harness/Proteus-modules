use super::*;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket},
};

#[test]
fn request_retry_config_matches_codex_limits_and_rejects_invalid_values() {
    for (config, expected) in [
        (json!({}), 5),
        (json!({"request_max_retries": 0}), 0),
        (json!({"request_max_retries": 2}), 2),
        (json!({"request_max_retries": 101}), 100),
    ] {
        assert_eq!(
            RequestRetry::from_config(&config).unwrap().max_retries,
            expected
        );
    }
    for value in [json!(-1), json!(1.5), json!("4"), json!(true), Value::Null] {
        assert!(RequestRetry::from_config(&json!({"request_max_retries": value})).is_err());
    }
}

#[test]
fn retry_delay_stays_bounded_even_at_the_maximum_budget() {
    for attempt in 1..=100 {
        let delay = backoff(attempt);
        assert!((Duration::from_millis(180)..=Duration::from_millis(16_500)).contains(&delay));
    }
}

// A proxy refusing CONNECT fails before the Responses stream exists. Count
// actual tunnel attempts, not builder invocations (the upload is reused).
#[tokio::test(start_paused = true)]
async fn a_failed_proxy_tunnel_uses_the_configured_request_budget() {
    let (url, count, server) = http_fixture(vec![502]).await;
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::https(url).unwrap())
        .build()
        .unwrap();
    let started = tokio::time::Instant::now();
    let result = RequestRetry::from_config(&json!({}))
        .unwrap()
        .send(|| {
            client
                .post("https://example.invalid/responses")
                .json(&json!({}))
        })
        .await;
    assert!(result.unwrap_err().is_connect());
    assert_eq!(count.load(Ordering::SeqCst), 6);
    assert!(started.elapsed() >= Duration::from_secs(90));
    server.abort();
}

#[test]
fn connection_waits_stay_bounded_with_a_custom_budget() {
    assert_eq!(
        (1..=5)
            .map(|n| reconnect_delay(n).as_secs())
            .collect::<Vec<_>>(),
        [2, 8, 20, 30, 30]
    );
    assert_eq!(reconnect_delay(100), Duration::from_secs(30));
}

#[tokio::test]
async fn refused_connection_recovers_when_the_listener_returns_during_backoff() {
    // Bind but don't listen: the first attempt encounters ECONNREFUSED.
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let started = tokio::time::Instant::now();
    let server = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let listener = socket.listen(1).unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
    };
    let policy = RequestRetry { max_retries: 1 };
    let send = policy.send(|| client.get(&url));
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(send, server) })
            .await
            .unwrap();
    assert_eq!(result.unwrap().text().await.unwrap(), "ok");
    assert!(started.elapsed() >= Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_connection_wait_leaves_no_background_request() {
    let (url, requests, server) = http_fixture(vec![502]).await;
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::https(url).unwrap())
        .build()
        .unwrap();
    let policy = RequestRetry { max_retries: 5 };
    let send = policy.send(|| client.get("https://example.invalid/responses"));
    assert!(
        tokio::time::timeout(Duration::from_secs(1), send)
            .await
            .is_err()
    );
    tokio::time::advance(Duration::from_secs(120)).await;
    tokio::task::yield_now().await;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    server.abort();
}

async fn http_fixture(
    statuses: Vec<u16>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(socket.read_u8().await.unwrap());
            }
            let index = requests.fetch_add(1, Ordering::SeqCst);
            let status = statuses[index.min(statuses.len() - 1)];
            let body = format!("response-{index}");
            socket.write_all(format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
            ).as_bytes()).await.unwrap();
        }
    });
    (endpoint, count, server)
}

// No request deadline in these loopback cases; skip only the retry backoff.
#[tokio::test(start_paused = true)]
async fn retryable_statuses_reuse_the_request_and_preserve_the_final_response() {
    for (statuses, retries, expected_status, expected_count) in [
        (vec![500, 502, 503, 200], 4, 200, 4),
        (vec![503], 1, 503, 2),
        (vec![500], 0, 500, 1),
        (vec![400], 4, 400, 1),
        (vec![401], 4, 401, 1),
        (vec![403], 4, 403, 1),
        (vec![429], 4, 429, 1),
    ] {
        let (url, count, server) = http_fixture(statuses).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = RequestRetry {
            max_retries: retries,
        }
        .send(|| client.get(&url))
        .await
        .unwrap();
        assert_eq!(response.status().as_u16(), expected_status);
        assert_eq!(
            response.text().await.unwrap(),
            format!("response-{}", expected_count - 1)
        );
        assert_eq!(count.load(Ordering::SeqCst), expected_count);
        server.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn noncloneable_transport_retries_are_bounded_and_invalid_requests_fail_before_retry() {
    // Reserve a loopback port without listening; never race another test for it.
    let reserved = TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", reserved.local_addr().unwrap());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (url, expected_count, connect) in [(url.as_str(), 3, true), ("not a URL", 1, false)] {
        let mut attempts = 0;
        let error = RequestRetry { max_retries: 2 }
            .send(|| {
                attempts += 1;
                // Streaming bodies must retain the per-attempt builder path.
                client
                    .get(url)
                    .body(reqwest::Body::wrap_stream(futures_util::stream::once(
                        async { Ok::<_, std::io::Error>("fixture") },
                    )))
            })
            .await
            .unwrap_err();
        assert_eq!(attempts, expected_count);
        assert_eq!(
            (error.is_connect(), error.is_builder()),
            (connect, !connect)
        );
    }
}

#[tokio::test]
async fn retryable_json_is_serialized_once_and_every_attempt_keeps_identical_bytes() {
    struct CountedJson<'a> {
        serializations: &'a AtomicUsize,
        value: &'a Value,
    }
    impl serde::Serialize for CountedJson<'_> {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            self.serializations.fetch_add(1, Ordering::SeqCst);
            serde::Serialize::serialize(self.value, serializer)
        }
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Both halves belong to this timeout, rather than a detached task:
        // timeout or panic drops the fixture listener/socket with the client.
        let server = async move {
            let mut received = Vec::new();
            for status in [503, 502, 200] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(socket.read_u8().await.unwrap());
                }
                let headers = String::from_utf8(headers).unwrap();
                assert!(headers.starts_with("POST / HTTP/1.1\r\n"));
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                received.push(body);
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} Fixture\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfinal"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            received
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let value = json!({"input": "Текст\n\"quoted\"", "tools": [{"name": "fixture"}]});
        let serializations = AtomicUsize::new(0);
        let payload = CountedJson {
            serializations: &serializations,
            value: &value,
        };
        let send = async {
            let response = RequestRetry { max_retries: 2 }
                .send(|| client.post(&url).json(&payload))
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            response.text().await.unwrap()
        };
        let (response, received) = tokio::join!(send, server);
        assert_eq!(response, "final");
        assert_eq!(serializations.load(Ordering::SeqCst), 1);
        let expected = serde_json::to_vec(&value).unwrap();
        assert_eq!(received, vec![expected; 3]);
    })
    .await
    .expect("retry JSON loopback exchange must finish within 10 seconds");
}

#[tokio::test]
async fn serialization_errors_are_not_rebuilt_or_retried() {
    struct FailingJson<'a>(&'a AtomicUsize);
    impl serde::Serialize for FailingJson<'_> {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(serde::ser::Error::custom("fixture serialization failure"))
        }
    }

    let serializations = AtomicUsize::new(0);
    let payload = FailingJson(&serializations);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let error = RequestRetry { max_retries: 2 }
        .send(|| client.post("http://127.0.0.1:1").json(&payload))
        .await
        .unwrap_err();
    assert!(error.is_builder());
    assert_eq!(serializations.load(Ordering::SeqCst), 1);
}
