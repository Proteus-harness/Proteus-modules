use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use std::{sync::OnceLock, time::Duration};

use crate::model_standard::{ModelFailure, ModelFailureKind};

const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

pub(super) async fn ensure_success(mut response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }

    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        let remaining = MAX_ERROR_BODY_BYTES - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    Err(anyhow::Error::new(failure_from_http_error_body(
        status, &body,
    )))
}

fn failure_from_http_error_body(status: reqwest::StatusCode, body: &[u8]) -> ModelFailure {
    let parsed = serde_json::from_slice(body).unwrap_or(Value::Null);
    let mut failure = failure_from_error_value(&parsed["error"], || {
        format!(
            "OpenAI API error {status}: {}",
            String::from_utf8_lossy(body)
        )
    });
    // The provider's bounded HTTP retry has finished. Codex's sampling loop
    // still treats InternalServerError as retryable, with its own budget.
    if status == reqwest::StatusCode::INTERNAL_SERVER_ERROR {
        failure.kind = retryable(None);
    }
    failure
}

fn retryable(retry_delay_ms: Option<u64>) -> ModelFailureKind {
    ModelFailureKind::Retryable { retry_delay_ms }
}

fn failure_from_error_value(
    error: &Value,
    fallback_message: impl FnOnce() -> String,
) -> ModelFailure {
    let message = error["message"]
        .as_str()
        .map_or_else(fallback_message, str::to_owned);
    let kind = match error["code"].as_str() {
        Some("context_length_exceeded") => ModelFailureKind::ContextWindowExceeded,
        _ => ModelFailureKind::Other,
    };
    ModelFailure::new(kind, message)
}

pub(super) fn incomplete_response_message(response: &Value) -> String {
    let reason = response["incomplete_details"]["reason"]
        .as_str()
        .unwrap_or("unknown");
    format!("Incomplete response returned, reason: {reason}")
}

pub(super) fn failure_from_sse_error(
    payload: &Value,
    fallback_message: impl Into<String>,
) -> ModelFailure {
    failure_from_error_value(payload.get("error").unwrap_or(payload), || {
        fallback_message.into()
    })
}

pub(super) fn failure_from_sse_failed(
    payload: &Value,
    fallback_message: impl Into<String>,
) -> ModelFailure {
    use ModelFailureKind::ContextWindowExceeded;

    let Ok(error) = FailedResponseError::deserialize(&payload["response"]["error"]) else {
        return ModelFailure::new(retryable(None), fallback_message);
    };
    // This is the pinned Responses failure classification, not the HTTP/error
    // event classification. Unknown response.failed causes are transient.
    let message = error.message.unwrap_or_default();
    let policy_error = |fallback| {
        let provided = error.message.filter(|m| !m.trim().is_empty());
        ModelFailure::other(provided.unwrap_or(fallback))
    };
    match error.code {
        Some("context_length_exceeded") => ModelFailure::new(ContextWindowExceeded, message),
        Some("cyber_policy") => {
            policy_error("This request has been flagged for possible cybersecurity risk.")
        }
        Some("misalignment_policy_violation") => {
            policy_error("This request was blocked due to a misalignment policy violation.")
        }
        Some("invalid_prompt" | "bio_policy") => {
            ModelFailure::other(error.message.unwrap_or("Invalid request."))
        }
        Some(
            "insufficient_quota" | "usage_not_included" | "server_is_overloaded" | "slow_down",
        ) => ModelFailure::other(message),
        Some("rate_limit_exceeded") => {
            let delay = error.message.and_then(retry_delay_ms);
            ModelFailure::new(retryable(delay), message)
        }
        _ => ModelFailure::new(retryable(None), message),
    }
}

// Validate the same fields as the pinned parser, borrowing strings from the event.
#[derive(Deserialize)]
#[allow(dead_code)]
#[serde(bound(deserialize = "'de: 'a"))]
struct FailedResponseError<'a> {
    r#type: Option<&'a str>,
    code: Option<&'a str>,
    message: Option<&'a str>,
    plan_type: Option<&'a str>,
    resets_at: Option<i64>,
    // Preserve the envelope field without cloning its already-parsed JSON subtree.
    misalignment: Option<serde::de::IgnoredAny>,
}

fn retry_delay_ms(message: &str) -> Option<u64> {
    static RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        regex_lite::Regex::new(r"(?i)try again in\s*(\d+(?:\.\d+)?)\s*(s|ms|seconds?)")
            .expect("valid pinned rate-limit regex")
    });
    let captures = regex.captures(message)?;
    let value = captures.get(1)?.as_str().parse::<f64>().ok()?;
    // The pinned pattern only accepts milliseconds and seconds.
    let delay = if captures.get(2)?.as_str().eq_ignore_ascii_case("ms") {
        Duration::from_millis(value as u64)
    } else {
        Duration::try_from_secs_f64(value).ok()?
    };
    // Canonical advice is whole milliseconds; unrepresentable values cannot
    // be carried across the process boundary.
    delay.as_millis().try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_documented_openai_error_code_is_actionable() {
        let context = failure_from_error_value(
            &serde_json::json!({"code": "context_length_exceeded", "message": "too long"}),
            || "fallback".to_owned(),
        );
        assert_eq!(context.kind, ModelFailureKind::ContextWindowExceeded);

        let arbitrary = failure_from_error_value(
            &serde_json::json!({"code": "rate_limit_exceeded", "message": "slow down"}),
            || "fallback".to_owned(),
        );
        assert_eq!(arbitrary.kind, ModelFailureKind::Other);
    }

    #[test]
    fn failed_responses_preserve_pinned_terminal_causes_and_retry_advice() {
        for (code, message, expected) in [
            (
                "context_length_exceeded",
                "full",
                ModelFailureKind::ContextWindowExceeded,
            ),
            ("insufficient_quota", "quota", ModelFailureKind::Other),
            ("usage_not_included", "quota", ModelFailureKind::Other),
            ("cyber_policy", "policy", ModelFailureKind::Other),
            (
                "misalignment_policy_violation",
                "policy",
                ModelFailureKind::Other,
            ),
            ("invalid_prompt", "request", ModelFailureKind::Other),
            ("bio_policy", "request", ModelFailureKind::Other),
            ("server_is_overloaded", "overload", ModelFailureKind::Other),
            ("slow_down", "overload", ModelFailureKind::Other),
            (
                "server_error",
                "Try again in 5s",
                ModelFailureKind::Retryable {
                    retry_delay_ms: None,
                },
            ),
            (
                "rate_limit_exceeded",
                "Try again in 11.054s.",
                ModelFailureKind::Retryable {
                    retry_delay_ms: Some(11054),
                },
            ),
            (
                "rate_limit_exceeded",
                "Please TRY AGAIN IN 150ms.",
                ModelFailureKind::Retryable {
                    retry_delay_ms: Some(150),
                },
            ),
            (
                "rate_limit_exceeded",
                "Try again in 0 seconds.",
                ModelFailureKind::Retryable {
                    retry_delay_ms: Some(0),
                },
            ),
            (
                "rate_limit_exceeded",
                "No advice",
                ModelFailureKind::Retryable {
                    retry_delay_ms: None,
                },
            ),
        ] {
            let failure = failure_from_sse_failed(
                &serde_json::json!({"response": {
                    "error": {"code": code, "message": message}
                }}),
                "fallback",
            );
            assert_eq!(failure.kind, expected, "{code}: {message}");
            assert_eq!(failure.message, message);
        }
        for payload in [
            serde_json::json!({}),
            serde_json::json!({"response": {"error": null}}),
            serde_json::json!({"response": {"error": {"code": "insufficient_quota", "message": 1}}}),
        ] {
            let failure = failure_from_sse_failed(&payload, "response.failed event received");
            assert_eq!(
                failure.kind,
                ModelFailureKind::Retryable {
                    retry_delay_ms: None
                }
            );
            assert_eq!(failure.message, "response.failed event received");
        }
    }
}
