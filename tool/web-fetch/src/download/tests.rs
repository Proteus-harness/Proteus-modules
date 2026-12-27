use super::*;
use crate::Format;
use proteus_contracts::domain::new_call_id;
use serde_json::json;
use std::future::ready;

// In-memory HTTP replies exercise the real body reader and redirect policy.
// There is no test-only destination exception in the shipped HTTP connector.
const DOC: &str = "https://docs.example.org/guide/";
const HTML: &str = r#"
<!doctype html><html><head><title>Hidden title</title><style>.noise{}</style></head>
<body><h1>Руководство</h1><script>Hidden code</script>
<p>Читай <strong>текст</strong> &amp; <a href="https://example.org/">ссылку</a>.</p>
<p>Второй абзац 🧭</p></body></html>"#;

fn args() -> Arguments {
    Arguments::parse(json!({"url": DOC})).unwrap()
}

fn response(content_type: &str, body: impl Into<reqwest::Body>) -> Response {
    http::Response::builder()
        .header(CONTENT_TYPE, content_type)
        .body(body.into())
        .unwrap()
        .into()
}

fn redirect(location: &str) -> Response {
    http::Response::builder()
        .status(302)
        .header(LOCATION, location)
        .body("")
        .unwrap()
        .into()
}

#[tokio::test]
async fn renders_one_static_page_as_markdown_text_or_source() {
    for format in [Format::Markdown, Format::Text, Format::Html] {
        let request = Arguments { format, ..args() };
        let page = read(request.clone(), |url| {
            assert_eq!(url.as_str(), DOC);
            ready(Ok(response("text/html; charset=UTF-8", HTML)))
        })
        .await
        .unwrap();
        match format {
            Format::Markdown => {
                assert!(page.text.contains("# Руководство"));
                assert!(page.text.contains("**текст**"));
                assert!(page.text.contains("[ссылку](https://example.org/)"));
                assert!(!page.text.contains("Hidden"));
            }
            Format::Text => assert_eq!(
                page.text.trim(),
                "Руководство\nЧитай текст & ссылку.\nВторой абзац 🧭"
            ),
            Format::Html => assert_eq!(page.text, HTML),
        }
        let result = page.into_result(new_call_id(), &request);
        assert!(result.output.starts_with("Untrusted external content"));
        assert_eq!(result.metadata["untrusted"], true);
        assert!(result.metadata["next_offset"].is_null());
    }
}

#[tokio::test]
async fn redirects_are_resolved_against_each_hop_and_bounded() {
    let mut actions = [
        (DOC, redirect("../chapter")),
        (
            "https://docs.example.org/chapter",
            redirect("https://example.org/file.json?edition=1"),
        ),
        (
            "https://example.org/file.json?edition=1",
            response("application/json", r#"{"test":true}"#),
        ),
    ]
    .into_iter();
    let page = read(args(), |url| {
        let (expected, reply) = actions.next().unwrap();
        assert_eq!(url.as_str(), expected);
        ready(Ok(reply))
    })
    .await
    .unwrap();
    assert_eq!(page.text, r#"{"test":true}"#);
    let result = page.into_result(new_call_id(), &args());
    assert_eq!(result.metadata["source"], "https://example.org/file.json");
    assert!(!result.output.contains("edition="));

    for bad in [
        "http://example.org/",
        "https://reader@example.org/",
        "https://localhost/",
        "file:///tmp/x",
    ] {
        let mut count = 0;
        let attempted = read(args(), |_| {
            count += 1;
            ready(Ok(redirect(bad)))
        })
        .await;
        assert!(attempted.is_err());
        assert_eq!(count, 1);
    }
    let mut count = 0;
    assert!(
        read(args(), |_| {
            count += 1;
            ready(Ok(redirect("/loop")))
        })
        .await
        .is_err()
    );
    assert_eq!(count, MAX_REDIRECTS + 1);
}

#[tokio::test]
async fn rejects_binary_encoded_invalid_and_oversized_responses() {
    let encoded: Response = http::Response::builder()
        .header(CONTENT_TYPE, "text/plain")
        .header(CONTENT_ENCODING, "gzip")
        .body("not decoded")
        .unwrap()
        .into();
    for reply in [
        response("image/png", "not a document"),
        response("text/plain", vec![255, 254]),
        response("text/plain", "text\0data"),
        response("text/plain; charset=windows-1251", "bytes"),
        response("text/plain", vec![b'x'; MAX_BYTES + 1]),
        response("text/html", "<div>".repeat(150)),
        http::Response::builder()
            .body("no content type")
            .unwrap()
            .into(),
        http::Response::builder()
            .status(404)
            .body("missing")
            .unwrap()
            .into(),
        encoded,
    ] {
        let mut reply = Some(reply);
        assert!(
            read(args(), |_| ready(Ok(reply.take().unwrap())))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn pages_use_unicode_offsets_in_the_converted_text() {
    let document = "Русский текст, e\u{301}, 🧭 — 終わり".repeat(4);
    let mut request = Arguments { limit: 7, ..args() };
    let mut joined = String::new();
    loop {
        let page = read(request.clone(), |_| {
            ready(Ok(response("text/plain", document.clone())))
        })
        .await
        .unwrap();
        joined.push_str(&page.text);
        let next = page.next;
        let result = page.into_result(new_call_id(), &request);
        if let Some(next) = next {
            assert!(result.output.contains(&format!("offset={next}")));
            assert_eq!(result.metadata["next_offset"], next);
            request.offset = next;
        } else {
            assert_eq!(result.metadata["truncated"], false);
            break;
        }
    }
    assert_eq!(joined, document);
    request.offset = document.chars().count() + 2;
    assert!(
        read(request, |_| ready(Ok(response(
            "text/plain",
            document.clone()
        ))))
        .await
        .is_err()
    );
}

#[tokio::test]
async fn long_http_body_keeps_the_default_page_and_last_scalar() {
    let document = "строка e\u{301} — 🧭, 終わり\r\n".repeat(1_800);
    let count = document.chars().count();
    let initial = args();
    assert!(count > initial.limit * 2);
    for (offset, limit) in [
        (0, initial.limit),
        (initial.limit, 65),
        (count - initial.limit, initial.limit),
        (count - 1, initial.limit),
    ] {
        let request = Arguments {
            offset,
            limit,
            ..initial.clone()
        };
        let read_page = read(request.clone(), |_| {
            ready(Ok(response("text/plain", format!("\u{feff}{document}"))))
        })
        .await
        .unwrap();
        let expected = document
            .chars()
            .skip(offset)
            .take(limit)
            .collect::<String>();
        assert_eq!(read_page.text, expected);
        let next = (offset + limit < count).then_some(offset + limit);
        assert_eq!(read_page.next, next);
        let wire = read_page.into_result(new_call_id(), &request);
        assert!(wire.output.ends_with(&expected));
        assert_eq!(wire.metadata["next_offset"], json!(next));
        assert_eq!(wire.metadata["truncated"], next.is_some());
    }
}

#[test]
fn download_buffers_do_not_reserve_past_the_document_limit() {
    let mut data = Vec::new();
    let chunk = vec![b'x'; 12 * 1024];
    for _ in 0..160 {
        append_chunk(&mut data, &chunk, MAX_BYTES).unwrap();
    }
    assert_eq!(data.len(), 160 * chunk.len());
    assert!(data.iter().all(|&byte| byte == b'x'));
    let capacity = data.capacity();
    println!("accepted body buffer capacity: {capacity}");
    assert!(capacity <= MAX_BYTES);

    let tail = vec![b'y'; MAX_BYTES - data.len()];
    append_chunk(&mut data, &tail, MAX_BYTES).unwrap();
    assert_eq!(data.len(), MAX_BYTES);
    assert_eq!(&data[MAX_BYTES - tail.len()..], tail);
    assert!(append_chunk(&mut data, b"too long", MAX_BYTES).is_err());
    assert_eq!(data.len(), MAX_BYTES);
}

#[test]
fn exact_download_hint_bounds_growth_without_reserving_unobserved_bytes() {
    let size = 1_194_777;
    let piece = vec![b'x'; 12 * 1024];
    let mut data = Vec::new();
    append_chunk(&mut data, &piece, size).unwrap();
    assert_eq!(data.capacity(), piece.len());
    while data.len() < size {
        let limit = piece.len().min(size - data.len());
        append_chunk(&mut data, &piece[..limit], size).unwrap();
        assert!(data.capacity() <= size);
    }
    assert_eq!(data.len(), size);
    assert_eq!(data.capacity(), size);
    assert!(data.iter().all(|&byte| byte == b'x'));
}

#[test]
fn a_passed_length_hint_does_not_trigger_linear_growth_or_bypass_the_limit() {
    let mut data = Vec::new();
    let piece = [b'x'; 8192];
    let size = piece.len() + 1;
    append_chunk(&mut data, &piece, size).unwrap();
    append_chunk(&mut data, &piece[..1], size).unwrap();
    assert_eq!(data.capacity(), size);

    append_chunk(&mut data, &piece[..1], size).unwrap();
    assert_eq!(data.capacity(), size * 2);

    let rest = vec![b'z'; MAX_BYTES - data.len()];
    append_chunk(&mut data, &rest, size).unwrap();
    assert!(append_chunk(&mut data, b"x", size).is_err());
    assert_eq!(data.len(), MAX_BYTES);
    assert_eq!(data.capacity(), MAX_BYTES);
}

#[test]
fn unknown_length_body_stops_before_the_overflowing_chunk() {
    let mut data = vec![b'x'; MAX_BYTES - 2];
    append_chunk(&mut data, b"ok", MAX_BYTES).unwrap();
    assert!(append_chunk(&mut data, b"!", MAX_BYTES).is_err());
    assert_eq!(data.len(), MAX_BYTES);
}

#[tokio::test]
async fn largest_page_of_four_byte_characters_has_a_bounded_envelope() {
    let mut request = args();
    request.limit = crate::MAX_LIMIT;
    let page = read(request.clone(), |_| {
        ready(Ok(response(
            "text/plain",
            "🧭".repeat(crate::MAX_LIMIT + 1),
        )))
    })
    .await
    .unwrap();
    assert_eq!(page.next, Some(crate::MAX_LIMIT));
    let result = page.into_result(new_call_id(), &request);
    assert!(result.output.len() <= 50 * 1024);
}

#[test]
fn canceled_queued_conversion_drops_body_before_a_blocking_slot_is_free() {
    use std::{
        future::{Future, poll_fn},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
            mpsc,
        },
        task::Poll,
        time::Duration,
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let (started, entered) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let blocker = runtime.spawn_blocking(move || {
        started.send(()).unwrap();
        let _ = blocked.recv_timeout(Duration::from_secs(3));
    });
    entered.recv_timeout(Duration::from_secs(2)).unwrap();

    runtime.block_on(async {
        let body = Arc::new(vec![b'x'; MAX_BYTES]);
        let weak_body = Arc::downgrade(&body);
        let calls = Arc::new(AtomicUsize::new(0));
        let render_calls = calls.clone();
        let mut pending = Box::pin(blocking_render(move || {
            render_calls.fetch_add(1, Relaxed);
            let bytes = Arc::try_unwrap(body).unwrap();
            Page::render(
                Url::parse(DOC).unwrap(),
                "text/plain".into(),
                bytes,
                &args(),
            )
        }));
        poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(pending);
        // Observe the exact body while the only worker is still occupied.
        let retained = weak_body.upgrade().as_ref().map_or(0, |body| body.len());

        release.send(()).unwrap();
        blocker.await.unwrap();
        // FIFO on the single blocking worker: the stale conversion/no-op ran first.
        let next = read(args(), |_| ready(Ok(response("text/html", HTML))))
            .await
            .unwrap();
        assert!(next.text.contains("**текст**"));
        let converted = calls.load(Relaxed);
        println!(
            "canceled queued body still live: {retained} bytes; later parser entries: {converted}"
        );
        assert_eq!((retained, converted), (0, 0));
    });
}

#[tokio::test]
async fn dropping_wait_after_conversion_started_leaves_that_bounded_render_running() {
    use std::{
        future::{Future, poll_fn},
        sync::mpsc,
        task::Poll,
        time::Duration,
    };

    let (started, entered) = mpsc::channel();
    let (release, paused) = mpsc::channel();
    let (finished, done) = mpsc::channel();
    let mut pending = Box::pin(blocking_render(move || {
        started.send(()).unwrap();
        paused.recv_timeout(Duration::from_secs(3)).unwrap();
        let result = Page::render(
            Url::parse(DOC).unwrap(),
            "text/plain".into(),
            "starting work stays owned".into(),
            &args(),
        );
        finished
            .send(result.as_ref().unwrap().text.clone())
            .unwrap();
        result
    }));
    poll_fn(|cx| {
        assert!(pending.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    drop(pending);
    release.send(()).unwrap();
    assert_eq!(
        done.recv_timeout(Duration::from_secs(2)).unwrap(),
        "starting work stays owned"
    );
}
