#[cfg(test)]
std::thread_local! {
    static CLASSIFIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Search words are ASCII by definition. A byte found by the ASCII start
// predicate, and the position just after an ASCII word byte, are UTF-8
// boundaries even if the cursor crossed multibyte punctuation.
fn next_search_token<'a>(task: &'a str, cursor: &mut usize) -> Option<(&'a str, bool, bool)> {
    let bytes = task.as_bytes();
    let start = *cursor
        + bytes[*cursor..]
            .iter()
            .position(u8::is_ascii_alphanumeric)?;
    let mut end = start;
    let mut separator = false;
    let mut code_like = false;
    let mut has_digit = false;
    *cursor = bytes.len();

    for (index, &byte) in bytes[start..].iter().enumerate() {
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
