//! Read only the fields used by the match projector. Validate the other JSON
//! values without building a tree of rg's submatches and unused statistics.
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use std::{borrow::Cow, fmt};

pub(super) struct Match<'a> {
    pub(super) path: Cow<'a, str>,
    pub(super) line_number: u64,
    pub(super) text: Cow<'a, str>,
}

pub(super) fn project(line: &str) -> serde_json::Result<Option<Match<'_>>> {
    let mut decoder = serde_json::Deserializer::from_str(line);
    let event = Fields::Envelope.deserialize(&mut decoder)?;
    decoder.end()?;
    Ok((|| {
        event.is_match.then_some(())?;
        Some(Match {
            path: event.path?,
            line_number: event.line_number?,
            text: event.text?,
        })
    })())
}

// A scope keeps only its selected fields. No serde_json object tree is
// built for the envelope, match body, path or line body.
#[derive(Default)]
struct Projection<'a> {
    is_match: bool,
    path: Option<Cow<'a, str>>,
    line_number: Option<u64>,
    text: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Key {
    Data,
    Type,
    Path,
    Lines,
    Text,
    LineNumber,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy)]
enum Fields {
    Envelope,
    Data,
    Path,
    Lines,
    PathText,
    LineText,
    Kind,
    LineNumber,
    Ignore,
}

// Non-object projections are equivalent to absent fields. Descend with
// deserialize_any so number, string, syntax and depth checks are the same
// as a full Value, including in fields whose data will not be retained.
impl<'de> DeserializeSeed<'de> for Fields {
    type Value = Projection<'de>;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Projection<'de>, D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Fields {
    type Value = Projection<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Projection<'de>, M::Error> {
        if matches!(
            self,
            Self::Ignore | Self::PathText | Self::LineText | Self::Kind | Self::LineNumber
        ) {
            while map.next_key_seed(Self::Ignore)?.is_some() {
                map.next_value_seed(Self::Ignore)?;
            }
            return Ok(Projection::default());
        }
        let mut fields = Projection::default();
        let mut is_match = false;
        while let Some(key) = map.next_key::<Key>()? {
            // Replace, not append: later occurrences win like a JSON Value.
            match (self, key) {
                (Self::Envelope, Key::Data) => fields = map.next_value_seed(Self::Data)?,
                (Self::Envelope, Key::Type) => {
                    is_match = map.next_value_seed(Self::Kind)?.is_match;
                }
                (Self::Data, Key::Path) => fields.path = map.next_value_seed(Self::Path)?.text,
                (Self::Data, Key::Lines) => fields.text = map.next_value_seed(Self::Lines)?.text,
                (Self::Data, Key::LineNumber) => {
                    fields.line_number = map.next_value_seed(Self::LineNumber)?.line_number;
                }
                (Self::Path, Key::Text) => fields.text = map.next_value_seed(Self::PathText)?.text,
                (Self::Lines, Key::Text) => fields.text = map.next_value_seed(Self::LineText)?.text,
                _ => {
                    map.next_value_seed(Self::Ignore)?;
                }
            }
        }
        fields.is_match = is_match;
        Ok(fields)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Projection<'de>, S::Error> {
        while seq.next_element_seed(Self::Ignore)?.is_some() {}
        Ok(Projection::default())
    }

    fn visit_unit<E: Error>(self) -> Result<Projection<'de>, E> {
        Ok(Projection::default())
    }
    fn visit_bool<E: Error>(self, _: bool) -> Result<Projection<'de>, E> {
        Ok(Projection::default())
    }
    fn visit_i64<E: Error>(self, value: i64) -> Result<Projection<'de>, E> {
        match u64::try_from(value) {
            Ok(value) => self.visit_u64(value),
            Err(_) => Ok(Projection::default()),
        }
    }
    fn visit_u64<E: Error>(self, value: u64) -> Result<Projection<'de>, E> {
        Ok(Projection {
            line_number: matches!(self, Self::LineNumber).then_some(value),
            ..Projection::default()
        })
    }
    fn visit_f64<E: Error>(self, _: f64) -> Result<Projection<'de>, E> {
        Ok(Projection::default())
    }
    fn visit_str<E: Error>(self, value: &str) -> Result<Projection<'de>, E> {
        Ok(self.project_string(value, None))
    }

    fn visit_borrowed_str<E: Error>(self, value: &'de str) -> Result<Projection<'de>, E> {
        Ok(self.project_string(value, Some(value)))
    }
}

impl Fields {
    fn project_string<'a>(self, value: &str, borrowed: Option<&'a str>) -> Projection<'a> {
        if matches!(self, Self::Kind) {
            return Projection {
                is_match: value == "match",
                ..Projection::default()
            };
        }
        let keep = || borrowed.map_or_else(|| Cow::Owned(value.to_owned()), Cow::Borrowed);
        if matches!(self, Self::PathText) {
            return Projection {
                text: Some(keep()),
                ..Projection::default()
            };
        }
        if !matches!(self, Self::LineText) {
            return Projection::default();
        }
        // More than four UTF-8 bytes per allowed character cannot fit.
        // Short/borderline lines still use the usual trim/character check.
        let upper_bytes = super::MATCH_LINE_MAX_CHARS * 4;
        let text = if value.len() > upper_bytes
            && value.trim_end_matches(['\n', '\r']).len() > upper_bytes
        {
            Cow::Borrowed(super::OMITTED_MATCH_LINE)
        } else {
            keep()
        };
        Projection {
            text: Some(text),
            ..Projection::default()
        }
    }
}
