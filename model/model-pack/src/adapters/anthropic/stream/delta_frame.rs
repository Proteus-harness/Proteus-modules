use std::{fmt, marker::PhantomData};

use serde::{
    Deserialize, Deserializer,
    de::{
        DeserializeSeed, Error, MapAccess, SeqAccess, Visitor,
        value::{BorrowedStrDeserializer, MapAccessDeserializer},
    },
};
use serde_json::Value;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DeltaFrame {
    pub index: usize,
    pub delta: Option<BlockDelta>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BlockDelta {
    Text(String),
    Thinking(String),
    Signature(String),
    ToolInput(String),
}

impl DeltaFrame {
    pub(super) fn parse(data: &str) -> serde_json::Result<Self> {
        serde_json::from_str::<ProjectedObject<Self>>(data).map(|frame| frame.0)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum FrameKey {
    Index,
    Delta,
    #[serde(rename = "$serde_json::private::RawValue")]
    RawValue,
    #[serde(rename = "$serde_json::private::Number")]
    Number,
    #[serde(other)]
    Other,
}

impl ProjectObject for DeltaFrame {
    fn project<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut frame = Self::default();
        let mut first = true;
        while let Some(key) = map.next_key()? {
            // Assign on every occurrence, including valid but irrelevant
            // values, to retain Value's last-wins duplicate-key behavior.
            match key {
                FrameKey::Index => {
                    frame.index = map.next_value::<Value>()?.as_u64().unwrap_or(0) as usize;
                }
                FrameKey::Delta => {
                    let ProjectedObject(payload) = map.next_value()?;
                    frame.delta = Payload::into_delta(payload);
                }
                FrameKey::RawValue | FrameKey::Number if first => {
                    let special = if matches!(key, FrameKey::RawValue) {
                        RAW_VALUE_KEY
                    } else {
                        NUMBER_KEY
                    };
                    let mut value = read_private_map(special, map)?;
                    let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let delta = value
                        .get_mut("delta")
                        .and_then(|value| Payload::from_value(value).into_delta());
                    return Ok(Self { index, delta });
                }
                FrameKey::RawValue | FrameKey::Number | FrameKey::Other => {
                    // Value, not IgnoredAny: validate even unused numbers,
                    // unicode and depth just as the original JSON parse did.
                    let _: Value = map.next_value()?;
                }
            }
            first = false;
        }
        Ok(frame)
    }
}

#[derive(Default)]
struct Payload {
    kind: Value,
    text: Option<String>,
    thinking: Option<String>,
    signature: Option<String>,
    partial_json: Option<String>,
}

impl Payload {
    fn from_value(value: &mut Value) -> Self {
        let mut take = |key| value.get_mut(key).map_or(Value::Null, Value::take);
        Self {
            kind: take("type"),
            text: as_string(take("text")),
            thinking: as_string(take("thinking")),
            signature: as_string(take("signature")),
            partial_json: as_string(take("partial_json")),
        }
    }

    fn into_delta(self) -> Option<BlockDelta> {
        match self.kind.as_str() {
            Some("text_delta") => Some(BlockDelta::Text(self.text.unwrap_or_default())),
            Some("thinking_delta") => self.thinking.map(BlockDelta::Thinking),
            Some("signature_delta") => self.signature.map(BlockDelta::Signature),
            Some("input_json_delta") => self.partial_json.map(BlockDelta::ToolInput),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum PayloadKey {
    Type,
    Text,
    Thinking,
    Signature,
    PartialJson,
    #[serde(rename = "$serde_json::private::RawValue")]
    RawValue,
    #[serde(rename = "$serde_json::private::Number")]
    Number,
    #[serde(other)]
    Other,
}

fn as_string(value: Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

impl ProjectObject for Payload {
    fn project<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut payload = Self::default();
        let mut first = true;
        while let Some(key) = map.next_key()? {
            match key {
                PayloadKey::Type => payload.kind = map.next_value()?,
                PayloadKey::Text => payload.text = as_string(map.next_value()?),
                PayloadKey::Thinking => payload.thinking = as_string(map.next_value()?),
                PayloadKey::Signature => payload.signature = as_string(map.next_value()?),
                PayloadKey::PartialJson => payload.partial_json = as_string(map.next_value()?),
                PayloadKey::RawValue | PayloadKey::Number if first => {
                    let special = if matches!(key, PayloadKey::RawValue) {
                        RAW_VALUE_KEY
                    } else {
                        NUMBER_KEY
                    };
                    return read_private_map(special, map)
                        .map(|mut value| Self::from_value(&mut value));
                }
                PayloadKey::RawValue | PayloadKey::Number | PayloadKey::Other => {
                    let _: Value = map.next_value()?;
                }
            }
            first = false;
        }
        Ok(payload)
    }
}

const RAW_VALUE_KEY: &str = "$serde_json::private::RawValue";
const NUMBER_KEY: &str = "$serde_json::private::Number";

// Value recognizes these private keys only in the initial position. Replay
// that one key to its own visitor without reparsing any bytes or making our
// decoder depend on serde_json features selected elsewhere in the workspace.
fn read_private_map<'de, A: MapAccess<'de>>(key: &'static str, map: A) -> Result<Value, A::Error> {
    Value::deserialize(MapAccessDeserializer::new(FirstKey {
        key: Some(key),
        map,
    }))
}

struct FirstKey<A> {
    key: Option<&'static str>,
    map: A,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for FirstKey<A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        match self.key.take() {
            Some(key) => seed
                .deserialize(BorrowedStrDeserializer::new(key))
                .map(Some),
            None => self.map.next_key_seed(seed),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        self.map.next_value_seed(seed)
    }
}

// Scalars and arrays have no object fields. Validate their contents once
// rather than rejecting an otherwise valid frame and parsing it again.
trait ProjectObject: Default {
    fn project<'de, A: MapAccess<'de>>(map: A) -> Result<Self, A::Error>;
}

struct ProjectedObject<T>(T);

impl<'de, T: ProjectObject> Deserialize<'de> for ProjectedObject<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(ObjectVisitor(PhantomData))
    }
}

struct ObjectVisitor<T>(PhantomData<T>);

impl<'de, T: ProjectObject> Visitor<'de> for ObjectVisitor<T> {
    type Value = ProjectedObject<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an Anthropic SSE delta")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        T::project(map).map(ProjectedObject)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<Value>()?.is_some() {}
        Ok(ProjectedObject(T::default()))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(ProjectedObject(T::default()))
    }

    fn visit_bool<E: Error>(self, _: bool) -> Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_u64<E: Error>(self, _: u64) -> Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_i64<E: Error>(self, _: i64) -> Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_f64<E: Error>(self, _: f64) -> Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_str<E: Error>(self, _: &str) -> Result<Self::Value, E> {
        self.visit_unit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The former Value field lookups, independent of the projection.
    fn original(data: &str) -> serde_json::Result<DeltaFrame> {
        let frame: Value = serde_json::from_str(data)?;
        let index = super::super::block_index(&frame);
        let delta = frame.get("delta").and_then(|delta| {
            let field = |name| delta.get(name).and_then(Value::as_str).map(str::to_owned);
            match delta.get("type")?.as_str()? {
                "text_delta" => Some(BlockDelta::Text(field("text").unwrap_or_default())),
                "thinking_delta" => field("thinking").map(BlockDelta::Thinking),
                "signature_delta" => field("signature").map(BlockDelta::Signature),
                "input_json_delta" => field("partial_json").map(BlockDelta::ToolInput),
                _ => None,
            }
        });
        Ok(DeltaFrame { index, delta })
    }

    #[test]
    fn projected_frames_preserve_value_semantics() {
        let cases = [
            "null",
            "true",
            "false",
            "2.5",
            "-1",
            "1e999",
            "[]",
            "[1e999]",
            r#""scalar""#,
            r#"{"index":0,"delta":{"text":"reply","type":"text_delta"}}"#,
            r#"{"index":1,"index":-1,"delta":{"type":"text_delta","text":"keep","text":null}}"#,
            r#"{"delta":{"type":"text_delta","type":"thinking_delta","thinking":"reason"}}"#,
            r#"{"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"пример\"}"}}"#,
            r#"{"delta":{"type":"signature_delta","signature":"ab/+="}}"#,
            r#"{"delta":{"type":"text_delta","text":"old"},"delta":[{"a":1}]}"#,
            r#"{"delta":[{"a":1}],"delta":{"type":"text_delta","text":"new"}}"#,
            r#"{"index":9,"d\u0065lta":{"t\u0079pe":"text_delta","text":"café\uD83C\uDF0D"}}"#,
            r#"{"delta":{"type":"text_delta","text":"valid","ignored":1e999}}"#,
            r#"{"delta":{"type":"text_delta","text":"valid","ignored":"\ud800"}}"#,
            r#"{"delta":{"type":"text_delta","text":"valid"},"ignored":1e999}"#,
            r#"{"delta":{"type":"text_delta","text":"valid"}} null"#,
            r#"{"delta":{"$serde_json::private::RawValue":"{\"type\":\"text_delta\",\"text\":\"raw\"}"}}"#,
            r#"{"$serde_json::private::RawValue":"{\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"raw\"}}"}"#,
            r#"{"delta":{"$serde_json::private::RawValue":true}}"#,
            r#"{"delta":{"$serde_json::private::RawValue":"{}","text":"next"}}"#,
            r#"{"delta":{"$serde_json::private::RawValue":"{bad json"}}}"#,
            r#"{"delta":{"type":"text_delta","text":"literal","$serde_json::private::Number":[]}}"#,
            r#"{"index":0,"delta":{"type":"text_delta","text":"ok"},"$serde_json::private::RawValue":12}"#,
            r#"{"index":3,"delta":{"type":"text_delta","text":"after","$serde_json::private::RawValue":true}}"#,
            r#"{"delta":{"$serde_json::private::Number":"18446744073709551616"}}"#,
        ];
        let check = |data: &str| {
            assert_eq!(DeltaFrame::parse(data).ok(), original(data).ok(), "{data}");
        };
        for case in cases {
            check(case);
        }
        for depth in [8, 124, 125, 126, 127, 128, 200] {
            for template in [
                r#"{"ignored":@,"delta":{"type":"text_delta","text":"reply"}}"#,
                r#"{"delta":{"ignored":@,"type":"text_delta","text":"reply"}}"#,
                r#"{"delta":@,"delta":{"type":"text_delta","text":"reply"}}"#,
            ] {
                let value = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
                check(&template.replace('@', &value));
            }
        }
        for index in [
            "null",
            "true",
            "1",
            "1.0",
            "-1",
            "18446744073709551615",
            "1e999",
        ] {
            for kind in [
                "text_delta",
                "thinking_delta",
                "signature_delta",
                "input_json_delta",
                "unknown",
            ] {
                for value in [
                    r#""Привет""#,
                    r#""escape\n\u1234""#,
                    "null",
                    "false",
                    "1",
                    "[]",
                    "{}",
                    "1e999",
                ] {
                    for field in ["text", "thinking", "signature", "partial_json"] {
                        check(&format!(
                            r#"{{"index":256,"index":{index},"delta":{{"type":"{kind}","{field}":"old","{field}":{value},"extra":{{"x":[1,true,null]}}}}}}"#,
                        ));
                    }
                }
            }
        }
    }
}
