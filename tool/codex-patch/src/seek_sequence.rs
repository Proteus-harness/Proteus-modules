// Adapted from OpenAI Codex 67cc3c318dc8b5532db6ade4182b1dc6f3870889.
// Apache-2.0; see ../UPSTREAM.md, ../LICENSE and ../NOTICE.
/// Attempt to find the sequence of `pattern` lines within `lines` beginning at or after `start`.
/// Returns the starting index of the match or `None` if not found. Matches are attempted with
/// decreasing strictness: exact match, then ignoring trailing whitespace, then ignoring leading
/// and trailing whitespace. When `eof` is true, we first try starting at the end-of-file (so that
/// patterns intended to match file endings are applied at the end).
///
/// Special cases handled defensively:
///  • Empty `pattern` → returns `Some(start)` (no-op match)
///  • `pattern.len() > lines.len()` → returns `None` (cannot match, avoids
///    out‑of‑bounds panic that occurred pre‑2025‑04‑12)
pub(crate) fn seek_sequence(
    lines: &[&str],
    pattern: &[String],
    start: usize,
    eof: bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }

    if pattern.len() > lines.len() {
        return None;
    }
    let search_start = if eof {
        lines.len() - pattern.len()
    } else {
        start
    };
    let tail = lines.get(search_start..)?;
    if tail.len() < pattern.len() {
        return None;
    }

    if let [needle] = pattern {
        return seek_line(tail, needle).map(|offset| search_start + offset);
    }

    // Apply the first successful equivalence, not simply the first window
    // accepted by any pass. In particular, an exact match later in the
    // document still wins over an earlier whitespace-normalized match.
    let mut prefix = Vec::new();
    search_pass(tail, pattern, &mut prefix, |a, b| a == b)
        .or_else(|| {
            search_pass(tail, pattern, &mut prefix, |a, b| {
                a.trim_end() == b.trim_end()
            })
        })
        .or_else(|| search_pass(tail, pattern, &mut prefix, |a, b| a.trim() == b.trim()))
        .or_else(|| {
            search_pass(tail, pattern, &mut prefix, |a, b| {
                normalise(a).eq(normalise(b))
            })
        })
        .map(|offset| search_start + offset)
}

// Context anchors and single edited lines have no window to compare. Keep
// the global pass priority and prepare the pattern once per tolerance.
fn seek_line(lines: &[&str], needle: &str) -> Option<usize> {
    if let Some(index) = lines.iter().position(|&line| line == needle) {
        return Some(index);
    }
    let needle = needle.trim_end();
    if let Some(index) = lines.iter().position(|line| line.trim_end() == needle) {
        return Some(index);
    }
    let needle = needle.trim_start();
    if let Some(index) = lines.iter().position(|line| line.trim() == needle) {
        return Some(index);
    }
    let needle = normalise(needle);
    lines
        .iter()
        .position(|line| normalise(line).eq(needle.clone()))
}

fn search_pass(
    lines: &[&str],
    pattern: &[String],
    prefix: &mut Vec<usize>,
    equal: impl Fn(&str, &str) -> bool,
) -> Option<usize> {
    // Small hunks and EOF's one candidate need no preprocessing.
    if pattern.len() < 32 || lines.len() - pattern.len() < 32 {
        return lines
            .windows(pattern.len())
            .position(|window| window.iter().zip(pattern).all(|(a, b)| equal(a, b)));
    }

    // Long repeated context must not recheck almost the entire pattern at
    // each offset. Build the prefix table under the *same* equivalence as
    // this pass, reusing its allocation for the next tolerance level.
    prefix.resize(pattern.len(), 0);
    let advance = |line: &str, mut matched: usize, prefix: &[usize]| loop {
        if equal(line, &pattern[matched]) {
            break matched + 1;
        }
        if matched == 0 {
            break 0;
        }
        matched = prefix[matched - 1];
    };
    for i in 1..pattern.len() {
        prefix[i] = advance(&pattern[i], prefix[i - 1], prefix);
    }
    let mut matched = 0;
    for (i, line) in lines.iter().enumerate() {
        matched = advance(line, matched, prefix);
        if matched == pattern.len() {
            return Some(i + 1 - matched);
        }
    }
    None
}

// The last pass maps common typographic punctuation to ASCII. Compare the
// normalized characters lazily rather than allocating normalized copies.
pub(super) fn normalise(s: &str) -> impl Iterator<Item = char> + Clone + '_ {
    s.trim().chars().map(|c| match c {
        // Various dash / hyphen code-points → ASCII '-'
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        // Fancy single quotes → '\''
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        // Fancy double quotes → '"'
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        // Non-breaking space and other odd spaces → normal space
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
        | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
        | '\u{3000}' => ' ',
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::seek_sequence;

    #[test]
    fn a_later_exact_wide_match_beats_earlier_normalized_context() {
        let pattern = vec!["entry".to_owned(); 64];
        let mut lines = vec!["entry "; 64];
        lines.extend(["entry"; 64]);
        assert_eq!(seek_sequence(&lines, &pattern, 0, false), Some(64));
        assert_eq!(seek_sequence(&lines, &pattern, 1, true), Some(64));
    }

    #[test]
    fn single_line_keeps_pass_priority_whitespace_and_eof() {
        let rows = [
            "",
            "  ",
            "x-y",
            "x-y ",
            "x—y",
            " x−y ",
            "\t x-y",
            "x-y\r",
            "\u{2003}я🦀",
            "я🦀\n",
            "я🦀",
            "left\u{00a0}right",
            "left right",
            "\u{201c}é\u{201d}",
            "\"é\"",
        ];
        let reference = |lines: &[&str], needle: &str, start, eof| {
            if lines.is_empty() {
                return None;
            }
            let start = if eof { lines.len() - 1 } else { start };
            let search = lines.get(start..)?;
            search
                .iter()
                .position(|&line| line == needle)
                .or_else(|| {
                    search
                        .iter()
                        .position(|line| line.trim_end() == needle.trim_end())
                })
                .or_else(|| search.iter().position(|line| line.trim() == needle.trim()))
                .or_else(|| {
                    search
                        .iter()
                        .position(|line| super::normalise(line).eq(super::normalise(needle)))
                })
                .map(|offset| start + offset)
        };
        for &needle in &rows {
            let pattern = [needle.to_owned()];
            for &a in &rows {
                for &b in &rows {
                    for &c in &rows {
                        let history = [a, b, c];
                        for prefix in [0, 1, 2, 3, usize::MAX] {
                            for eof in [false, true] {
                                assert_eq!(
                                    seek_sequence(&history, &pattern, prefix, eof),
                                    reference(&history, needle, prefix, eof),
                                    "{history:?} {needle:?} {prefix} {eof}",
                                );
                            }
                        }
                    }
                }
            }
            assert_eq!(seek_sequence(&[], &pattern, 0, false), None);
        }
    }

    #[test]
    fn wide_fuzzy_search_retains_overlaps_start_and_eof() {
        let mut pattern = vec!["x-y".to_owned(); 64];
        pattern.push("end".to_owned());
        let mut lines = vec!["  x—y  "; 120];
        lines.extend(["end", "tail"]);
        assert_eq!(seek_sequence(&lines, &pattern, 0, false), Some(56));
        assert_eq!(seek_sequence(&lines, &pattern, 56, false), Some(56));
        assert_eq!(seek_sequence(&lines, &pattern, 57, false), None);
        assert_eq!(seek_sequence(&lines, &pattern, 0, true), None);
        assert_eq!(seek_sequence(&lines, &pattern, usize::MAX, false), None);
    }
}
