pub mod anthropic;
pub mod codex_auth;
pub mod config_schema;
mod context_render;
mod http_retry;
pub mod openai;
mod secrets;
mod sse;
#[cfg(test)]
mod stream_fallback_tests;
#[cfg(test)]
mod test_http;

pub use anthropic::*;
pub use openai::*;
mod images;

// Cache hints are optional provider metadata, not required config fields.
fn cache_hint_enabled(value: Option<&serde_json::Value>) -> bool {
    value.and_then(serde_json::Value::as_bool).unwrap_or(true)
}

fn cache_hint_text(value: Option<&serde_json::Value>) -> Option<String> {
    value?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

// The canonical usage DTO stores u32 counters; a larger provider count
// saturates instead of wrapping. Invalid and absent values remain unknown.
fn token_counter(value: Option<&serde_json::Value>) -> Option<u32> {
    value?
        .as_u64()
        .map(|count| u32::try_from(count).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod test_images;
