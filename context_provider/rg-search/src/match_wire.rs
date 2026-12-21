//! Read only the fields used by the match projector. Validate the other JSON
//! values without building a tree of rg's submatches and unused statistics.
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

pub(super) fn project(line: &str) -> serde_json::Result<Value> {
    let mut decoder = serde_json::Deserializer::from_str(line);
    let event = Fields::Envelope.deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(event)
}

#[derive(Clone, Copy)]
enum Fields {
    Envelope,
    Match,
    Ignore,
}

// Non-object projections are equivalent to absent fields. Descend with
// deserialize_any so number, string, syntax and depth checks are the same
// as a full Value, including in fields whose data will not be retained.
impl<'de> DeserializeSeed<'de> for Fields {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Value, D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Fields {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        if let Self::Ignore = self {
            while map.next_key_seed(Self::Ignore)?.is_some() {
                map.next_value_seed(Self::Ignore)?;
            }
            return Ok(Value::Null);
        }
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = match (self, key.as_str()) {
                (Self::Envelope, "data") => map.next_value_seed(Self::Match)?,
                (Self::Envelope, "type") | (Self::Match, "path" | "lines" | "line_number") => {
                    map.next_value::<Value>()?
                }
                _ => {
                    map.next_value_seed(Self::Ignore)?;
                    continue;
                }
            };
            // Like a JSON Value, later occurrences of a field win.
            fields.insert(key, value);
        }
        Ok(Value::Object(fields))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Value, S::Error> {
        while seq.next_element_seed(Self::Ignore)?.is_some() {}
        Ok(Value::Null)
    }

    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E: Error>(self, _: bool) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_i64<E: Error>(self, _: i64) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_u64<E: Error>(self, _: u64) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_f64<E: Error>(self, _: f64) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_str<E: Error>(self, _: &str) -> Result<Value, E> {
        Ok(Value::Null)
    }
}
