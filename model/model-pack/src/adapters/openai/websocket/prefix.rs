//! Retain only a running digest, never a second copy of the conversation.
use crate::model_standard::CanonicalModelResponse;
use anyhow::Result;
use blake3::Hasher;
use serde_json::{Value, json};

// This digest never leaves the socket. Frame values by type and length,
// including object keys, so large strings can be hashed directly without
// JSON escaping. No message or attachment is trusted by ID alone.
struct Hash(Hasher);
impl Hash {
    fn field(&mut self, tag: u8, bytes: &[u8]) {
        self.0.update(&[tag]);
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }
    fn push(&mut self, item: &Value) {
        match item {
            Value::Null => {
                self.0.update(b"n");
            }
            Value::Bool(b) => {
                self.0.update(&[b'b', u8::from(*b)]);
            }
            Value::Number(n) => self.field(b'd', n.to_string().as_bytes()),
            Value::String(s) => self.field(b's', s.as_bytes()),
            Value::Array(items) => {
                self.0.update(b"a");
                self.0.update(&(items.len() as u64).to_le_bytes());
                for item in items {
                    self.push(item);
                }
            }
            Value::Object(map) => {
                self.0.update(b"o");
                self.0.update(&(map.len() as u64).to_le_bytes());
                for (k, v) in map {
                    self.field(b'k', k.as_bytes());
                    self.push(v);
                }
            }
        }
    }
}

pub(super) struct Prefix {
    hash: Hash,
    count: usize,
    response_id: String,
}

impl Prefix {
    pub fn build(body: &Value, previous: Option<Self>) -> Result<(Self, Option<Value>)> {
        let mut hash = Hash(Hasher::new());
        let items = body["input"].as_array().expect("Responses input array");
        for (key, v) in body.as_object().unwrap() {
            if key != "input" {
                hash.field(b'p', key.as_bytes());
                // The turn ID is correlation metadata, not conversation identity.
                // Always send its new value. Every other field stays in the proof.
                if key == "client_metadata" && v.get("turn_id").is_some() {
                    let mut metadata = v.clone();
                    metadata.as_object_mut().unwrap().remove("turn_id");
                    hash.push(&metadata);
                } else {
                    hash.push(v);
                }
            }
        }
        let mut delta = None;
        for (i, item) in items.iter().enumerate() {
            if let Some(prev) = &previous
                && i == prev.count
                && hash.0.finalize() == prev.hash.0.finalize()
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
            hash.push(item);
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

    pub fn completed(mut self, response: &mut CanonicalModelResponse) -> Option<Self> {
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
        // Retain the original messages for delivery, without a deep clone.
        let items = super::super::request::to_openai_input(
            &mut response.messages,
            true,
            true,
            true,
            true,
        )
        .ok()?;
        if items.len() != output.len() {
            return None;
        }
        for item in items {
            self.hash.push(&item);
            self.count += 1;
        }
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_prefix_distinguishes_types_boundaries_and_nested_content() {
        let mut digests = std::collections::HashSet::new();
        for value in [
            json!(null),
            json!(false),
            json!("false"),
            json!(0),
            json!("0"),
            json!(["a", "bc"]),
            json!(["ab", "c"]),
            json!(["a\u{0}bc"]),
            json!({"a":"bc"}),
            json!({"ab":"c"}),
            json!([["ab"], "c"]),
            json!({"id":"same","image":{"data":"abc"}}),
            json!({"id":"same","image":{"data":"abd"}}),
        ] {
            let mut hash = Hash(Hasher::new());
            hash.push(&value);
            assert!(digests.insert(hash.0.finalize()));
        }
    }
}
