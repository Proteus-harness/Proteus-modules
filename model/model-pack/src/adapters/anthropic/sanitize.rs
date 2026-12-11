use std::borrow::Cow;

// Both block and loose-tag delimiters contain this literal in full.
const DSML_MARKER: &str = "｜｜DSML｜｜";
const OPEN_BLOCK: &str = "<｜｜DSML｜｜tool_calls>";
const CLOSE_BLOCK: &str = "</｜｜DSML｜｜tool_calls>";

pub(super) fn sanitize_provider_text(text: &str) -> String {
    if !text.contains(DSML_MARKER) {
        return text.trim().to_owned();
    }
    match strip_dsml(text) {
        Cow::Borrowed(text) => text.trim().to_owned(),
        Cow::Owned(text) => trim_owned_text(text),
    }
}

pub(super) fn sanitize_owned_provider_text(mut text: String) -> String {
    if text.contains(DSML_MARKER)
        && let Cow::Owned(cleaned) = strip_dsml(&text)
    {
        text = cleaned;
    }
    trim_owned_text(text)
}

fn trim_owned_text(mut text: String) -> String {
    let end = text.trim_end().len();
    let leading = end - text[..end].trim_start().len();
    text.truncate(end);
    if leading != 0 {
        drop(text.drain(..leading));
    }
    // Do not keep spare capacity in the completed message.
    text.into_boxed_str().into_string()
}

fn strip_dsml(text: &str) -> Cow<'_, str> {
    strip_dsml_tags(strip_dsml_tool_blocks(text))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Markup {
    #[default]
    Text,
    LooseTag,
    ToolBlock,
}

#[derive(Debug, Default)]
pub(super) struct DsmlStreamFilter {
    pending: String,
    markup: Markup,
}

impl DsmlStreamFilter {
    pub(super) fn filter(&mut self, mut text: String) -> String {
        if self.markup == Markup::LooseTag {
            let Some((_, rest)) = text.split_once('>') else {
                return String::new();
            };
            self.markup = Markup::Text;
            let (out, pending) = self.process(rest);
            self.pending = pending;
            return out;
        }
        // Markers need a fullwidth bar. Without one, only a trailing '<'
        // or '</' can join a marker in the next delta.
        if self.pending.is_empty() && (!text.contains('<') || !text.contains('｜')) {
            // Keep only the ambiguous suffix; the visible prefix is already owned.
            let keep = if text.ends_with("</") {
                2
            } else {
                usize::from(text.ends_with('<'))
            };
            if keep != 0 {
                let split = text.len() - keep;
                self.pending = text[split..].to_owned();
                text.truncate(split);
            }
            return if self.markup == Markup::ToolBlock {
                String::new()
            } else {
                text
            };
        }
        let mut input = std::mem::take(&mut self.pending);
        let text = if input.is_empty() {
            &text
        } else {
            input.push_str(&text);
            &input
        };
        let (out, pending) = self.process(text);
        self.pending = pending;
        out
    }

    pub(super) fn finish(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        if std::mem::take(&mut self.markup) != Markup::Text
            || pending.starts_with("<｜")
            || pending.starts_with("</｜")
        {
            String::new()
        } else {
            pending
        }
    }

    fn process(&mut self, mut rest: &str) -> (String, String) {
        let mut out = String::new();
        loop {
            if self.markup == Markup::ToolBlock {
                if let Some(end) = rest.find(CLOSE_BLOCK) {
                    rest = &rest[end + CLOSE_BLOCK.len()..];
                    self.markup = Markup::Text;
                    continue;
                }
                let keep = longest_marker_suffix_len(rest, &[CLOSE_BLOCK]);
                let emit_len = rest.len().saturating_sub(keep);
                return (out, rest[emit_len..].to_owned());
            }

            let Some((start, end_marker)) = next_dsml_tag(rest) else {
                // The loose open/close tag prefixes are also prefixes of these blocks.
                let keep = longest_marker_suffix_len(rest, &[OPEN_BLOCK, CLOSE_BLOCK]);
                let emit_len = rest.len().saturating_sub(keep);
                out.push_str(&rest[..emit_len]);
                return (out, rest[emit_len..].to_owned());
            };

            out.push_str(&rest[..start]);
            let after_marker = &rest[end_marker..];
            if rest[start..].starts_with(OPEN_BLOCK) {
                rest = &rest[start + OPEN_BLOCK.len()..];
                self.markup = Markup::ToolBlock;
                continue;
            }

            let Some(end) = after_marker.find('>') else {
                let tag = &rest[start..];
                if OPEN_BLOCK.starts_with(tag) {
                    return (out, tag.to_owned());
                }
                self.markup = Markup::LooseTag;
                return (out, String::new());
            };
            rest = &after_marker[end + 1..];
        }
    }
}

fn longest_marker_suffix_len(text: &str, markers: &[&str]) -> usize {
    // Every marker starts with its only '<', so at most one suffix can match.
    let max = markers.iter().map(|marker| marker.len()).max().unwrap_or(0);
    let Some(offset) = text.bytes().rev().take(max).position(|byte| byte == b'<') else {
        return 0;
    };
    let suffix = &text[text.len() - offset - 1..];
    if markers
        .iter()
        .any(|marker| suffix.len() < marker.len() && marker.starts_with(suffix))
    {
        suffix.len()
    } else {
        0
    }
}

fn strip_dsml_tool_blocks(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN_BLOCK) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + OPEN_BLOCK.len()..];
        if let Some(end) = after_open.find(CLOSE_BLOCK) {
            rest = &after_open[end + CLOSE_BLOCK.len()..];
        } else {
            return Cow::Owned(out);
        }
    }
    // A marker may be a loose tag or literal text. Without a tool block
    // the next pass can read the original bytes.
    if rest.len() == text.len() {
        return Cow::Borrowed(text);
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Find the first open or close tag without searching the unconsumed tail
/// separately for each spelling. A block opener is a specialized open tag.
fn next_dsml_tag(text: &str) -> Option<(usize, usize)> {
    const TAIL: &str = "DSML｜｜";
    text.match_indices(TAIL).find_map(|(split, _)| {
        let prefix = &text[..split];
        prefix
            .strip_suffix("<｜｜")
            .or_else(|| prefix.strip_suffix("</｜｜"))
            .map(|before| (before.len(), split + TAIL.len()))
    })
}

fn strip_dsml_tags(text: Cow<'_, str>) -> Cow<'_, str> {
    let mut out = String::new();
    let mut rest = text.as_ref();
    loop {
        let Some((start, end_marker)) = next_dsml_tag(rest) else {
            // With no loose tag, keep the block pass's output as it is.
            if rest.len() == text.len() {
                return text;
            }
            out.push_str(rest);
            return Cow::Owned(out);
        };
        out.push_str(&rest[..start]);
        let after_marker = &rest[end_marker..];
        let Some(end) = after_marker.find('>') else {
            return Cow::Owned(out);
        };
        rest = &after_marker[end + 1..];
    }
}

#[cfg(test)]
#[test]
fn continued_loose_tag_does_not_buffer_its_body() {
    let mut filter = DsmlStreamFilter::default();
    assert_eq!(filter.filter("before<｜｜DSML｜｜name ".into()), "before");
    for _ in 0..32 {
        assert!(filter.filter("data".repeat(256)).is_empty());
        assert!(filter.pending.is_empty());
    }
    assert_eq!(filter.filter(">after".into()), "after");
    assert!(filter.finish().is_empty());
}
