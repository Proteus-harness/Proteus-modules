//! A reasoning signature belongs to the model route that issued it. In particular,
//! an OpenAI-compatible gateway need not issue OpenAI-compatible encrypted items.
use super::{ModelRef, ProcessModelTerminal, Provider};
use crate::model_standard::{CanonicalMessage, CanonicalPart, ContentPart};
use serde_json::Value;

const SOURCE: &str = "proteus.reasoning_origin.v1";

pub(super) struct Origin(String);

fn signed(part: &CanonicalPart) -> bool {
    matches!(
        part.payload,
        ContentPart::Reasoning {
            signature: Some(_),
            ..
        }
    )
}

impl Origin {
    pub(super) fn new(provider: &Provider, model: &ModelRef) -> Self {
        let endpoint = match provider {
            Provider::Responses(client) => client.base_url.as_str(),
            Provider::Messages(client) => client.base_url.as_str(),
            Provider::Fake(_) => "",
        };
        // Keep URLs (which can contain private configuration) out of history.
        // A gateway may route different models to entirely different backends.
        let route = serde_json::to_vec(&(provider.model().id(), endpoint, model))
            .expect("model route consists of strings");
        Self(blake3::hash(&route).to_hex().to_string())
    }

    pub(super) fn prepare(&self, messages: &mut Vec<CanonicalMessage>) {
        // Only change the worker's outgoing copy. Old conversations have no
        // origin marker, so their signed items cannot be attributed safely.
        messages.retain_mut(|message| {
            if message.metadata[SOURCE].as_str() == Some(self.0.as_str())
                || !message.parts.iter().any(signed)
            {
                return true;
            }
            message.parts.retain(|part| !signed(part));
            !message.parts.is_empty()
        });
    }

    pub(super) fn record(&self, message: &mut CanonicalMessage) {
        if message.parts.iter().any(signed)
            && (message.metadata.is_null() || message.metadata.is_object())
        {
            message.metadata[SOURCE] = Value::String(self.0.clone());
        }
    }

    // The streamed prefix and its authoritative terminal copy must agree,
    // including when the provider fails after emitting a completed item.
    pub(super) fn record_terminal(&self, terminal: &mut ProcessModelTerminal) {
        let messages = match terminal {
            ProcessModelTerminal::Response { response } => &mut response.messages,
            ProcessModelTerminal::StreamError { failure }
            | ProcessModelTerminal::RequestError { failure } => &mut failure.completed_messages,
        };
        for message in messages {
            self.record(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_standard::{MessageRole, ModelFailure};
    use serde_json::json;

    fn private_item() -> ContentPart {
        ContentPart::Reasoning {
            text: "summary".into(),
            signature: Some("provider-owned".into()),
        }
    }

    #[test]
    fn old_messages_lose_only_unattributed_signed_parts_in_the_outgoing_copy() {
        let mixed = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                private_item(),
                ContentPart::Text {
                    text: "visible".into(),
                },
                ContentPart::Reasoning {
                    text: "unsigned".into(),
                    signature: None,
                },
                ContentPart::Opaque {
                    format: "openai.responses.compaction.v1".into(),
                    data: json!({"type":"compaction","encrypted_content":"checkpoint"}),
                },
            ],
        );
        let stored = vec![
            CanonicalMessage::new(MessageRole::Assistant, vec![private_item()]),
            mixed.clone(),
        ];
        let mut outgoing = stored.clone();
        Origin("active".into()).prepare(&mut outgoing);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].id, mixed.id);
        assert_eq!(outgoing[0].parts.as_slice(), &mixed.parts[1..]);
        assert_eq!(stored[1].parts.len(), 4);
    }

    #[tokio::test]
    async fn only_the_original_provider_endpoint_and_model_replay_after_restart() {
        let origin = |alias: &str, endpoint: &str, model: &str| {
            let provider =
                crate::module::build("openai_compatible", &json!({"base_url":endpoint})).unwrap();
            Origin::new(&provider, &ModelRef::new(alias, model))
        };
        let url = "http://127.0.0.1:1234/private";
        let mut message = CanonicalMessage::new(MessageRole::Assistant, vec![private_item()])
            .with_metadata(json!({"other": 1}));
        origin("a", url, "one").record(&mut message);
        assert_eq!(message.metadata["other"], 1);
        let stored = serde_json::to_string(&vec![message.clone()]).unwrap();
        assert!(!stored.contains(url));
        for foreign in [
            origin("b", url, "one"),
            origin("a", url, "two"),
            origin("a", "http://127.0.0.1:1234/other", "one"),
        ] {
            let mut history = serde_json::from_str(&stored).unwrap();
            foreign.prepare(&mut history);
            assert!(history.is_empty());
        }
        let mut history = serde_json::from_str(&stored).unwrap();
        origin("a", url, "one").prepare(&mut history);
        assert_eq!(history, [message]);
    }

    #[test]
    fn failure_preserves_the_same_source_as_the_streamed_prefix() {
        let source = Origin("active".into());
        let mut progress = CanonicalMessage::new(MessageRole::Assistant, vec![private_item()]);
        let failure =
            ModelFailure::other("disconnect").with_completed_messages(vec![progress.clone()]);
        source.record(&mut progress);
        for mut terminal in [
            ProcessModelTerminal::RequestError {
                failure: failure.clone(),
            },
            ProcessModelTerminal::StreamError { failure },
        ] {
            source.record_terminal(&mut terminal);
            let (ProcessModelTerminal::RequestError { failure }
            | ProcessModelTerminal::StreamError { failure }) = terminal
            else {
                unreachable!()
            };
            assert_eq!(failure.completed_messages, [progress.clone()]);
        }
    }
}
