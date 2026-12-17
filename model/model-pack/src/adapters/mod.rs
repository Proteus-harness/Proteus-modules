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

#[derive(Clone, Copy)]
pub(crate) enum Implementation {
    OpenAi,
    Compatible,
    Codex,
    Anthropic,
    OpenCodeGo,
    Fake,
}

impl Implementation {
    pub(crate) const CHOICES: [(&'static str, &'static str, Self); 6] = [
        ("openai", "OpenAI API", Self::OpenAi),
        (
            "openai_compatible",
            "OpenAI-совместимый API",
            Self::Compatible,
        ),
        ("openai_codex", "Подписка ChatGPT", Self::Codex),
        ("anthropic", "Anthropic API", Self::Anthropic),
        ("opencode_go", "OpenCode Go", Self::OpenCodeGo),
        ("fake", "Тестовая модель", Self::Fake),
    ];

    pub(crate) fn find(id: &str) -> Option<(&'static str, Self)> {
        Self::CHOICES
            .into_iter()
            .find_map(|(name, title, implementation)| {
                (name == id).then_some((title, implementation))
            })
    }
}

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
