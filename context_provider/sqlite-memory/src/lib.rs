//! SQLite FTS5 memory store как reference process module.
//!
//! `proteus-core` не зависит от `rusqlite`; backend исполняется во внешнем
//! worker process.
//!
//! Экспорты `tool/sqlite_memory` и `context_provider/sqlite_memory`.
//!
//! Путь к базе задаётся config активного export; без него worker
//! использует `.proteus/memory.sqlite` относительно своего `cwd`.

use std::{path::PathBuf, sync::Mutex};

use anyhow::{Context, Result, anyhow};
use proteus_contracts::{
    domain::{MemoryItem, MemoryQuery},
    process_module::{ModuleRegistry, ProcessModuleError},
};
use rusqlite::{
    Connection, OpenFlags, params,
    types::{FromSql, FromSqlError, FromSqlResult, ValueRef},
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SqliteMemoryConfig {
    #[serde(default = "default_memory_db_path")]
    path: PathBuf,
}

fn default_memory_db_path() -> PathBuf {
    PathBuf::from(".proteus/memory.sqlite")
}

pub fn config_schema() -> proteus_contracts::domain::ModuleConfigSchema {
    use proteus_contracts::domain::{ConfigField, ConfigValueSchema, ModuleConfigSchema};
    ModuleConfigSchema {
        fields: vec![
            ConfigField::new(
                "path",
                "База памяти",
                "Относительные пути отсчитываются от рабочей папки модуля. Если настройка не задана, используется указанный по умолчанию файл. Явно сохранённая пустая строка создаёт временную базу, которая исчезнет при закрытии соединения.",
                ConfigValueSchema::text(),
            )
            .with_default(default_memory_db_path().to_string_lossy().into_owned()),
        ],
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_items (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    kind       TEXT    NOT NULL,
    content    TEXT    NOT NULL,
    metadata   TEXT    NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts
    USING fts5(content, kind, content='memory_items', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS memory_items_ai AFTER INSERT ON memory_items BEGIN
    INSERT INTO memory_fts(rowid, content, kind)
    VALUES (new.id, new.content, new.kind);
END;
CREATE TRIGGER IF NOT EXISTS memory_items_ad AFTER DELETE ON memory_items BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, content, kind)
    VALUES ('delete', old.id, old.content, old.kind);
END;
";

struct SqliteMemoryStore {
    conn: Mutex<Connection>,
}

impl SqliteMemoryStore {
    fn open(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("failed to open {}", path.display()))?;
        conn.execute_batch(SCHEMA)
            .with_context(|| "failed to apply schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

fn metadata_needs_no_roundtrip(value: &Value, levels: u8) -> bool {
    // A small, number-free tree is unchanged by compact JSON. Leave number
    // normalization and all deeper metadata to the existing serde path.
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => true,
        Value::Array(items) if levels != 0 => items
            .iter()
            .all(|item| metadata_needs_no_roundtrip(item, levels - 1)),
        Value::Object(fields) if levels != 0 => fields
            .values()
            .all(|item| metadata_needs_no_roundtrip(item, levels - 1)),
        _ => false,
    }
}

const DIRECT_METADATA_LEVELS: u8 = 4;

impl memory_adapter::MemoryStore for SqliteMemoryStore {
    fn remember(&self, item: &MemoryItem) -> Result<(), ProcessModuleError> {
        let saved = if metadata_needs_no_roundtrip(&item.metadata, DIRECT_METADATA_LEVELS) {
            remember_item(&self.conn, item)
        } else {
            let payload = serde_json::to_string(item)
                .map_err(|error| ProcessModuleError::new(error.to_string()))?;
            remember_impl(&self.conn, &payload)
        };
        saved.map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }
    fn recall(&self, query: &MemoryQuery) -> Result<Vec<MemoryItem>, ProcessModuleError> {
        let items = recall_rows(&self.conn, query)
            .map_err(|error| ProcessModuleError::new(format!("{error:#}")))?;
        // These shallow shapes cannot hit the outer JSON recursion limit. Return
        // the typed rows directly rather than copying their text through JSON.
        if items
            .iter()
            .all(|item| metadata_needs_no_roundtrip(&item.metadata, DIRECT_METADATA_LEVELS))
        {
            return Ok(items);
        }
        let body = serde_json::to_string(&items)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        drop(items);
        serde_json::from_str(&body).map_err(|error| {
            ProcessModuleError::new(format!(
                "failed to decode assembled SQLite memory recall result: {error}"
            ))
        })
    }
}

fn remember_impl(conn: &Mutex<Connection>, payload: &str) -> Result<()> {
    let item: MemoryItem =
        serde_json::from_str(payload).with_context(|| "failed to deserialize MemoryItem JSON")?;
    remember_item(conn, &item)
}

fn remember_item(conn: &Mutex<Connection>, item: &MemoryItem) -> Result<()> {
    let created_at = chrono::Utc::now().timestamp_millis();
    let c = conn.lock().map_err(|_| anyhow!("sqlite mutex poisoned"))?;
    c.prepare_cached(
        "INSERT INTO memory_items (kind, content, metadata, created_at) VALUES (?1, ?2, ?3, ?4)",
    )
    .and_then(|mut stmt| {
        stmt.execute(params![
            item.kind,
            item.content,
            item.metadata.to_string(),
            created_at
        ])
    })
    .with_context(|| "failed to insert memory item")?;
    Ok(())
}

fn recall_rows(conn: &Mutex<Connection>, query: &MemoryQuery) -> Result<Vec<MemoryItem>> {
    if query.limit == 0 {
        return Ok(Vec::new());
    }
    let limit = i64::try_from(query.limit).unwrap_or(i64::MAX);
    let c = conn.lock().map_err(|_| anyhow!("sqlite mutex poisoned"))?;

    // The bound is always an i64. Applying unary + keeps the same limit,
    // without asking SQLite to replan these ordered reads on each rebind.
    let match_expr = fts_match_expression(&query.text);
    let items: Vec<MemoryItem> = if match_expr.is_empty() {
        let mut stmt = c.prepare_cached(
            "SELECT kind, content, metadata FROM memory_items ORDER BY id DESC LIMIT +?1",
        )?;
        stmt.query_map([limit], row_to_item)?
            .collect::<std::result::Result<Vec<_>, _>>()?
    } else {
        let mut stmt = c.prepare_cached(
            "SELECT memory_items.kind, memory_items.content, memory_items.metadata \
             FROM memory_items \
             JOIN memory_fts ON memory_items.id = memory_fts.rowid \
             WHERE memory_fts MATCH ?1 \
             ORDER BY rank LIMIT +?2",
        )?;
        stmt.query_map(params![match_expr, limit], row_to_item)?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };

    // The selected rows own their data; callers encode them without the lock.
    drop(c);
    Ok(items)
}

#[cfg(test)]
fn recall_impl(conn: &Mutex<Connection>, query: &MemoryQuery) -> Result<String> {
    let items = recall_rows(conn, query)?;
    Ok(serde_json::to_string(&items)?)
}

struct JsonMetadata(Value);

impl FromSql for JsonMetadata {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        // Parse the borrowed SQLite text before the cursor advances.
        serde_json::from_str(value.as_str()?)
            .map(Self)
            .map_err(FromSqlError::other)
    }
}

fn row_to_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryItem> {
    let kind: String = row.get(0)?;
    let content: String = row.get(1)?;
    let JsonMetadata(metadata) = row.get(2)?;
    Ok(MemoryItem::new(kind, content, metadata))
}

fn fts_match_expression(text: &str) -> String {
    // Keep whitespace-delimited spans as literal phrases. SQLite owns their
    // punctuation/diacritic tokenization; deleting separators would join words.
    let mut expression = String::new();
    let tokens = text.split_whitespace().filter(|token| {
        token
            .chars()
            .any(|c| c.is_alphanumeric() || c == '_' || c == '-')
    });
    for token in tokens {
        if expression.is_empty() {
            // The first accepted phrase needs its bytes, both quotes and the star.
            // Ignored spans must not influence the allocation.
            expression.reserve(token.len() + 3);
        } else {
            expression.push_str(" AND ");
        }
        expression.push('"');
        // NUL would terminate MATCH; keep the separator and double each quote.
        // Both matches are ASCII, so the unescaped slices end on UTF-8 boundaries.
        let mut start = 0;
        for (index, special) in token.match_indices(['\0', '"']) {
            expression.push_str(&token[start..index]);
            expression.push_str(if special == "\0" { " " } else { "\"\"" });
            start = index + 1;
        }
        expression.push_str(&token[start..]);
        expression.push_str("\"*");
    }
    expression
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let config = SqliteMemoryConfig::deserialize(registry.module_config()).map_err(|error| {
        ProcessModuleError::new(format!("invalid sqlite memory config: {error}"))
    })?;
    let store = match SqliteMemoryStore::open(config.path) {
        Ok(store) => store,
        Err(error) => {
            return Err(ProcessModuleError::new(format!(
                "sqlite-memory init failed: {error:#}"
            )));
        }
    };
    memory_adapter::register(registry, "sqlite_memory", store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use memory_adapter::MemoryStore as _;

    mod recall;

    fn fresh_conn() -> Mutex<Connection> {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(SCHEMA).expect("schema");
        Mutex::new(conn)
    }

    #[test]
    fn remember_then_recall_by_fts_match() {
        let conn = fresh_conn();
        remember_impl(
            &conn,
            r#"{"kind":"preference","content":"prefer dark mode","metadata":{"source":"test"}}"#,
        )
        .expect("remember preference");
        remember_impl(
            &conn,
            r#"{"kind":"fact","content":"React Router v6 is in use","metadata":null}"#,
        )
        .expect("remember fact");

        let payload = recall_impl(&conn, &MemoryQuery::new("dark", 5)).expect("recall");
        let items: Vec<MemoryItem> = serde_json::from_str(&payload).expect("items");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, "preference");
        assert_eq!(items[0].metadata["source"], "test");

        conn.lock()
            .unwrap()
            .execute("UPDATE memory_items SET metadata = 'broken-json'", [])
            .unwrap();
        for text in ["", "dark"] {
            let error = recall_impl(&conn, &MemoryQuery::new(text, 5)).unwrap_err();
            assert!(error.to_string().contains("Conversion error"), "{error:#}");
        }
        conn.lock()
            .unwrap()
            .execute("UPDATE memory_items SET metadata = 'null'", [])
            .unwrap();
        for text in ["", "React"] {
            let items = recall_rows(&conn, &MemoryQuery::new(text, 1)).unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].content, "React Router v6 is in use");
        }
    }

    #[test]
    fn remember_reuses_insert_after_constraint_error_with_fresh_bindings() {
        let conn = fresh_conn();
        conn.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_fixture BEFORE INSERT ON memory_items
                 WHEN NEW.content = 'unaccepted' BEGIN
                     SELECT RAISE(ABORT, 'fixture rejected');
                 END;",
            )
            .unwrap();
        remember_impl(&conn, r#"{"kind":"fact","content":"old","metadata":null}"#).unwrap();
        let error = remember_impl(
            &conn,
            r#"{"kind":"fact","content":"unaccepted","metadata":{"attempt":1}}"#,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("fixture rejected"));
        remember_impl(
            &conn,
            r#"{"kind":"preference","content":"latest","metadata":{"attempt":2}}"#,
        )
        .unwrap();
        let items: Vec<MemoryItem> =
            serde_json::from_str(&recall_impl(&conn, &MemoryQuery::new("", 3)).unwrap()).unwrap();
        assert_eq!(
            items,
            [
                MemoryItem::new("preference", "latest", serde_json::json!({"attempt":2})),
                MemoryItem::new("fact", "old", Value::Null)
            ]
        );
    }

    #[test]
    fn empty_query_returns_recent_items_first() {
        let conn = fresh_conn();
        remember_impl(
            &conn,
            r#"{"kind":"fact","content":"first","metadata":null}"#,
        )
        .expect("first");
        remember_impl(
            &conn,
            r#"{"kind":"fact","content":"second","metadata":null}"#,
        )
        .expect("second");

        let payload = recall_impl(&conn, &MemoryQuery::new("", 2)).expect("recall");
        let items: Vec<MemoryItem> = serde_json::from_str(&payload).expect("items");

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].content, "second");
        assert_eq!(items[1].content, "first");
    }

    #[test]
    fn recall_limit_zero_returns_no_items_for_recent_and_fts() {
        let conn = fresh_conn();
        remember_impl(
            &conn,
            r#"{"kind":"fact","content":"remembered","metadata":null}"#,
        )
        .unwrap();
        for text in ["", "remembered"] {
            let payload = recall_impl(&conn, &MemoryQuery::new(text, 0)).unwrap();
            let items: Vec<MemoryItem> = serde_json::from_str(&payload).unwrap();
            assert!(items.is_empty());
        }
    }

    #[test]
    fn fts_match_expression_keeps_literal_spans() {
        assert_eq!(
            fts_match_expression("React Router!!! v6"),
            "\"React\"* AND \"Router!!!\"* AND \"v6\"*"
        );
    }
    #[test]
    fn typed_remember_matches_serialized_write_and_error_sequence() {
        use serde_json::json;
        let store = SqliteMemoryStore { conn: fresh_conn() };
        let reference = fresh_conn();
        for conn in [&store.conn, &reference] {
            conn.lock()
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER fixture_guard BEFORE INSERT ON memory_items
                 WHEN NEW.kind = 'rejected' BEGIN SELECT RAISE(ABORT, 'fixture rejected'); END;",
                )
                .unwrap();
        }
        for metadata in [
            Value::Null,
            json!({}),
            json!("escaped tag 🦀\n\0"),
            json!(false),
            json!({"source": "🦀\t\0", "flag": true, "blank": null}),
            json!([null, true]),
            json!({"z":1,"a":"🦀"}),
            json!(-0.0),
        ] {
            let item = MemoryItem::new("fixture\0é", "escaped quote \"/🦀\n\t\0", metadata.clone());
            store.remember(&item).unwrap();
            remember_impl(&reference, &serde_json::to_string(&item).unwrap()).unwrap();
            let invalid = MemoryItem::new("rejected", "ignored", metadata);
            assert_eq!(
                store.remember(&invalid).unwrap_err().message,
                format!(
                    "{:#}",
                    remember_impl(&reference, &serde_json::to_string(&invalid).unwrap())
                        .unwrap_err()
                )
            );
        }
        let last = MemoryItem::new("fact", "lookup fixture phrase", Value::Null);
        store.remember(&last).unwrap();
        remember_impl(&reference, &serde_json::to_string(&last).unwrap()).unwrap();
        for term in ["", "lookup fixture"] {
            let q = MemoryQuery::new(term, 20);
            assert_eq!(
                store.recall(&q).unwrap(),
                recall_rows(&reference, &q).unwrap()
            );
        }
        let mut metadata = Value::Null;
        for _ in 0..150 {
            metadata = json!([metadata]);
        }
        let nested = MemoryItem::new("fact", "deep", metadata);
        let reference_error =
            remember_impl(&reference, &serde_json::to_string(&nested).unwrap()).unwrap_err();
        assert!(format!("{reference_error:#}").contains("recursion limit exceeded"));
        assert_eq!(
            store.remember(&nested).unwrap_err().message,
            format!("{reference_error:#}")
        );
        let poisoned = SqliteMemoryStore { conn: fresh_conn() };
        let _ = std::panic::catch_unwind(|| {
            let _guard = poisoned.conn.lock().unwrap();
            panic!("fixture poison");
        });
        assert_eq!(
            poisoned.remember(&last).unwrap_err().message,
            "sqlite mutex poisoned"
        );
    }
}
