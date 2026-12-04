pub(crate) fn extract_search_queries(task: &str) -> Vec<&str> {
    let mut queries: Vec<&str> = Vec::new();
    for raw in task.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')) {
        let token = raw.trim_matches(|ch: char| ch == '_' || ch == '-');
        if token.len() < 3 {
            continue;
        }
        let looks_code_like =
            token.contains(['_', '-']) || token.chars().any(|ch| ch.is_ascii_uppercase());
        let looks_like_word = token.len() >= 4
            && token.chars().all(|ch| ch.is_ascii_lowercase())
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
