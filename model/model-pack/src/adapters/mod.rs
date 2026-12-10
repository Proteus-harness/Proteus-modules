pub mod anthropic;
pub mod codex_auth;
pub mod config_schema;
mod context_render;
mod http_retry;
pub mod openai;
mod secrets;
#[cfg(test)]
mod stream_fallback_tests;
#[cfg(test)]
mod test_http;
mod tool_view;

pub use anthropic::*;
pub use openai::*;
mod images;

// The canonical usage DTO stores u32 counters; a larger provider count
// saturates instead of wrapping. Invalid and absent values remain unknown.
fn token_counter(value: Option<&serde_json::Value>) -> Option<u32> {
    value?
        .as_u64()
        .map(|count| u32::try_from(count).unwrap_or(u32::MAX))
}

// Catalog labels are presentation only; a provider can omit a useful name.
fn usable_catalog_label(label: &str) -> bool {
    !label.trim().is_empty()
}
