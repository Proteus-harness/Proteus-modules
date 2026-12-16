//! Retain only a running digest, never a second copy of the conversation.
use crate::model_standard::CanonicalModelResponse;
use anyhow::Result;
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};

struct Hash(Context);
impl std::io::Write for Hash {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Hash {
    fn push(&mut self, item: &Value) -> Result<()> {
        serde_json::to_writer(&mut *self, item)?;
        self.0.update(&[0]); // literal NUL cannot occur in JSON
        Ok(())
    }
}
pub(super) struct Prefix {
    hash: Hash,
    count: usize,
    response_id: String,
}

impl Prefix {
    pub fn build(body: &Value, previous: Option<Self>) -> Result<(Self, Option<Value>)> {
        let mut hash = Hash(Context::new(&SHA256));
        let items = body["input"].as_array().expect("Responses input array");
        for (key, v) in body.as_object().unwrap() {
            if key != "input" {
                hash.0.update(key.as_bytes());
                hash.0.update(&[0]);
                // The turn ID is correlation metadata, not conversation identity.
                // Always send its new value. Every other field stays in the proof.
                if key == "client_metadata" && v.get("turn_id").is_some() {
                    let mut metadata = v.clone();
                    metadata.as_object_mut().unwrap().remove("turn_id");
                    hash.push(&metadata)?;
                } else {
                    hash.push(v)?;
                }
            }
        }
        let mut delta = None;
        for (i, item) in items.iter().enumerate() {
            if let Some(prev) = &previous
                && i == prev.count
                && hash.0.clone().finish().as_ref() == prev.hash.0.clone().finish().as_ref()
            {
                let mut map = serde_json::Map::new();
                for (key, v) in body.as_object().unwrap() {
                    if key != "input" {
                        map.insert(key.clone(), v.clone());
                    }
                }
                map.insert("input".into(), Value::Array(items[i..].to_vec()));
                map.insert("previous_response_id".into(), json!(prev.response_id));
                delta = Some(Value::Object(map));
            }
            hash.push(item)?;
        }
        Ok((
            Self {
                hash,
                count: items.len(),
                response_id: String::new(),
            },
            delta,
        ))
    }

    pub fn completed(mut self, response: &CanonicalModelResponse) -> Option<Self> {
        let metadata = &response.provider_metadata;
        self.response_id = metadata["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512)?
            .to_owned();
        let output = metadata["output"].as_array()?;
        if output.is_empty()
            || !output.iter().all(|item| {
                matches!(
                    item["type"].as_str(),
                    Some(
                        "message"
                            | "function_call"
                            | "custom_tool_call"
                            | "reasoning"
                            | "reasoning_deadline"
                            | "current_time_reminder"
                            | "clock_call"
                            | "clock_call_output"
                    )
                )
            })
        {
            return None;
        }
        // The next input re-encodes canonical messages (including encrypted
        // reasoning and raw tool arguments), not the provider's output envelopes.
        let items = super::super::request::to_openai_input(
            &mut response.messages.clone(),
            true,
            true,
            true,
            false,
        )
        .ok()?;
        if items.len() != output.len() {
            return None;
        }
        for item in items {
            self.hash.push(&item).ok()?;
            self.count += 1;
        }
        Some(self)
    }
}
