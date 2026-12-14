//! Keep the existing SSE decoder, but avoid its per-line copies of large unread tails.
use eventsource_stream::{Event, EventStreamError, Eventsource};
use futures_util::{Stream, StreamExt, stream};
use std::task::{Poll, ready};

// Move strings out of disposable frames. Interpretation stays with each provider.
pub(super) fn take_string(frame: &mut serde_json::Value, key: &str) -> Option<String> {
    match frame.get_mut(key)?.take() {
        serde_json::Value::String(text) => Some(text),
        _ => None,
    }
}

pub(super) fn events(
    response: reqwest::Response,
) -> impl Stream<Item = Result<Event, EventStreamError<reqwest::Error>>> + Unpin {
    let mut source = response.bytes_stream();
    let mut pending = None;
    let mut retained = 0;
    stream::poll_fn(move |cx| {
        let mut bytes = match pending.take() {
            Some(bytes) => bytes,
            None => match ready!(source.poll_next_unpin(cx)) {
                Some(Ok(bytes)) => {
                    retained = 0;
                    bytes
                }
                other => return Poll::Ready(other),
            },
        };
        let end = piece_len(&bytes);
        if end == bytes.len() {
            return Poll::Ready(Some(Ok(bytes)));
        }
        let piece = bytes.split_to(end);
        // Detach the unread suffix before yielding. Repack as it shrinks so
        // a slow reader cannot pin the transport allocation or a large prefix.
        if retained == 0 || bytes.len() <= retained / 2 {
            bytes = bytes.to_vec().into();
            retained = bytes.len();
        }
        pending = Some(bytes);
        Poll::Ready(Some(Ok(piece)))
    })
    .eventsource()
}

// Only split an already received batch after LF, never inside UTF-8 or CRLF.
// These thresholds are not protocol limits: other chunks pass through intact.
fn piece_len(bytes: &[u8]) -> usize {
    const TARGET: usize = 1024;
    const MAX_BATCH: usize = 512 * 1024;
    if bytes.len() <= TARGET || bytes.len() > MAX_BATCH {
        return bytes.len();
    }
    bytes[TARGET - 1..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |i| TARGET + i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;

    #[tokio::test]
    async fn batched_events_keep_fields_and_do_not_complete_an_unfinished_tail() {
        let row = "id: a\r\nretry: 123\r\nevent: update\r\ndata: α\r\ndata: 🦀\r\n\r\n";
        let body = format!("{}data: final\n\ndata: unfinished", row.repeat(100));
        assert!(piece_len(body.as_bytes()) < body.len());
        let (url, server) =
            crate::adapters::test_http::server(vec![(200, "text/event-stream", body)]).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut events = events(http.get(url).send().await.unwrap());
        for _ in 0..100 {
            let event = events.next().await.unwrap().unwrap();
            assert_eq!(event.event, "update");
            assert_eq!(event.data, "α\n🦀");
            assert_eq!(event.retry, Some(Duration::from_millis(123)));
        }
        let last = events.next().await.unwrap().unwrap();
        assert_eq!(last.id, "a");
        assert_eq!(last.data, "final");
        assert!(events.next().await.is_none());
        assert_eq!(server.await.unwrap().len(), 1);
    }
}
