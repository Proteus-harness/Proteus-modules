use super::*;

fn remember_text(conn: &Mutex<Connection>, content: &str) {
    remember_impl(
        conn,
        &serde_json::json!({"kind": "fact", "content": content, "metadata": null}).to_string(),
    )
    .expect("remember");
}

fn recall_texts(conn: &Mutex<Connection>, text: &str) -> Vec<String> {
    let body = recall_impl(conn, &MemoryQuery::new(text, 20)).expect("recall");
    let items: Vec<MemoryItem> = serde_json::from_str(&body).expect("memory items");
    items.into_iter().map(|item| item.content).collect()
}

#[test]
fn punctuation_separates_indexed_words_instead_of_joining_them() {
    for (literal, joined) in [
        ("src/config.rs", "srcconfigrs"),
        ("Config::load", "Configload"),
        ("v1.2.3", "v123"),
        ("alpha\"beta", "alphabeta"),
        ("alpha+beta", "alphabeta"),
    ] {
        let conn = fresh_conn();
        remember_text(&conn, literal);
        remember_text(&conn, joined);
        assert_eq!(recall_texts(&conn, literal), vec![literal], "{literal}");
        assert_eq!(recall_texts(&conn, joined), vec![joined], "{joined}");
    }
}

#[test]
fn phrase_prefix_applies_only_to_last_token_and_preserves_adjacency() {
    let conn = fresh_conn();
    for content in [
        "src/config.rs",
        "src/config.rst",
        "src/configuration.rs",
        "src/extra/config.rs",
    ] {
        remember_text(&conn, content);
    }
    let mut actual = recall_texts(&conn, "src/config.r");
    actual.sort();
    assert_eq!(actual, vec!["src/config.rs", "src/config.rst"]);
}

#[test]
fn whitespace_and_and_existing_compound_phrases_keep_their_meaning() {
    let conn = fresh_conn();
    remember_text(&conn, "dark mode");
    assert_eq!(recall_texts(&conn, "mod dark"), vec!["dark mode"]);
    for literal in ["some_name", "some-name"] {
        let conn = fresh_conn();
        remember_text(&conn, literal);
        remember_text(&conn, "some other name");
        assert_eq!(recall_texts(&conn, literal), vec![literal]);
    }
}

#[test]
fn sqlite_owns_combining_mark_tokenization() {
    let conn = fresh_conn();
    let literal = "co\u{301}de";
    remember_text(&conn, literal);
    assert_eq!(recall_texts(&conn, literal), vec![literal]);
    assert_eq!(fts_match_expression(literal), format!("\"{literal}\"*"));
}

#[test]
fn nul_becomes_a_phrase_separator_not_a_merged_token_or_parse_error() {
    let conn = fresh_conn();
    remember_text(&conn, "alpha beta");
    remember_text(&conn, "alphabeta");
    assert_eq!(recall_texts(&conn, "alpha\0beta"), vec!["alpha beta"]);
    assert_eq!(fts_match_expression("alpha\0beta"), "\"alpha beta\"*");
}

#[test]
fn empty_span_gate_preserves_recent_fallback_and_legacy_empty_phrases() {
    let conn = fresh_conn();
    remember_text(&conn, "first");
    remember_text(&conn, "second");
    for query in ["", " \t\n", "!!!", "\"", "\0", "... / ::"] {
        assert_eq!(fts_match_expression(query), "");
        assert_eq!(recall_texts(&conn, query), vec!["second", "first"]);
    }
    for query in ["-", "_"] {
        assert_eq!(fts_match_expression(query), format!("\"{query}\"*"));
        assert!(recall_texts(&conn, query).is_empty());
    }
}

#[test]
fn stored_metadata_keeps_existing_recall_depth_boundary() {
    let store = SqliteMemoryStore { conn: fresh_conn() };
    let query = MemoryQuery::new("fixture", 1);
    for (depth, accepted) in [(125, true), (126, false)] {
        let metadata = format!("{}null{}", "[".repeat(depth), "]".repeat(depth));
        assert!(serde_json::from_str::<Value>(&metadata).is_ok());
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO memory_items (kind, content, metadata, created_at)
             VALUES ('fact', 'fixture', ?1, 0)",
                [&metadata],
            )
            .unwrap();
        let result = store.recall(&query);
        if accepted {
            assert_eq!(result.unwrap().len(), 1);
        } else {
            let error = result.unwrap_err();
            assert!(
                error.message.starts_with(
                    "failed to decode assembled SQLite memory recall result: recursion limit"
                ),
                "{error}"
            );
        }
        store
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM memory_items", [])
            .unwrap();
    }
}

#[test]
fn metadata_conversion_keeps_column_errors_for_invalid_text_and_types() {
    use rusqlite::{Error, types::Type};
    let conn = Connection::open_in_memory().unwrap();
    let invalid_column = |value: &str| {
        conn.query_row(
            &format!("SELECT 'fact', 'fixture', {value} AS metadata"),
            [],
            row_to_item,
        )
        .unwrap_err()
    };
    assert!(matches!(
        invalid_column("'broken-json'"),
        Error::FromSqlConversionFailure(2, Type::Text, inner) if inner.is::<serde_json::Error>()
    ));
    assert!(matches!(
        invalid_column("CAST(X'FF' AS TEXT)"),
        Error::Utf8Error(2, _)
    ));
    for (value, expected_type) in [("X'6e756c6c'", Type::Blob), ("NULL", Type::Null)] {
        assert!(matches!(
            invalid_column(value),
            Error::InvalidColumnType(2, column, ty) if column == "metadata" && ty == expected_type
        ));
    }
    let item = conn
        .query_row(
            r#"SELECT 'fact', 'fixture', '{"tag":"контекст 🙂"}'"#,
            [],
            row_to_item,
        )
        .unwrap();
    assert_eq!(item.metadata, serde_json::json!({"tag": "контекст 🙂"}));
}

#[test]
fn cancelled_recall_stops_between_expensive_metadata_normalizations() {
    let store = SqliteMemoryStore { conn: fresh_conn() };
    let item = MemoryItem::new(
        "fact",
        format!("snapshot {}", "text ".repeat(52_428)),
        serde_json::json!({"nested": {"owner": {"count": 7}}}),
    );
    for _ in 0..24 {
        store.remember(&item).unwrap();
    }
    for text in ["", "snapshot"] {
        NORMALIZED_RECALL_ROWS.with(|count| count.set(0));
        let query = MemoryQuery::new(text, 24);
        let error = store
            .recall_cancellable(&query, &|| {
                NORMALIZED_RECALL_ROWS.with(|count| Ok(count.get() > 0))
            })
            .err()
            .expect("recall must stop");
        assert_eq!(error.message, "memory recall was canceled");
        NORMALIZED_RECALL_ROWS.with(|count| assert_eq!(count.get(), 1));
        assert_eq!(store.recall(&query).unwrap(), vec![item.clone(); 24]);
    }
}

#[test]
fn sqlite_memory_prepares_note_and_search_without_owning_the_connection() {
    let store = SqliteMemoryStore { conn: fresh_conn() };
    let note = MemoryItem::new(
        "note",
        "deployment records",
        serde_json::json!({
            "remarks": "details ".repeat(24_576),
        }),
    );
    SQLITE_LOCKED_LOCAL_PREPARATIONS.with(|count| count.set(0));
    store.remember(&note).unwrap();
    let results = store
        .recall(&MemoryQuery::new("deployment record", 1))
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0] == note);
    SQLITE_LOCKED_LOCAL_PREPARATIONS.with(|count| assert_eq!(count.get(), 0));
}
