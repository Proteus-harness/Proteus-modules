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

#[test]
fn unknown_length_body_stops_before_the_overflowing_chunk() {
    let mut data = vec![b'x'; MAX_BYTES - 2];
    append_chunk(&mut data, b"ok").unwrap();
    assert!(append_chunk(&mut data, b"!").is_err());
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
