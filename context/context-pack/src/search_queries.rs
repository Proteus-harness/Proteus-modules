#[cfg(test)]
std::thread_local! {
    static CLASSIFIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn classify_bytes(token: &str) -> impl Iterator<Item = u8> + '_ {
    token.bytes().inspect(|_| {
        #[cfg(test)]
        CLASSIFIED.with(|count| count.set(count.get() + 1));
    })
}

pub(crate) fn extract_search_queries(task: &str) -> Vec<&str> {
    let mut queries: Vec<&str> = Vec::new();
    for raw in task.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')) {
        let token = raw.trim_matches(|ch: char| ch == '_' || ch == '-');
        if token.len() < 3 {
            continue;
        }
        let mut looks_code_like = false;
        let mut all_lowercase = true;
        for byte in classify_bytes(token) {
            if matches!(byte, b'A'..=b'Z' | b'_' | b'-') {
                looks_code_like = true;
                break;
            }
            all_lowercase &= byte.is_ascii_lowercase();
        }
        let looks_like_word = !looks_code_like
            && token.len() >= 4
            && all_lowercase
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
}
