//! Borrow note text and avoid building metadata for notes that cannot match.
use memchr::memmem::Finder;
use proteus_contracts::domain::MemoryItem;
use serde::{
    Deserialize,
    de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::{borrow::Cow, cell::OnceCell, fmt};

/// Prepare the fixed byte needle only on the first row long enough to match.
pub(super) struct RecallMatcher<'needle> {
    query: &'needle str,
    finder: OnceCell<Finder<'needle>>,
}

impl<'needle> RecallMatcher<'needle> {
    pub(super) fn new(query: &'needle str) -> Self {
        Self {
            query,
            finder: OnceCell::new(),
        }
    }

    pub(super) fn matches(&self, content: &str) -> bool {
        if self.query.is_empty() {
            return true;
        }
        // A needle the size of the note can only match the entire note.
        // Neither shorter nor equal-length notes need Finder setup.
        match content.len().cmp(&self.query.len()) {
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Equal => return content == self.query,
            std::cmp::Ordering::Greater => {}
        }
        // Two valid UTF-8 strings can only byte-match at scalar boundaries.
        self.finder
            .get_or_init(|| Finder::new(self.query.as_bytes()))
            .find(content.as_bytes())
            .is_some()
    }
}

pub(super) fn project(
    text: &str,
    matcher: &RecallMatcher<'_>,
) -> serde_json::Result<Option<MemoryItem>> {
    let mut decoder = serde_json::Deserializer::from_str(text);
    let row = decoder.deserialize_map(Row(matcher))?;
    decoder.end()?;
    Ok(row)
}

struct Row<'a, 'needle>(&'a RecallMatcher<'needle>);

#[derive(Deserialize)]
#[serde(transparent)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

// JSON with escapes calls visit_str with the decoder's scratch. Look for
// the query while that scratch is borrowed; only a hit needs its own text.
struct MatchingText<'a, 'needle>(&'a RecallMatcher<'needle>);

impl<'de> DeserializeSeed<'de> for MatchingText<'_, '_> {
    type Value = Option<Cow<'de, str>>;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
        decoder.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for MatchingText<'_, '_> {
    type Value = Option<Cow<'de, str>>;

    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("a string")
    }

    fn visit_borrowed_str<E: Error>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(self.0.matches(value).then_some(Cow::Borrowed(value)))
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(self.0.matches(value).then(|| Cow::Owned(value.to_owned())))
    }

    fn visit_string<E: Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(self.0.matches(&value).then_some(Cow::Owned(value)))
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Key {
    Kind,
    Content,
    Metadata,
    #[serde(other)]
    Other,
}

impl<'de> Visitor<'de> for Row<'_, '_> {
    type Value = Option<MemoryItem>;

    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("a memory row")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut kind = None;
        // Outer Some records presence, even when the decoded text did not match.
        let mut content = None;
        let mut metadata = None;
        while let Some(field) = map.next_key()? {
            match field {
                Key::Kind if kind.is_none() => kind = Some(map.next_value::<Text>()?.0),
                Key::Content if content.is_none() => {
                    content = Some(map.next_value_seed(MatchingText(self.0))?);
                }
                // Our writer puts content before metadata. Imported rows may
                // put metadata first; decode normally until the match is known.
                Key::Metadata if metadata.is_none() => {
                    metadata = Some(if matches!(content, Some(None)) {
                        map.next_value_seed(Validate)?;
                        None
                    } else {
                        Some(map.next_value::<Value>()?)
                    });
                }
                Key::Kind => return Err(M::Error::duplicate_field("kind")),
                Key::Content => return Err(M::Error::duplicate_field("content")),
                Key::Metadata => return Err(M::Error::duplicate_field("metadata")),
                Key::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let kind = kind.ok_or_else(|| M::Error::missing_field("kind"))?;
        let content = content.ok_or_else(|| M::Error::missing_field("content"))?;
        let metadata = metadata.ok_or_else(|| M::Error::missing_field("metadata"))?;
        Ok(content
            .zip(metadata)
            .map(|(text, meta)| MemoryItem::new(kind, text, meta)))
    }
}

/// Use the same recursive JSON decoder as Value, not IgnoredAny's more
/// permissive skip parser for numbers, escaped text and excessive depth.
#[derive(Clone, Copy)]
struct Validate;

impl<'de> DeserializeSeed<'de> for Validate {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Validate {
    type Value = ();

    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        if let Some(Text(first)) = map.next_key()? {
            // serde_json has feature-dependent private representations. Let
            // the canonical parser handle them rather than interpreting them.
            if first.starts_with("$serde_json::private::") {
                return Err(M::Error::custom(
                    "metadata needs the canonical JSON decoder",
                ));
            }
            map.next_value_seed(self)?;
            while map.next_key_seed(self)?.is_some() {
                map.next_value_seed(self)?;
            }
        }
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
    use crate::recall_line;

    #[test]
    fn recall_preserves_canonical_values_for_matches_and_errors_for_misses() {
        let nested = format!("{}null{}", "[".repeat(132), "]".repeat(132));
        let deep = format!(r#"{{"kind":"fact","content":"other","metadata":{nested}}}"#);
        for row in [
            r#"{"kind":"fact","content":"other","metadata":{"normal":[true,null,3,-42,1.5,"🦀"]}}"#,
            r#"{"kind":"fact","content":"needle","metadata":{"normal":[true,null,3],"nested":{"z":4}}}"#,
            r#"{"metadata":{"nested":"text"},"content":"needle","kind":"fact"}"#,
            r#"{"kind":"fact","content":"other","metadata":true,"metadata":{}}"#,
            r#"{"kind":"fact","content":"other","metadata":{"a":{"b":[{"$serde_json::private::RawValue":8}]}}}"#,
            r#"{"kind":"fact","content":"other","metadata":[1e999]}"#,
            r#"{"kind":"fact","content":"other","metadata":"\ud800"}"#,
            r#"{"kind":"fact","content":"other","metadata":123} trailing"#,
            r#"{"kind":"fact","content":"other"}"#,
            r#"["fact","needle",{"form":"positional"}]"#,
            &deep,
        ] {
            for query in ["needle", ""] {
                let expected = serde_json::from_str::<MemoryItem>(row)
                    .map(|note| (query.is_empty() || note.content.contains(query)).then_some(note))
                    .map_err(|error| error.to_string());
                let actual =
                    recall_line(row, &RecallMatcher::new(query)).map_err(|error| error.to_string());
                assert_eq!(actual, expected, "{row}, query={query:?}");
            }
        }
    }

    #[test]
    fn escaped_note_matching_uses_the_decoded_text_without_changing_errors() {
        let body = "Заметка: «цитата»\"\n\t\0🦀 AND ".repeat(4096) + "trailing";
        let item = MemoryItem::new("fact", &body, serde_json::json!({"norm":[7,true]}));
        let line = serde_json::to_string(&item).unwrap();
        for query in [
            "",
            "quote",
            "\n\t\0🦀",
            "AND trailing",
            "\\n",
            "trailing",
            "not present",
        ] {
            assert_eq!(
                project(&line, &RecallMatcher::new(query)).unwrap(),
                body.contains(query).then(|| item.clone())
            );
        }

        // A miss still parses the complete row, including metadata and
        // duplicate fields; the ordinary parser still owns the diagnostics.
        let content = serde_json::to_string(&body).unwrap();
        for tail in [
            r#" "metadata":{"invalid":[1e999]}}"#,
            r#" "metadata":"\ud800"}"#,
            r#" "metadata":null,"content":"second"}"#,
            r#" "unrelated":true}"#,
        ] {
            let malformed = format!(r#"{{"kind":"fact","content":{content},{tail}"#);
            let expected = serde_json::from_str::<MemoryItem>(&malformed)
                .unwrap_err()
                .to_string();
            let actual = recall_line(&malformed, &RecallMatcher::new("absent"))
                .unwrap_err()
                .to_string();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn long_query_is_not_prepared_until_it_could_fit() {
        let query = "сохранить заметку ".repeat(4096);
        let matcher = RecallMatcher::new(&query);
        for content in ["", "save the note", "сохранить"] {
            assert!(!matcher.matches(content));
            assert!(matcher.finder.get().is_none());
        }
        assert!(matcher.matches(&format!("prefix {query} suffix")));
        assert!(matcher.finder.get().is_some());
        assert!(matcher.matches(&query));
    }

    #[test]
    fn reused_needle_matches_decoded_text_and_positional_rows() {
        for query in [
            "", "x", "rollout", "🦀", "ёв", "\t", "x\\y", "\0", "<α", "e\u{301}",
        ] {
            let matcher = RecallMatcher::new(query);
            for (index, text) in [
                "",
                "x",
                "rollout status",
                "X",
                "привёв",
                "🦀 α🚀",
                "plain e\u{301}",
                "é is a different byte sequence",
                "newline\n\t\0 x\\y",
                "🙂<α",
            ]
            .into_iter()
            .enumerate()
            {
                let row = if index % 2 == 0 {
                    serde_json::to_string(&MemoryItem::new(
                        "fact",
                        text,
                        serde_json::json!({"index": index}),
                    ))
                    .unwrap()
                } else {
                    serde_json::to_string(&("fact", text, serde_json::json!({"index": index})))
                        .unwrap()
                };
                let expected = serde_json::from_str::<MemoryItem>(&row).unwrap();
                assert_eq!(
                    recall_line(&row, &matcher).unwrap(),
                    text.contains(query).then_some(expected),
                    "note {index}, query {query:?}",
                );
            }
        }
    }
}
