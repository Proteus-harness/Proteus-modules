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
        if !self.pending.is_empty() {
            self.pending.push_str(&text);
            text = std::mem::take(&mut self.pending);
        } else if self.markup != Markup::LooseTag && (!text.contains('<') || !text.contains('｜'))
        {
            // Without a fullwidth bar only '<' and '</' can start a split marker.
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
        let mut rest = text.as_str();
        let mut untouched = self.markup == Markup::Text;
        let mut out = String::new();
        let pending = loop {
            // A delimiter can end in this delta or a later one. Only the
            // multi-byte block closer needs a possible partial suffix.
            rest = match self.markup {
                Markup::Text => rest,
                Markup::LooseTag => match rest.split_once('>') {
                    Some((_, tail)) => tail,
                    None => break "",
                },
                Markup::ToolBlock => match rest.split_once(CLOSE_BLOCK) {
                    Some((_, tail)) => tail,
                    None => break split_marker_suffix(rest, &[CLOSE_BLOCK]).1,
                },
            };
            self.markup = Markup::Text;

            let Some((start, end_marker)) = next_dsml_tag(rest) else {
                // Loose tag prefixes are also prefixes of the block markers.
                let (visible, suffix) = split_marker_suffix(rest, &[OPEN_BLOCK, CLOSE_BLOCK]);
                // Literal '<' and '｜' sent us through the marker parser.
                // If it consumed nothing, return the existing tight buffer.
                if untouched && suffix.is_empty() && text.len() == text.capacity() {
                    return text;
                }
                out.push_str(visible);
                break suffix;
            };

            untouched = false;
            out.push_str(&rest[..start]);
            let tag = &rest[start..];
            if let Some(tail) = tag.strip_prefix(OPEN_BLOCK) {
                rest = tail;
                self.markup = Markup::ToolBlock;
            } else if OPEN_BLOCK.starts_with(tag) {
                break tag;
            } else {
                rest = &rest[end_marker..];
                self.markup = Markup::LooseTag;
            }
        };
        self.pending = pending.to_owned();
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
    let candidate = |split| {
        let prefix = &text[..split];
        prefix
            .strip_suffix("<｜｜")
            .or_else(|| prefix.strip_suffix("</｜｜"))
            .map(|before| (before.len(), split + TAIL.len()))
    };
    if text.len() >= 1024 {
        // The needle begins with ASCII, so each byte match starts on a
        // UTF-8 boundary. Delimiter recognition still checks the same prefix.
        static SEARCH: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
            std::sync::LazyLock::new(|| memchr::memmem::Finder::new(TAIL.as_bytes()));
        SEARCH.find_iter(text.as_bytes()).find_map(candidate)
    } else {
        text.match_indices(TAIL)
            .find_map(|(split, _)| candidate(split))
    }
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

#[cfg(test)]
#[test]
fn a_tight_literal_delta_survives_marker_screening_without_a_copy() {
    let input = "display <table>｜колонка｜🧪\n".repeat(16384);
    assert_eq!(input.len(), input.capacity());
    let address = input.as_ptr();
    let expected = input.clone();
    let mut filter = DsmlStreamFilter::default();
    let filtered = filter.filter(input);
    assert_eq!(filtered, expected);
    assert_eq!(filtered.as_ptr(), address);
    assert_eq!(filter.finish(), "");

    // Do not retain oversized spare capacity, or lose a possible split tag.
    let mut loose = String::with_capacity(expected.len() * 5);
    loose.push_str(&expected);
    assert_eq!(filter.filter(loose).capacity(), expected.len());
    assert_eq!(filter.filter(format!("{expected}<｜")), expected);
    assert_eq!(filter.filter("｜DSML｜｜tool_calls>hidden".into()), "");
    assert_eq!(filter.filter(format!("{CLOSE_BLOCK}visible")), "visible");
}

#[cfg(test)]
#[test]
fn batch_marker_search_matches_literal_search_and_prefix_checks() {
    let original = |text: &str| {
        text.match_indices("DSML｜｜").find_map(|(split, tail)| {
            let prefix = &text[..split];
            prefix
                .strip_suffix("<｜｜")
                .or_else(|| prefix.strip_suffix("</｜｜"))
                .map(|head| (head.len(), split + tail.len()))
        })
    };
    for start in ["", "plain text｜", "<｜", "</｜｜", "🦀 D"] {
        for body in [
            "",
            "DSML｜｜",
            "DSML｜｜ordinary text<｜｜DSML｜｜a>",
            "<｜｜DSML｜｜one> words </｜｜DSML｜｜two>",
            "｜｜DSML｜｜ <｜｜DSML｜｜😀",
        ] {
            for length in [0, 1019, 1023, 1024, 1025, 8193] {
                let fixture = format!("{start}{}{body}", "x".repeat(length));
                assert_eq!(next_dsml_tag(&fixture), original(&fixture));
            }
        }
    }
}
