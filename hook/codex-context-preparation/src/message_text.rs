//! Shared text representation for compaction, independent of selection and model calls.
use std::{borrow::Cow, fmt, io, io::Write, path::Path};

use proteus_contracts::model_standard::{CanonicalMessage, ContentPart};

/// OpenAI Codex summary prefix, pinned at 67cc3c318dc8b5532db6ade4182b1dc6f3870889.
pub(crate) const SUMMARY_PREFIX: &str = include_str!("upstream/summary_prefix.md");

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

fn part_text_len(part: &ContentPart) -> Option<usize> {
    let mut count = TextByteCount(0);
    match part {
        ContentPart::FileRef { path, content } => {
            with_file_ref_text(path, content.as_ref()?, |args| count.write_fmt(args))
        }
        ContentPart::ToolResult { result } => result.write_text_or_status(&mut count),
        _ => return part_text(part).map(|text| text.len()),
    }
    .expect("counting rendered text cannot fail");
    assert!(count.0 <= isize::MAX as usize, "capacity overflow");
    Some(count.0)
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
        ContentPart::ToolCall { call } => {
            Some(Cow::Owned(format!("tool call {} {}", call.name, call.args)))
        }
        ContentPart::ToolResult { result } => Some(Cow::Owned(result.text_or_status())),
        ContentPart::Patch { patch } => Some(Cow::Borrowed(patch.content.as_str())),
        ContentPart::ReasoningSummary { text } => Some(Cow::Borrowed(text.as_str())),
        ContentPart::Reasoning { .. } => None,
        ContentPart::HostedToolActivity { activity } => Some(Cow::Owned(format!(
            "provider-hosted tool {}: {}",
            activity.kind().as_str(),
            serde_json::to_string(activity).unwrap_or_else(|_| "<unavailable>".to_owned())
        ))),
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
