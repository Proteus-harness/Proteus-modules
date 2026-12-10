use crate::model_standard::{FinishReason, ModelFailure, ModelFailureKind};

/// Provider spelling is only a discriminator. Keep the original batch response
/// as metadata, but never retain the wire string just to finish an SSE stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopReason {
    Stop,
    ToolUse,
    MaxTokens,
    ContextWindow,
    Unknown,
}

impl StopReason {
    pub(super) fn parse(raw: &str) -> Self {
        match raw {
            "end_turn" | "stop_sequence" => Self::Stop,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "model_context_window_exceeded" => Self::ContextWindow,
            _ => Self::Unknown,
        }
    }

    pub(super) fn finish_reason(self) -> FinishReason {
        match self {
            Self::Stop => FinishReason::Stop,
            Self::ToolUse => FinishReason::ToolCalls,
            Self::MaxTokens | Self::ContextWindow => FinishReason::Length,
            Self::Unknown => FinishReason::Unknown,
        }
    }

    pub(super) fn context_window_failure(
        self,
        status: reqwest::StatusCode,
    ) -> Option<ModelFailure> {
        (self == Self::ContextWindow && status == reqwest::StatusCode::OK).then(|| {
            ModelFailure::new(
                ModelFailureKind::ContextWindowExceeded,
                "Anthropic response filled the model context window before finishing the turn",
            )
        })
    }
}
