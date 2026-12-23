//! Pure lexical ranking for tool metadata. Callers own eligibility and priority.

use std::{borrow::Cow, collections::HashSet};

use proteus_contracts::domain::ToolSpec;
use serde_json::Value;

pub fn tokenize(value: &str) -> HashSet<String> {
    words(&value.to_lowercase()).map(str::to_owned).collect()
}

fn words(lowercase: &str) -> impl Iterator<Item = &str> {
    lowercase
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|term| term.len() > 2)
}

fn collect_matches<'q>(value: &str, query: &'q HashSet<String>, matched: &mut HashSet<&'q str>) {
    if matched.len() == query.len() {
        return;
    }
    let lowercase = if value
        .bytes()
        .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
    {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(value.to_lowercase())
    };
    for word in words(&lowercase) {
        if let Some(term) = query.get(word) {
            #[cfg(test)]
            if matched.capacity() == 0 {
                FRESH_MATCH_TABLES.update(|n| n + 1);
            }
            matched.insert(term.as_str());
            if matched.len() == query.len() {
                break;
            }
        }
    }
}

fn collect_metadata_matches<'q>(
    value: &Value,
    query: &'q HashSet<String>,
    matched: &mut HashSet<&'q str>,
) {
    #[cfg(test)]
    METADATA_VISITS.update(|n| n + 1);
    match value {
        Value::String(text) => collect_matches(text, query, matched),
        Value::Array(items) => {
            for item in items {
                collect_metadata_matches(item, query, matched);
                if matched.len() == query.len() {
                    break;
                }
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                collect_matches(key, query, matched);
                if matched.len() == query.len() {
                    break;
                }
                collect_metadata_matches(value, query, matched);
                if matched.len() == query.len() {
                    break;
                }
            }
        }
        _ => {}
    }
}

/// Weights apply to name, description and schema; metadata has weight two.
pub fn score(tool: &ToolSpec, query_terms: &HashSet<String>, weights: [f32; 3]) -> f32 {
    if query_terms.is_empty() {
        return 0.0;
    }
    // Each query word counts once per field, even across nested metadata.
    let mut matched = HashSet::new();
    let mut overlap = |text: &str| {
        matched.clear();
        collect_matches(text, query_terms, &mut matched);
        matched.len() as f32
    };
    let mut score = overlap(&tool.name) * weights[0];
    score += overlap(&tool.description) * weights[1];
    score += overlap(&tool.input_schema.to_string()) * weights[2];

    matched.clear();
    collect_metadata_matches(&tool.metadata, query_terms, &mut matched);
    score + matched.len() as f32 * 2.0
}

#[cfg(test)]
thread_local! {
    static METADATA_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn metadata_scan_stops_after_matching_all_query_terms() {
    let mut entries = vec![serde_json::json!({"search": ["LOCAL"]})];
    entries.extend((0..4096).map(|_| serde_json::json!({"unrelated": {"child": ["nested"]}})));
    let metadata = Value::Array(entries);
    let query = tokenize("local search");
    let mut matched = HashSet::new();
    METADATA_VISITS.set(0);
    collect_metadata_matches(&metadata, &query, &mut matched);
    assert_eq!(matched, HashSet::from(["local", "search"]));
    assert_eq!(METADATA_VISITS.get(), 4);
}

#[cfg(test)]
thread_local! {
    static FRESH_MATCH_TABLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn ranking_reuses_match_table_without_sharing_hits_across_fields() {
    use proteus_contracts::domain::ToolSafety;
    use serde_json::json;

    let mut tool = ToolSpec::new(
        "search",
        "SEARCH search local",
        json!({"description": "LOCAL search local"}),
        ToolSafety::ReadOnly,
    );
    tool.metadata = json!({"search": ["LOCAL", "local", "search"]});
    let terms = tokenize("local search missing");
    FRESH_MATCH_TABLES.set(0);
    // 1 name match, 2 distinct description, 2 schema and 2 metadata.
    assert_eq!(score(&tool, &terms, [6.0, 2.0, 1.0]), 16.0);
    assert_eq!(FRESH_MATCH_TABLES.get(), 1);
}
