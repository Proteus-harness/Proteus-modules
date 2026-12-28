#[cfg(test)]
std::thread_local! {
    static CLASSIFIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Search words are ASCII by definition. A byte found by the ASCII start
// predicate, and the position just after an ASCII word byte, are UTF-8
// boundaries even if the cursor crossed multibyte punctuation.
fn next_search_token<'a>(task: &'a str, cursor: &mut usize) -> Option<(&'a str, bool, bool)> {
    let bytes = task.as_bytes();
    let start = *cursor + next_word_start(&bytes[*cursor..])?;
    let suffix = &bytes[start..];
    // A pasted identifier or a long uninterrupted run needs no per-byte
    // state changes as long as every byte is a lowercase ASCII letter.
    // An ordinary short token or the first group with any other byte
    // remains on the exact scalar classifier.
    let lowercase_prefix = if suffix.len() >= 4096 && suffix[31].is_ascii_lowercase() {
        lowercase_word_groups(suffix)
    } else {
        0
    };
    let mut end = start + lowercase_prefix;
    #[cfg(test)]
    CLASSIFIED.with(|count| count.set(count.get() + lowercase_prefix));

    let mut separator = false;
    let mut code_like = false;
    let mut has_digit = false;
    *cursor = bytes.len();

    for (offset, &byte) in suffix[lowercase_prefix..].iter().enumerate() {
        let index = lowercase_prefix + offset;
        match byte {
            b'a'..=b'z' => {}
            b'A'..=b'Z' => code_like = true,
            b'0'..=b'9' => has_digit = true,
            b'_' | b'-' => {
                // A separator is only internal if an alphanumeric follows it.
                separator = true;
                continue;
            }
            _ => {
                *cursor = start + index + 1;
                break;
            }
        }
        #[cfg(test)]
        CLASSIFIED.with(|count| count.set(count.get() + 1));

        code_like |= separator;
        end = start + index + 1;
    }
    Some((&task[start..end], code_like, has_digit))
}

#[inline(never)]
fn lowercase_word_groups(bytes: &[u8]) -> usize {
    let (blocks, _) = bytes.as_chunks::<32>();
    blocks
        .iter()
        .position(|block| {
            !block
                .iter()
                .fold(true, |same, byte| same & byte.is_ascii_lowercase())
        })
        .unwrap_or(blocks.len())
        * 32
}

fn next_word_start(bytes: &[u8]) -> Option<usize> {
    // Real query terms are usually close to the cursor. Keep those and
    // short tasks on the early-exit path before probing full blocks.
    const SHORT_PREFIX: usize = 16;
    let (prefix, remaining) = bytes.split_at(bytes.len().min(SHORT_PREFIX));
    prefix
        .iter()
        .position(u8::is_ascii_alphanumeric)
        .or_else(|| {
            (!remaining.is_empty())
                .then(|| word_start_in_blocks(remaining))?
                .map(|index| SHORT_PREFIX + index)
        })
}

#[inline(never)]
fn word_start_in_blocks(bytes: &[u8]) -> Option<usize> {
    let (blocks, tail) = bytes.as_chunks::<32>();
    for (index, block) in blocks.iter().enumerate() {
        // These two unsigned byte ranges are exactly ASCII letters/digits.
        // Once a group can contain a match, use the same scalar predicate
        // for the first position. No UTF-8 scalar can contain an ASCII byte.
        let has_start = block.iter().fold(false, |found, &byte| {
            found | ((byte | 0x20).wrapping_sub(b'a') < 26) | (byte.wrapping_sub(b'0') < 10)
        });
        if has_start {
            let offset = block
                .iter()
                .position(u8::is_ascii_alphanumeric)
                .expect("group contains an ASCII word starter");
            return Some(index * 32 + offset);
        }
    }
    tail.iter()
        .position(u8::is_ascii_alphanumeric)
        .map(|offset| blocks.len() * 32 + offset)
}

pub(crate) fn extract_search_queries(task: &str) -> Vec<&str> {
    let mut queries: Vec<&str> = Vec::new();
    let mut cursor = 0;
    while let Some((token, looks_code_like, has_digit)) = next_search_token(task, &mut cursor) {
        if token.len() < 3 {
            continue;
        }
        let looks_like_word = !looks_code_like
            && token.len() >= 4
            && !has_digit
            && !REPO_SEARCH_STOPWORDS.contains(&token);
        // At most three previous queries can precede a new one. Compare
        // their original text in place instead of storing lowercase copies.
        if (looks_code_like || looks_like_word)
            && !queries.iter().any(|seen| seen.eq_ignore_ascii_case(token))
        {
            queries.push(token);
            if queries.len() == 4 {
                return queries;
            }
        }
    }
    if queries.is_empty() {
        let fallback = task.trim();
        if !fallback.is_empty() {
            let end = fallback
                .char_indices()
                .nth(80)
                .map_or(fallback.len(), |(index, _)| index);
            queries.push(&fallback[..end]);
        }
    }
    queries
}

const REPO_SEARCH_STOPWORDS: &[&str] = &[
    "about", "after", "also", "before", "between", "could", "does", "done", "from", "have", "into",
    "just", "like", "more", "need", "only", "over", "should", "some", "that", "then", "there",
    "this", "what", "when", "where", "while", "with", "without", "would",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowercase_groups_stop_before_separators_uppercase_and_digits() {
        for stop in [31, 32, 33, 64, 77, 512, 4_128] {
            for byte in [b'A', b'7', b'_', b'-', b' ', b'.', 0xd0, 0xf0] {
                let mut source = vec![b'a'; 4_256];
                source[stop] = byte;
                assert_eq!(lowercase_word_groups(&source), stop / 32 * 32);
            }
        }
        let left = "x".repeat(4_300);
        for (joined, expected) in [
            (format!("{left}Z"), Some(format!("{left}Z"))),
            (format!("{left}7"), None),
            (format!("{left}-z"), Some(format!("{left}-z"))),
            (format!("{left}__"), Some(left.clone())),
            (format!("{left}🦀"), Some(left.clone())),
        ] {
            // A second word prevents the 80-scalar fallback from hiding
            // a wrongly classified first token.
            let task = format!("{joined} ZOOM");
            let queries = extract_search_queries(&task);
            let mut reference = Vec::new();
            reference.extend(expected.as_deref());
            reference.push("ZOOM");
            assert_eq!(queries, reference);
        }
    }

    #[test]
    fn word_start_groups_match_the_scalar_predicate_for_every_byte() {
        for len in [0, 15, 16, 17, 47, 48, 49, 80, 81, 143, 511, 512] {
            let mut input = vec![b'_'; len];
            assert_eq!(next_word_start(&input), None);
            for first in [0, 15, 16, 17, 31, 32, 47, 48, 49, len.saturating_sub(1)] {
                if first >= len {
                    continue;
                }
                for byte in 0..=u8::MAX {
                    input[first] = byte;
                    assert_eq!(
                        next_word_start(&input),
                        byte.is_ascii_alphanumeric().then_some(first)
                    );
                }
                input[first] = b'_';
            }
        }
    }

    #[test]
    fn grouped_search_preserves_unicode_fallback_and_late_ascii_tokens() {
        let prose = "Разбор кода на русском; дополнительных строк нет. ".repeat(502);
        assert_eq!(
            extract_search_queries(&prose),
            [&prose[..prose.char_indices().nth(80).unwrap().0]],
        );
        let task = format!("{prose} ～🦀 _LateCache_ 7 -- route path-id PACK");
        assert_eq!(
            extract_search_queries(&task),
            ["LateCache", "route", "path-id", "PACK"]
        );
    }

    #[test]
    fn long_ascii_word_has_one_classification_pass() {
        let word = "q".repeat(1024 * 1024);
        let input = format!("я{word} 🦀");
        CLASSIFIED.with(|count| count.set(0));
        let queries = extract_search_queries(&input);
        assert!(queries == [&word]);
        assert_eq!(CLASSIFIED.with(std::cell::Cell::get), word.len());
    }

    #[test]
    fn first_spelling_of_each_query_wins_until_four_distinct_results() {
        assert_eq!(
            extract_search_queries(
                "this __BuildCache__ buildcache BUILDCACHE route Route API api response Later"
            ),
            ["BuildCache", "route", "API", "response"]
        );
        assert_eq!(
            extract_search_queries("разбор\u{2003}текста"),
            ["разбор\u{2003}текста"]
        );
        let fallback = format!("\u{2003}{}🦀\t", "🍀я".repeat(40));
        let result = extract_search_queries(&fallback);
        assert_eq!(result, ["🍀я".repeat(40)]);
        assert!(std::ptr::eq(result[0].as_ptr(), fallback.trim().as_ptr()));
        assert!(extract_search_queries(" \t").is_empty());
    }

    #[test]
    fn byte_token_walk_matches_scalar_reference_across_boundaries() {
        fn reference(task: &str) -> Vec<&str> {
            let mut queries: Vec<&str> = Vec::new();
            for raw in
                task.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
            {
                let token = raw.trim_matches(['_', '-']);
                if token.len() < 3 {
                    continue;
                }
                let code_like = token
                    .bytes()
                    .any(|ch| matches!(ch, b'A'..=b'Z' | b'_' | b'-'));
                let ordinary = token.len() >= 4
                    && token.bytes().all(|ch| ch.is_ascii_lowercase())
                    && !REPO_SEARCH_STOPWORDS.contains(&token);
                if (code_like || ordinary)
                    && !queries.iter().any(|seen| seen.eq_ignore_ascii_case(token))
                {
                    queries.push(token);
                    if queries.len() == 4 {
                        break;
                    }
                }
            }
            if queries.is_empty() {
                let fallback = task.trim();
                if !fallback.is_empty() {
                    let boundary = fallback
                        .char_indices()
                        .nth(80)
                        .map_or(fallback.len(), |(i, _)| i);
                    queries.push(&fallback[..boundary]);
                }
            }
            queries
        }

        let symbols = [
            "a", "long", "A", "Token", "0", "15", "_", "-", "=", "\t", "\r\n", "\u{2003}", "🐈",
            "п", "é", "\u{301}", "\0", "（", "with", "WITH", "also",
        ];
        let mut seed = 7u32;
        for length in (0..64).cycle().take(2048) {
            let line = (0..length)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    symbols[((seed >> 16) as usize) % symbols.len()]
                })
                .collect::<String>();
            let result = extract_search_queries(&line);
            let expected = reference(&line);
            assert_eq!(result, expected, "{line:?}");
            for (actual, original) in result.iter().zip(expected) {
                assert_eq!(actual.as_ptr(), original.as_ptr(), "{line:?}");
            }
        }
    }
}
