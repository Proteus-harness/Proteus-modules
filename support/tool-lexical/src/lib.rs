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
    match value {
        Value::String(text) => collect_matches(text, query, matched),
        Value::Array(items) => {
            for item in items {
                collect_metadata_matches(item, query, matched);
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                collect_matches(key, query, matched);
                collect_metadata_matches(value, query, matched);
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
    let overlap = |text: &str| {
        let mut matched = HashSet::new();
        collect_matches(text, query_terms, &mut matched);
        matched.len() as f32
    };
    let mut score = overlap(&tool.name) * weights[0];
    score += overlap(&tool.description) * weights[1];
    score += overlap(&tool.input_schema.to_string()) * weights[2];

    let mut matched = HashSet::new();
    collect_metadata_matches(&tool.metadata, query_terms, &mut matched);
    score + matched.len() as f32 * 2.0
}
