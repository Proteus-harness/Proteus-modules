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
            Self::PathText | Self::LineText | Self::Kind | Self::LineNumber
        ) {
            Discard.visit_map(map)?;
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
                    map.next_value_seed(Discard)?;
                }
            }
        }
        fields.is_match = is_match;
        Ok(fields)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, seq: S) -> Result<Projection<'de>, S::Error> {
        Discard.visit_seq(seq)?;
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
        let max = super::MATCH_LINE_MAX_CHARS;
        let decoded = borrowed.is_none();
        let text = if (value.len() > max * 4 || (decoded && value.len() > max))
            && omit_before_copy(value, decoded)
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

fn omit_before_copy(value: &str, decoded: bool) -> bool {
    let max = super::MATCH_LINE_MAX_CHARS;
    let bytes = value.trim_end_matches(['\n', '\r']).as_bytes();
    // More than four bytes per scalar cannot fit. For an escaped line,
    // also avoid owning the decoder's scratch string when its first
    // max+1 bytes alone prove that it contains too many ASCII scalars.
    bytes.len() > max * 4 || (decoded && bytes.get(..=max).is_some_and(<[u8]>::is_ascii))
}

// Submatches and other unused values still take the normal Serde validation
// path (including numbers and nesting). They do not need a Projection result
// with two optional strings at every scalar and every level of the walk.
#[derive(Clone, Copy)]
struct Discard;

impl<'de> DeserializeSeed<'de> for Discard {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Discard {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while map.next_entry_seed(self, self)?.is_some() {}
        Ok(())
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        while seq.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_unit<E: Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_bool<E: Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_overlong_ascii_prefix_is_omitted_before_ownership() {
        let max = super::super::MATCH_LINE_MAX_CHARS;
        let ascii = format!("{}\r\n", "a".repeat(max + 1));
        let mixed = format!("{}я\n", "a".repeat(max + 1));
        let limit = format!("{}\r\n", "a".repeat(max));
        let unicode_at_limit = format!("{}я\n", "a".repeat(max - 1));
        for input in [&ascii, &mixed] {
            let view = Fields::LineText.project_string(input, None);
            assert!(matches!(
                view.text,
                Some(Cow::Borrowed(super::super::OMITTED_MATCH_LINE))
            ));
        }
        for input in [&limit, &unicode_at_limit] {
            let view = Fields::LineText.project_string(input, None);
            assert!(matches!(view.text, Some(Cow::Owned(ref text)) if text == input));
        }
        let view = Fields::LineText.project_string(&ascii, Some(&ascii));
        assert_eq!(view.text.as_deref(), Some(ascii.as_str()));
    }

    #[test]
    fn discarded_submatch_values_keep_normal_json_validation_and_projection() {
        let prefix = r#"{"type":"match","data":{"path":{"text":"src/x.rs"},"lines":{"text":"пример"},"line_number":2,"submatches":"#;
        let valid_submatches =
            r#"[{"m\u0061tch":{"text":"при","extra":[null,false,0,-4,0.25]},"start":0,"end":6}]"#;
        let record = |ignored: &str| format!("{prefix}{ignored}}}}}");
        let line = record(valid_submatches);
        let projected = project(&line).unwrap().unwrap();
        assert_eq!(
            (&*projected.path, projected.line_number, &*projected.text),
            ("src/x.rs", 2, "пример")
        );

        // Match both the success/error boundary and the original decoder's
        // location for malformed unused fields, not just selected fields.
        let depth = |levels: usize| format!("{}null{}", "[".repeat(levels), "]".repeat(levels));
        for ignored in [
            "1e9999".to_owned(),
            r#"["\uD800"]"#.to_owned(),
            r#"{"value":[ ,"y"]}"#.to_owned(),
            depth(120),
            depth(140),
        ] {
            let line = record(&ignored);
            let reference = serde_json::from_str::<serde_json::Value>(&line);
            match (project(&line), reference) {
                (Ok(Some(_)), Ok(_)) => {}
                (Err(actual), Err(expected)) => {
                    assert_eq!(actual.classify(), expected.classify(), "{ignored}");
                    assert_eq!(
                        (actual.line(), actual.column()),
                        (expected.line(), expected.column()),
                        "{ignored}"
                    );
                }
                _ => panic!("different projection/validation for {ignored}"),
            }
        }
    }
}
