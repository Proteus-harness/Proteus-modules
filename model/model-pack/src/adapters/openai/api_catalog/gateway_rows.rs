//! Stage only the optional gateway rows that can extend the base catalog.
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::{borrow::Cow, fmt};

#[derive(Debug, PartialEq)]
pub(super) struct EffortFields {
    pub(super) supported_reasoning_levels: Option<Value>,
    pub(super) default_reasoning_level: Option<Value>,
}

#[derive(Deserialize)]
struct ManifestRow<'a> {
    #[serde(borrow)]
    slug: Cow<'a, str>,
    supported_reasoning_levels: Option<Value>,
    default_reasoning_level: Option<Value>,
}

pub(super) fn decode(
    raw: &[u8],
    stage: &mut dyn FnMut(&str, EffortFields),
) -> serde_json::Result<()> {
    let mut decoder = serde_json::Deserializer::from_slice(raw);
    decoder.deserialize_struct("Manifest", &["models"], Manifest { stage })?;
    decoder.end()
}

pub(super) fn stage_efforts(slot: &mut Option<Box<EffortFields>>, row: EffortFields) {
    if let Some(earlier) = slot {
        **earlier = row;
    } else {
        *slot = Some(Box::new(row));
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    Models,
    #[serde(other)]
    Other,
}

struct Manifest<'a> {
    stage: &'a mut dyn FnMut(&str, EffortFields),
}

impl<'de> Visitor<'de> for Manifest<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a gateway model manifest")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut seen = false;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Models if !seen => {
                    map.next_value_seed(GatewayRows {
                        stage: &mut *self.stage,
                    })?;
                    seen = true;
                }
                Field::Models => return Err(A::Error::duplicate_field("models")),
                Field::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        if !seen {
            return Err(A::Error::missing_field("models"));
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        seq.next_element_seed(GatewayRows {
            stage: &mut *self.stage,
        })?
        .ok_or_else(|| A::Error::invalid_length(0, &self))
    }
}

struct GatewayRows<'a> {
    stage: &'a mut dyn FnMut(&str, EffortFields),
}

impl<'de> DeserializeSeed<'de> for GatewayRows<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
        decoder.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for GatewayRows<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("gateway model rows")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while let Some(row) = seq.next_element::<ManifestRow<'de>>()? {
            // Parse every row, even one no caller wants. A late malformed
            // row invalidates every staged value before publication.
            (self.stage)(
                &row.slug,
                EffortFields {
                    supported_reasoning_levels: row.supported_reasoning_levels,
                    default_reasoning_level: row.default_reasoning_level,
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn selective_manifest_preserves_whole_packet_rules_and_last_exact_duplicate() {
    use serde_json::json;

    fn select(raw: &[u8]) -> serde_json::Result<Option<Box<EffortFields>>> {
        let mut result = None;
        decode(raw, &mut |id, fields| {
            if id == "ré" {
                stage_efforts(&mut result, fields);
            }
        })?;
        Ok(result)
    }
    let packet =
        br#"{"other":[true,{}],"models":[{"slug":"r\u00e9","supported_reasoning_levels":[1]},
        {"slug":"not-requested","supported_reasoning_levels":{"ignored":[2]}},
        ["r\u00e9",["final"],"final"]]}"#;
    let row = select(packet).unwrap().unwrap();
    assert_eq!(row.supported_reasoning_levels, Some(json!(["final"])));
    assert_eq!(row.default_reasoning_level, Some("final".into()));
    assert_eq!(
        select(br#"[[["r\u00e9",["final"],"final"]]]"#)
            .unwrap()
            .unwrap(),
        row
    );
    for packet in [
        br#"{"models":[{"slug":"r\u00e9"},{"slug":42}]}"#.as_slice(),
        br#"{"models":[{"slug":"r\u00e9"},{"slug":"not-requested","default_reasoning_level":1e999}]}"#,
        br#"{"models":[],"models":[]}"#,
        br#"{"models":{}}"#,
        br#"{"other":1}"#,
        br#"[[],25]"#,
        br#"{"models":[]} null"#,
    ] {
        assert!(select(packet).is_err());
    }
}
