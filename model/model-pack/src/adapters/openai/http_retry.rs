//! HTTP request retries from Codex 67cc3c3: model-provider-info and
//! codex-client/retry.rs. The accepted response body/stream is outside this loop.
use std::time::Duration;

use rand::Rng;
use serde_json::Value;

#[derive(Debug, Clone)]
pub(super) struct RequestRetry {
    max_retries: u64,
}

impl RequestRetry {
    pub(super) fn from_config(config: &Value) -> anyhow::Result<Self> {
        let max_retries = super::REQUEST_MAX_RETRIES.read(config)?.min(100);
        Ok(Self { max_retries })
    }

    pub(super) async fn send<F>(&self, mut build: F) -> Result<reqwest::Response, reqwest::Error>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        // Each phase retries one immutable request. JSON bodies are reusable
        // reqwest bytes: keep the encoding, not another copy of the payload.
        // Auth refresh remains outside this phase. Streaming bodies cannot be
        // cloned and keep the existing per-attempt builder path.
        let mut next = build();
        let template = if self.max_retries > 0 {
            next.try_clone()
        } else {
            None
        };
        let mut attempt = 0;
        loop {
            // Building is not a transport operation. Invalid URL/headers/body
            // must fail immediately, before entering the network retry path.
            let (client, request) = next.build_split();
            let response = client.execute(request?).await;
            let retryable = match &response {
                Ok(response) => response.status().is_server_error(),
                Err(_) => true,
            };
            if !retryable || attempt >= self.max_retries {
                // Preserve the final HTTP status and body for typed provider
                // error decoding; do not replace it with a generic retry error.
                return response;
            }
            attempt += 1;
            let delay = match &response {
                Err(err) if err.is_connect() || err.is_timeout() => reconnect_delay(attempt),
                _ => backoff(attempt),
            };
            drop(response);
            // The caller owns the model deadline and cancellation. Dropping
            // this future cancels both the request and this backoff sleep.
            tokio::time::sleep(delay).await;
            next = template
                .as_ref()
                .and_then(reqwest::RequestBuilder::try_clone)
                .unwrap_or_else(&mut build);
        }
    }
}

// A local proxy can refuse CONNECT immediately while the VPN is switching.
// Keep a fast first probe but allow 90 s in the default five retries. This
// replaces (not nests) the short 5xx backoff and never replays an open stream.
fn reconnect_delay(attempt: u64) -> Duration {
    Duration::from_secs(match attempt {
        1 => 2,
        2 => 8,
        3 => 20,
        _ => 30,
    })
}

fn backoff(attempt: u64) -> Duration {
    // A configured retry budget of up to 100 must not turn a single
    // sleep into hours of apparent inactivity. Keep jitter at the cap.
    let raw = (200u64 << attempt.saturating_sub(1).min(7)).min(15_000);
    let jitter: f64 = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((raw as f64 * jitter) as u64)
}

#[cfg(test)]
#[path = "http_retry_tests.rs"]
mod tests;
