use serde_json::Value;

use crate::{adapters::token_counter, model_standard::TokenUsage};

/// Anthropic reports cumulative counters in SSE events. A delta may omit
/// input/cache counters, so only fields present in that event replace state.
#[derive(Default)]
pub(super) struct AnthropicUsage {
    input: Option<u32>,
    output: Option<u32>,
    cache_creation: Option<u32>,
    cache_read: Option<u32>,
}

impl AnthropicUsage {
    pub(super) fn merge_from(&mut self, envelope: &Value) {
        let Some(usage) = envelope.get("usage") else {
            return;
        };
        let read = |key: &str| token_counter(usage.get(key));
        self.input = read("input_tokens").or(self.input);
        self.output = read("output_tokens").or(self.output);
        self.cache_creation = read("cache_creation_input_tokens").or(self.cache_creation);
        self.cache_read = read("cache_read_input_tokens").or(self.cache_read);
    }

    pub(super) fn into_token_usage(self) -> Option<TokenUsage> {
        let input = self.input?;
        let output = self.output?;
        Some(
            TokenUsage::new(
                input
                    .saturating_add(self.cache_creation.unwrap_or(0))
                    .saturating_add(self.cache_read.unwrap_or(0)),
                output,
            )
            .with_cache_creation_input_tokens(self.cache_creation)
            .with_cached_input_tokens(self.cache_read),
        )
    }
}
