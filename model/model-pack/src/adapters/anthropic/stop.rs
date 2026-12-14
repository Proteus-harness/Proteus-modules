use crate::model_standard::{FinishReason, ModelFailure, ModelFailureKind};

/// Only the exact HTTP 200 context stop is not an ordinary finish.
/// Delay the failure until message_stop or batch content validation.
#[derive(Clone)]
pub(super) enum StopReason {
    Finish(FinishReason),
    ContextWindow,
}

impl StopReason {
    pub(super) fn parse(raw: &str, status: reqwest::StatusCode) -> Self {
        Self::Finish(match raw {
            "end_turn" | "stop_sequence" => FinishReason::Stop,
            "tool_use" => FinishReason::ToolCalls,
            "max_tokens" => FinishReason::Length,
            "model_context_window_exceeded" => {
                if status == reqwest::StatusCode::OK {
                    return Self::ContextWindow;
                }
                FinishReason::Length
            }
            _ => FinishReason::Unknown,
        })
    }
}

pub(super) fn context_window_failure() -> ModelFailure {
    ModelFailure::new(
        ModelFailureKind::ContextWindowExceeded,
        "Anthropic response filled the model context window before finishing the turn",
    )
}
