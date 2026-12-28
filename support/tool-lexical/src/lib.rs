//! Pure lexical ranking for tool metadata. Callers own eligibility and priority.

use std::{borrow::Cow, cell::Cell, collections::HashSet};

use proteus_contracts::domain::ToolSpec;
use serde_json::Value;

pub fn tokenize(value: &str) -> HashSet<String> {
    // An explicit tool search may carry a long report or log excerpt. Its
    // lowercase ASCII already has the exact spelling used for tokenization.
    let lowercase = if value.len() >= 8 * 1024 && already_lowercase_ascii(value.as_bytes()) {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(value.to_lowercase())
    };
    words(&lowercase).map(str::to_owned).collect()
}

fn already_lowercase_ascii(bytes: &[u8]) -> bool {
    fn needs_lowercase(byte: u8) -> bool {
        !byte.is_ascii() | byte.is_ascii_uppercase()
    }

    let (groups, tail) = bytes.as_chunks::<32>();
    // Combine a bounded group without short-circuiting its byte checks so
    // the compiler can scan it in parallel. Stop at the first affected group.
    groups.iter().all(|group| {
        !group
            .iter()
            .copied()
            .fold(false, |needs, byte| needs | needs_lowercase(byte))
    }) && !tail.iter().copied().any(needs_lowercase)
}

#[cfg(test)]
#[test]
fn lowercase_ascii_probe_checks_all_bytes_in_groups_and_tail() {
    let mut input = [b'a'; 97];
    for offset in [0, 1, 15, 16, 31, 32, 63, 64, 95, 96] {
        for byte in 0..=u8::MAX {
            input[offset] = byte;
            assert_eq!(
                already_lowercase_ascii(&input),
                byte.is_ascii() && !byte.is_ascii_uppercase(),
                "{byte} at {offset}"
            );
        }
        input[offset] = b'a';
    }
}

#[cfg(test)]
#[test]
fn wide_queries_match_the_stock_whole_string_case_mapping() {
    let prefix = "error read_file body x!? \t".repeat(800);
    for suffix in [
        "",
        "upper VALUE",
        "греческий ΟΣ",
        "java İı",
        "éclair",
        "a\0b c",
    ] {
        for value in [format!("{prefix}{suffix}"), format!("{suffix}{prefix}")] {
            let stock = words(&value.to_lowercase())
                .map(str::to_owned)
                .collect::<HashSet<_>>();
            assert_eq!(tokenize(&value), stock, "{suffix:?}");
        }
    }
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
    const ASCII_WINDOW: usize = 16 * 1024;
    let first_special = value
        .bytes()
        .position(|b| !b.is_ascii() || b.is_ascii_uppercase());
    let lowercase = match first_special {
        None => Cow::Borrowed(value),
        Some(first)
            if value.len() > ASCII_WINDOW
                && value.as_bytes()[first].is_ascii()
                && value.as_bytes()[first..].is_ascii() =>
        {
            collect_ascii_windows(value, query, matched, ASCII_WINDOW, first);
            return;
        }
        Some(_) => Cow::Owned(value.to_lowercase()),
    };
    collect_match_words(&lowercase, query, matched);
}

#[inline]
fn collect_match_words<'q>(
    text: &str,
    query: &'q HashSet<String>,
    matched: &mut HashSet<&'q str>,
) -> bool {
    for word in words(text) {
        if let Some(term) = query.get(word) {
            #[cfg(test)]
            if matched.capacity() == 0 {
                FRESH_MATCH_TABLES.update(|n| n + 1);
            }
            matched.insert(term.as_str());
            if matched.len() == query.len() {
                return true;
            }
        }
    }
    false
}

fn collect_ascii_windows<'q>(
    mut value: &str,
    query: &'q HashSet<String>,
    matched: &mut HashSet<&'q str>,
    window: usize,
    mut lowercase_prefix: usize,
) {
    // The caller checked ASCII before touching any window; Unicode still
    // lowercases the whole string for contextual mappings.
    let delimiter = |byte: &u8| !byte.is_ascii_alphanumeric() && *byte != b'_';
    let mut lowercase = String::new();
    while !value.is_empty() {
        let end = if value.len() <= window {
            value.len()
        } else if let Some(end) = value.as_bytes()[..window].iter().rposition(delimiter) {
            end + 1
        } else {
            // One word spans the whole window. Compare it directly instead
            // of allocating a second potentially multi-megabyte string.
            let end = value.as_bytes()[window..]
                .iter()
                .position(delimiter)
                .map_or(value.len(), |end| window + end);
            if let Some(term) = query
                .iter()
                .find(|term| term.eq_ignore_ascii_case(&value[..end]))
            {
                remember_match(term, query, matched);
                if matched.len() == query.len() {
                    return;
                }
            }
            value = &value[end..];
            lowercase_prefix = lowercase_prefix.saturating_sub(end);
            continue;
        };
        let (part, rest) = value.split_at(end);
        let part = if part.as_bytes()[lowercase_prefix.min(end)..]
            .iter()
            .any(u8::is_ascii_uppercase)
        {
            if lowercase.capacity() == 0 {
                lowercase.reserve_exact(window);
            }
            lowercase.clear();
            lowercase.push_str(part);
            lowercase.make_ascii_lowercase();
            lowercase.as_str()
        } else {
            part
        };
        if collect_match_words(part, query, matched) {
            return;
        }
        value = rest;
        lowercase_prefix = lowercase_prefix.saturating_sub(end);
    }
}

fn remember_match<'q>(word: &str, query: &'q HashSet<String>, matched: &mut HashSet<&'q str>) {
    if let Some(term) = query.get(word) {
        #[cfg(test)]
        if matched.capacity() == 0 {
            FRESH_MATCH_TABLES.update(|n| n + 1);
        }
        matched.insert(term.as_str());
    }
}

struct SchemaWords<'a, 'q> {
    query: &'q HashSet<String>,
    matched: &'a mut HashSet<&'q str>,
    // A compact hint only; long query terms still have the normal path.
    lengths: u64,
    max_len: usize,
    lowercase: String,
}

fn schema_is_ascii(schema: &Value) -> bool {
    match schema {
        Value::String(text) => text.is_ascii(),
        Value::Array(values) => values.iter().all(schema_is_ascii),
        Value::Object(fields) => fields
            .iter()
            .all(|(key, value)| key.is_ascii() && schema_is_ascii(value)),
        _ => true,
    }
}

impl SchemaWords<'_, '_> {
    fn visit(&mut self, value: &Value) {
        match value {
            Value::String(value) => self.string(value),
            Value::Number(value) => self.ascii(&value.to_string()),
            Value::Bool(value) => remember_match(
                if *value { "true" } else { "false" },
                self.query,
                self.matched,
            ),
            Value::Null => remember_match("null", self.query, self.matched),
            Value::Array(values) => {
                for value in values {
                    self.visit(value);
                    if self.complete() {
                        break;
                    }
                }
            }
            Value::Object(values) => {
                for (key, value) in values {
                    self.string(key);
                    if self.complete() {
                        break;
                    }
                    self.visit(value);
                    if self.complete() {
                        break;
                    }
                }
            }
        }
    }

    fn complete(&self) -> bool {
        self.matched.len() == self.query.len()
    }

    fn string(&mut self, value: &str) {
        // JSON quotes and structural punctuation separate adjacent words,
        // so ordinary ASCII fields can be searched without serialization.
        let escape = Cell::new(false);
        for word in value.split(|ch: char| {
            if ch < ' ' || matches!(ch, '"' | '\\') {
                escape.set(true);
            }
            !ch.is_ascii_alphanumeric() && ch != '_'
        }) {
            if escape.get() {
                // Escape letters participate in the compact JSON vocabulary.
                // Render only this field, not the whole schema. Completed
                // words before its first escape are still valid.
                self.ascii(&serde_json::to_string(value).expect("JSON string serialization"));
                break;
            }
            self.word(word);
            if self.complete() {
                break;
            }
        }
    }

    fn ascii(&mut self, value: &str) {
        for word in words(value) {
            self.word(word);
            if self.complete() {
                break;
            }
        }
    }

    fn word(&mut self, word: &str) {
        if word.len() <= 2
            || word.len() > self.max_len
            || self.lengths & (1 << word.len().min(63)) == 0
        {
            return;
        }
        let word = if word.bytes().any(|byte| byte.is_ascii_uppercase()) {
            self.lowercase.clear();
            self.lowercase
                .extend(word.bytes().map(|byte| byte.to_ascii_lowercase() as char));
            self.lowercase.as_str()
        } else {
            word
        };
        remember_match(word, self.query, self.matched);
    }
}

fn collect_schema_matches<'q>(
    schema: &Value,
    query: &'q HashSet<String>,
    matched: &mut HashSet<&'q str>,
) {
    // A non-ASCII field can require contextual Unicode lowercasing. Detect
    // it without tokenizing preceding fields, then use the stock renderer.
    if !schema_is_ascii(schema) {
        collect_matches(&schema.to_string(), query, matched);
        return;
    }
    SchemaWords {
        query,
        matched,
        lengths: query
            .iter()
            .fold(0, |lengths, word| lengths | (1 << word.len().min(63))),
        max_len: query.iter().map(String::len).max().unwrap_or_default(),
        lowercase: String::new(),
    }
    .visit(schema);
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
    matched.clear();
    collect_schema_matches(&tool.input_schema, query_terms, &mut matched);
    score += matched.len() as f32 * weights[2];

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

#[test]
fn schema_score_keeps_compact_json_words_and_unicode_context() {
    use serde_json::json;

    let query = tokenize("alpha nquoted u0000code null false true 12345 a_b zeta ος field");
    for schema in [
        json!({"field":["A_B Alpha\nQUOTED", "x\0Code", false, true, null, 12345, "zeta"]}),
        json!({"A_B α":["Alpha\nQUOTED", "ΟΣ", "ZETA", "x\0Code", null, 12345]}),
        json!({"one": {"ALPHA":"quoted", "zeta\"field":"a_b"}, "empty":[]}),
    ] {
        let mut exact = HashSet::new();
        collect_matches(&schema.to_string(), &query, &mut exact);
        let mut projected = HashSet::new();
        collect_schema_matches(&schema, &query, &mut projected);
        assert_eq!(projected, exact, "schema {schema}");
    }
}

#[test]
fn wide_description_and_metadata_match_the_original_unicode_words() {
    use proteus_contracts::domain::ToolSafety;
    use serde_json::json;

    let query = tokenize("alpha omega hot_cold term quoted ος hello длинный");
    let long_word = "X_y".repeat(20_000);
    let fixtures = [
        r"alpha OMEGA / HOT_COLD\TERM  quoted HELLO ".repeat(600),
        "unmatched-0123_nonmatch ".repeat(900),
        format!("{}OMEGA", "unmatched-0123_nonmatch ".repeat(900)),
        format!("{}{}\tTERM omega ALPHA", " ".repeat(16_380), &long_word),
        format!("{}hello ΟΣ ДЛИННЫЙ", "HELLO ".repeat(5000)),
        format!("{} hot_cold ", long_word),
    ];
    for field in fixtures {
        let tool = ToolSpec::new("tool", field.as_str(), json!({}), ToolSafety::ReadOnly)
            .with_metadata(json!({"docs": [field.as_str()]}));
        let lowered = field.to_lowercase();
        let expected: HashSet<_> = words(&lowered)
            .filter(|word| query.contains(*word))
            .collect();
        let mut actual = HashSet::new();
        collect_matches(&field, &query, &mut actual);
        assert_eq!(actual, expected);
        assert_eq!(
            score(&tool, &query, [0.0, 2.0, 0.0]),
            4.0 * expected.len() as f32
        );
    }

    // A complete word may itself span several windows. Different case does
    // not split it, and no ordinary suffix is lost after it.
    let exact_long = "AbC_".repeat(8_200);
    let query = tokenize(&format!("{exact_long} AFTER"));
    let input = format!(" {exact_long} AftEr");
    let mut matched = HashSet::new();
    collect_matches(&input, &query, &mut matched);
    assert_eq!(matched.len(), 2);
}
