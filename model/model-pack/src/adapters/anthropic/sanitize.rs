use std::borrow::Cow;

// Both block and loose-tag delimiters contain this literal in full.
const DSML_MARKER: &str = "｜｜DSML｜｜";
const OPEN_BLOCK: &str = "<｜｜DSML｜｜tool_calls>";
const CLOSE_BLOCK: &str = "</｜｜DSML｜｜tool_calls>";

pub(super) fn sanitize_provider_text<'a>(text: impl Into<Cow<'a, str>>) -> String {
    let mut text = text.into();
    if text.contains(DSML_MARKER) {
        // Remove entire tool blocks before stripping individual tags. Reversing
        // the passes would keep the text inside a block.
        text = strip_delimited(
            text,
            |s| s.find(OPEN_BLOCK).map(|i| (i, i + OPEN_BLOCK.len())),
            CLOSE_BLOCK,
        );
        text = strip_delimited(text, next_dsml_tag, ">");
    }
    match text {
        Cow::Borrowed(text) => text.trim().to_owned(),
        Cow::Owned(text) => trim_owned_text(text),
    }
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
            return self.process(rest);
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
        self.process(text)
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

    fn process(&mut self, mut rest: &str) -> String {
        let mut out = String::new();
        let pending = loop {
            if self.markup == Markup::ToolBlock {
                let Some((_, tail)) = rest.split_once(CLOSE_BLOCK) else {
                    break split_marker_suffix(rest, &[CLOSE_BLOCK]).1;
                };
                rest = tail;
                self.markup = Markup::Text;
                continue;
            }

            let Some((start, end_marker)) = next_dsml_tag(rest) else {
                // Loose tag prefixes are also prefixes of the block markers.
                let (visible, suffix) = split_marker_suffix(rest, &[OPEN_BLOCK, CLOSE_BLOCK]);
                out.push_str(visible);
                break suffix;
            };

            out.push_str(&rest[..start]);
            let tag = &rest[start..];
            if let Some(tail) = tag.strip_prefix(OPEN_BLOCK) {
                rest = tail;
                self.markup = Markup::ToolBlock;
                continue;
            }
            let Some((_, tail)) = rest[end_marker..].split_once('>') else {
                if OPEN_BLOCK.starts_with(tag) {
                    break tag;
                }
                self.markup = Markup::LooseTag;
                break "";
            };
            rest = tail;
        };
        self.pending = pending.to_owned();
        out
    }
}

fn split_marker_suffix<'a>(text: &'a str, markers: &[&str]) -> (&'a str, &'a str) {
    // Every marker starts with its only '<', so at most one suffix can match.
    let max = markers.iter().map(|marker| marker.len()).max().unwrap_or(0);
    let Some(offset) = text.bytes().rev().take(max).position(|byte| byte == b'<') else {
        return (text, "");
    };
    let (head, suffix) = text.split_at(text.len() - offset - 1);
    if markers
        .iter()
        .any(|marker| suffix.len() < marker.len() && marker.starts_with(suffix))
    {
        (head, suffix)
    } else {
        (text, "")
    }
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

fn strip_delimited<'a>(
    text: Cow<'a, str>,
    next: impl Fn(&str) -> Option<(usize, usize)>,
    close: &str,
) -> Cow<'a, str> {
    let mut out = String::new();
    let mut rest = text.as_ref();
    while let Some((start, end_marker)) = next(rest) {
        out.push_str(&rest[..start]);
        let Some((_, tail)) = rest[end_marker..].split_once(close) else {
            // An unterminated region consumes the rest of this answer.
            return Cow::Owned(out);
        };
        rest = tail;
    }
    if rest.len() == text.len() {
        return text;
    }
    out.push_str(rest);
    Cow::Owned(out)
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
