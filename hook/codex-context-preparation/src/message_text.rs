//! Shared text representation for compaction, independent of selection and model calls.
use std::{borrow::Cow, fmt, io, io::Write, path::Path};

use proteus_json_byte_count::serialized_json_str_len;
use serde_json::Value;

use proteus_contracts::{
    domain::{HostedToolActivity, ToolCall},
    model_standard::{CanonicalMessage, ContentPart},
};

/// OpenAI Codex summary prefix, pinned at 67cc3c318dc8b5532db6ade4182b1dc6f3870889.
pub(crate) const SUMMARY_PREFIX: &str = include_str!("upstream/summary_prefix.md");
const UNAVAILABLE_ACTIVITY: &str = "<unavailable>";

fn message_text_pieces(
    message: &CanonicalMessage,
) -> impl Iterator<Item = std::borrow::Cow<'_, str>> + '_ {
    message
        .parts
        .iter()
        .filter_map(|part| part_text(&part.payload))
        .filter(|text| !text.is_empty())
        .map(Into::into)
}

fn joined_message_len(mut lengths: impl Iterator<Item = usize>) -> Option<usize> {
    let first = lengths.next()?;
    // Visit every piece just as the owned renderer does before joining.
    let length = lengths
        .fold(Some(first), |total, len| {
            total.and_then(|total| total.checked_add(1)?.checked_add(len))
        })
        .expect("attempt to join into collection with len > usize::MAX");
    assert!(length <= isize::MAX as usize, "capacity overflow");
    Some(length)
}

pub(crate) fn message_text_len(message: &CanonicalMessage) -> Option<usize> {
    joined_message_len(
        message
            .parts
            .iter()
            .filter_map(|part| part_text_len(&part.payload))
            .filter(|length| *length != 0),
    )
}

pub(crate) fn part_text_len(part: &ContentPart) -> Option<usize> {
    let mut count = TextByteCount(0);
    match part {
        ContentPart::FileRef { path, content } => {
            with_file_ref_text(path, content.as_ref()?, |args| count.write_fmt(args))
        }
        ContentPart::ToolResult { result } => result.write_text_or_status(&mut count),
        ContentPart::ToolCall { call } => {
            // Calls can include an entire edit. Count the exact display JSON
            // without owning a second copy during compaction preflight.
            if let Some(bytes) = wide_flat_json_len(&call.args) {
                return Some(
                    "tool call "
                        .len()
                        .checked_add(call.name.len())
                        .and_then(|prefix| prefix.checked_add(1))
                        .and_then(|prefix| prefix.checked_add(bytes))
                        .filter(|length| *length <= isize::MAX as usize)
                        .expect("capacity overflow"),
                );
            }
            with_tool_call_text(call, |args| count.write_fmt(args))
        }
        ContentPart::HostedToolActivity { activity } => {
            // The hosted file-search record can contain large excerpts.
            // Count its JSON bytes without materializing the rendered body.
            let mut body = TextByteCount(0);
            let bytes = if serde_json::to_writer(&mut body, activity).is_ok() {
                body.0
            } else {
                UNAVAILABLE_ACTIVITY.len()
            };
            with_activity_label(activity, |label| count.write_fmt(label))
                .expect("counting rendered text cannot fail");
            count.0 = count.0.checked_add(bytes).expect("capacity overflow");
            Ok(())
        }
        _ => return part_text(part).map(|text| text.len()),
    }
    .expect("counting rendered text cannot fail");
    assert!(count.0 <= isize::MAX as usize, "capacity overflow");
    Some(count.0)
}

/// Count wide strings and their small flat envelopes without visiting every
/// serializer escape. More complex shapes keep the generic Serde path.
pub(crate) fn wide_flat_json_len(value: &Value) -> Option<usize> {
    const WIDE: usize = 2 * 1024;
    // Eight capped fields (four keys and four values), even with six bytes
    // per escaped byte, fit within isize::MAX on 32-bit and 64-bit targets.
    const MAX_FIELD: usize = 32 * 1024 * 1024;
    let map = match value {
        Value::String(text) if (WIDE..=MAX_FIELD).contains(&text.len()) => {
            return Some(serialized_json_str_len(text));
        }
        Value::Object(map) if (1..=4).contains(&map.len()) => map,
        _ => return None,
    };
    let mut wide = false;
    for (key, value) in map {
        if key.len() > MAX_FIELD {
            return None;
        }
        match value {
            Value::String(text) if text.len() <= MAX_FIELD => wide |= text.len() >= WIDE,
            Value::Bool(_) | Value::Null => {}
            _ => return None,
        }
    }
    if !wide {
        return None;
    }
    let mut total = 2usize + map.len() + (map.len() - 1); // braces, colons, commas
    for (key, value) in map {
        let value_bytes = match value {
            Value::String(text) => serialized_json_str_len(text),
            Value::Bool(true) | Value::Null => 4,
            Value::Bool(false) => 5,
            _ => unreachable!("flat value checked before measuring"),
        };
        total = total
            .checked_add(serialized_json_str_len(key))?
            .checked_add(value_bytes)?;
    }
    Some(total)
}

struct TextByteCount(usize);

impl Write for TextByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_add(bytes.len()).expect("capacity overflow");
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn with_file_ref_text<T>(
    path: &Path,
    content: &str,
    consume: impl FnOnce(fmt::Arguments<'_>) -> T,
) -> T {
    consume(format_args!("{}:\n{content}", path.display()))
}

fn with_tool_call_text<T>(call: &ToolCall, consume: impl FnOnce(fmt::Arguments<'_>) -> T) -> T {
    consume(format_args!("tool call {} {}", call.name, call.args))
}

fn with_activity_label<T>(
    activity: &HostedToolActivity,
    consume: impl FnOnce(fmt::Arguments<'_>) -> T,
) -> T {
    consume(format_args!(
        "provider-hosted tool {}: ",
        activity.kind().as_str()
    ))
}

pub(crate) fn message_text(message: &CanonicalMessage) -> Option<Cow<'_, str>> {
    let mut pieces = message_text_pieces(message);
    let first = pieces.next()?;
    let Some(second) = pieces.next() else {
        // Images, citations, and empty parts do not turn a single text into a join.
        return Some(first);
    };
    let pieces: Vec<_> = [first, second].into_iter().chain(pieces).collect();
    Some(Cow::Owned(pieces.join("\n")))
}

pub(crate) fn summary_text(message: Option<&CanonicalMessage>) -> String {
    let mut parts = message.into_iter().flat_map(message_text_pieces);
    let Some(first) = parts.next() else {
        // Keep one newline even when the assistant suffix is empty.
        return format!("{SUMMARY_PREFIX}\n");
    };
    let mut pieces = vec![Cow::Borrowed(SUMMARY_PREFIX), first];
    pieces.extend(parts);
    pieces.join("\n")
}

pub(crate) fn part_text(part: &ContentPart) -> Option<Cow<'_, str>> {
    match part {
        ContentPart::Text { text } => Some(Cow::Borrowed(text.as_str())),
        ContentPart::Context { chunk } => Some(Cow::Borrowed(chunk.content.as_str())),
        ContentPart::FileRef { path, content } => content
            .as_ref()
            .map(|content| Cow::Owned(with_file_ref_text(path, content, fmt::format))),
        ContentPart::ToolCall { call } => Some(Cow::Owned(with_tool_call_text(call, fmt::format))),
        ContentPart::ToolResult { result } => Some(Cow::Owned(result.text_or_status())),
        ContentPart::Patch { patch } => Some(Cow::Borrowed(patch.content.as_str())),
        ContentPart::ReasoningSummary { text } => Some(Cow::Borrowed(text.as_str())),
        ContentPart::Reasoning { .. } => None,
        ContentPart::HostedToolActivity { activity } => {
            let body = serde_json::to_string(activity);
            Some(Cow::Owned(with_activity_label(activity, |label| {
                format!("{label}{}", body.as_deref().unwrap_or(UNAVAILABLE_ACTIVITY))
            })))
        }
        // The cited assistant text is already present in the adjacent Text
        // part; annotations do not add model-visible prose to summarize.
        ContentPart::Citation { .. } => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file_reference_matches_display(path: PathBuf, body: Option<String>) {
        let old = body
            .as_ref()
            .map(|content| format!("{}:\n{content}", path.display()));
        let part = ContentPart::FileRef {
            path,
            content: body,
        };
        assert_eq!(part_text_len(&part), old.as_ref().map(String::len));
        assert_eq!(part_text(&part).as_deref(), old.as_deref());
    }

    #[test]
    fn file_reference_count_preserves_empty_absent_and_utf8_bodies() {
        file_reference_matches_display(PathBuf::new(), None);
        file_reference_matches_display(PathBuf::new(), Some(String::new()));
        file_reference_matches_display(PathBuf::from("α/файл"), Some("漢字\n🙂".repeat(64 * 1024)));
    }

    #[test]
    fn wide_flat_json_count_matches_serde_escaping_and_envelopes() {
        let all_ascii: String = (0..=127).map(char::from).collect();
        let body = all_ascii.repeat(17) + "а 文 🦀 \t \u{2028}";
        for value in [
            serde_json::json!(&body),
            serde_json::json!({"body": &body}),
            serde_json::json!({"body": &body, "путь\n": "a\"\\/z", "skip": false, "x": null}),
            serde_json::json!({"a": true, "body": &body, "also": "文", "extra": &body}),
            serde_json::json!("x".repeat(2048)),
        ] {
            let measured = wide_flat_json_len(&value);
            let json = serde_json::to_string(&value).unwrap();
            assert_eq!(measured, Some(json.len()));
            let call = ToolCall::new("fixture", "méthode", value);
            let part = ContentPart::ToolCall { call };
            assert_eq!(part_text_len(&part), Some(part_text(&part).unwrap().len()));
        }
        for value in [
            serde_json::json!("x".repeat(2047)),
            serde_json::json!({"body": "x".repeat(2047)}),
            serde_json::json!({"body": &body, "items": [1, null]}),
            serde_json::json!({"body": &body, "size": 0.75}),
            serde_json::json!({"body": &body, "object": {}}),
            serde_json::json!({"body": &body, "a": "", "b": null, "c": true, "d": false}),
            serde_json::json!({}),
        ] {
            assert_eq!(wide_flat_json_len(&value), None);
            let call = ToolCall::new("fixture", "méthode", value);
            let part = ContentPart::ToolCall { call };
            assert_eq!(part_text_len(&part), Some(part_text(&part).unwrap().len()));
        }
    }

    #[test]
    fn tool_call_count_agrees_with_the_exact_rendered_json_and_join() {
        use proteus_contracts::model_standard::MessageRole;
        let args = serde_json::json!({"edit": "\n\t\"путь 🦀".repeat(24_000),
            "coordinates": [1, -1, 2.5], "extra":[true,null]});
        let expected = format!("first\ntool call example {args}\nlast");
        let call = ToolCall::new("call", "example", args);
        let message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Text {
                    text: "first".into(),
                },
                ContentPart::ToolCall { call },
                ContentPart::Text {
                    text: "last".into(),
                },
            ],
        );
        assert!(message_text(&message).as_deref() == Some(expected.as_str()));
        assert_eq!(message_text_len(&message), Some(expected.len()));
    }

    #[cfg(unix)]
    #[test]
    fn file_reference_count_uses_unix_path_display() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let raw_path = PathBuf::from(OsString::from_vec(vec![b'a', 0xff, b'b']));
        file_reference_matches_display(raw_path, Some("ε".into()));
    }

    #[cfg(windows)]
    #[test]
    fn file_reference_count_uses_windows_path_display() {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};

        let raw_path = PathBuf::from(OsString::from_wide(&[b'a' as u16, 0xd800, b'b' as u16]));
        file_reference_matches_display(raw_path, Some("ε".into()));
    }
}
