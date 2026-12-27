//! SQLite FTS5 memory store как reference process module.
//!
//! `proteus-core` не зависит от `rusqlite`; backend исполняется во внешнем
//! worker process.
//!
//! Экспорты `tool/sqlite_memory` и `context_provider/sqlite_memory`.
//!
//! Путь к базе задаётся config активного export; без него worker
//! использует `.proteus/memory.sqlite` относительно своего `cwd`.

use std::{
    path::PathBuf,
    sync::{Mutex, MutexGuard, TryLockError},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use memory_adapter::{DirectMetadata, can_skip_metadata_roundtrip, remember_item_view};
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

mod schema;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SqliteMemoryConfig {
    #[serde(default = "default_memory_db_path")]
    path: PathBuf,
    #[serde(default)]
    schema_version: Option<schema::Version>,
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
            ConfigField::new(
                "schema_version",
                "Версия индекса SQLite",
                "При выборе 2 перестраивает поиск по префиксам, при выборе 1 возвращает прежний индекс. Без выбора сохраняет текущую версию, для новой базы использует 1.",
                ConfigValueSchema::Integer { minimum: Some(1), maximum: Some(2) },
            ),
        ],
    }
}

struct SqliteMemoryStore {
    conn: Mutex<Connection>,
}

impl SqliteMemoryStore {
    fn open(path: PathBuf, schema_version: Option<schema::Version>) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("failed to open {}", path.display()))?;
        schema::prepare(&mut conn, schema_version)
            .with_context(|| format!("failed to prepare {}", path.display()))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

const DIRECT_METADATA: DirectMetadata = DirectMetadata::SqliteNested(4);

impl memory_adapter::MemoryStore for SqliteMemoryStore {
    fn remember(&self, item: &MemoryItem) -> Result<(), ProcessModuleError> {
        let saved = if let Some(view) = remember_item_view(item, DIRECT_METADATA) {
            remember_fields(&self.conn, view.kind, view.content, &view.metadata)
        } else {
            let payload = serde_json::to_string(item)
                .map_err(|error| ProcessModuleError::new(error.to_string()))?;
            remember_impl(&self.conn, &payload)
        };
        saved.map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }
    fn recall(&self, query: &MemoryQuery) -> Result<Vec<MemoryItem>, ProcessModuleError> {
        normalize_recall(recall_rows(&self.conn, query).map_err(recall_error)?, None)
    }

    fn recall_cancellable(
        &self,
        query: &MemoryQuery,
        cancelled: &RecallProbe<'_>,
    ) -> Result<Vec<MemoryItem>, ProcessModuleError> {
        let items =
            recall_rows_with_cancel(&self.conn, query, Some(cancelled)).map_err(recall_error)?;
        let normalized = normalize_recall(items, Some(cancelled))?;
        check_recall(Some(cancelled)).map_err(recall_error)?;
        Ok(normalized)
    }
}

type RecallProbe<'a> = dyn Fn() -> Result<bool, ProcessModuleError> + 'a;

fn recall_error(error: anyhow::Error) -> ProcessModuleError {
    ProcessModuleError::new(format!("{error:#}"))
}

fn check_recall(cancelled: Option<&RecallProbe<'_>>) -> Result<()> {
    if let Some(cancelled) = cancelled {
        anyhow::ensure!(
            !cancelled().map_err(|error| anyhow!("{}", error.message))?,
            "memory recall was canceled"
        );
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    static NORMALIZED_RECALL_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn normalize_recall(
    mut items: Vec<MemoryItem>,
    cancelled: Option<&RecallProbe<'_>>,
) -> Result<Vec<MemoryItem>, ProcessModuleError> {
    for item in &mut items {
        // Shallow rows cannot hit the outer JSON recursion limit. Don't
        // round-trip their text just because a different row needs checking.
        if can_skip_metadata_roundtrip(&item.metadata, DIRECT_METADATA) {
            continue;
        }
        // The DB cursor is already closed. Stop before serializing more long
        // rows, and never return a partially normalized result.
        check_recall(cancelled).map_err(recall_error)?;
        normalize_recalled_item(item)?;
        #[cfg(test)]
        NORMALIZED_RECALL_ROWS.with(|count| count.set(count.get() + 1));
    }
    Ok(items)
}

fn normalize_recalled_item(item: &mut MemoryItem) -> Result<(), ProcessModuleError> {
    // The owned UTF-8 fields are unchanged by normalization. Keep them out
    // of the transient JSON while preserving the metadata's array/row depth.
    let compact = MemoryItem::new("", "", item.metadata.take());
    match normalize_recall_wire(&compact) {
        Ok(normalized) => item.metadata = normalized.metadata,
        Err(_) => {
            // For invalid metadata, retry the original envelope so the
            // exact serde diagnostic still points into the original text.
            item.metadata = compact.metadata;
            *item = normalize_recall_wire(item)?;
        }
    }
    Ok(())
}

fn normalize_recall_wire(item: &MemoryItem) -> Result<MemoryItem, ProcessModuleError> {
    // A bare row would alter the legacy recursion boundary.
    let body = serde_json::to_string(std::slice::from_ref(item))
        .map_err(|error| ProcessModuleError::new(error.to_string()))?;
    let [normalized]: [MemoryItem; 1] = serde_json::from_str(&body).map_err(|error| {
        ProcessModuleError::new(format!(
            "failed to decode assembled SQLite memory recall result: {error}"
        ))
    })?;
    Ok(normalized)
}

fn remember_impl(conn: &Mutex<Connection>, payload: &str) -> Result<()> {
    let item: MemoryItem =
        serde_json::from_str(payload).with_context(|| "failed to deserialize MemoryItem JSON")?;
    remember_fields(conn, &item.kind, &item.content, &item.metadata)
}

#[cfg(test)]
std::thread_local! {
    static SQLITE_LOCKED_LOCAL_PREPARATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn observe_local_preparation(conn: &Mutex<Connection>) {
    SQLITE_LOCKED_LOCAL_PREPARATIONS.with(|count| {
        count.set(count.get() + usize::from(conn.try_lock().is_err()));
    });
}

fn remember_fields(
    conn: &Mutex<Connection>,
    kind: &str,
    content: &str,
    metadata: &Value,
) -> Result<()> {
    let created_at = chrono::Utc::now().timestamp_millis();
    // Only SQLite operations need the shared connection. Serialize the
    // caller-owned note before taking it, even when metadata is large.
    #[cfg(test)]
    observe_local_preparation(conn);
    let metadata = metadata.to_string();
    let c = conn.lock().map_err(|_| anyhow!("sqlite mutex poisoned"))?;
    c.prepare_cached(
        "INSERT INTO memory_items (kind, content, metadata, created_at) VALUES (?1, ?2, ?3, ?4)",
    )
    .and_then(|mut stmt| stmt.execute(params![kind, content, metadata, created_at]))
    .with_context(|| "failed to insert memory item")?;
    Ok(())
}

fn lock_for_recall<'a>(
    conn: &'a Mutex<Connection>,
    cancelled: Option<&RecallProbe<'_>>,
) -> Result<MutexGuard<'a, Connection>> {
    if cancelled.is_none() {
        return conn.lock().map_err(|_| anyhow!("sqlite mutex poisoned"));
    }
    loop {
        check_recall(cancelled)?;
        match conn.try_lock() {
            Ok(connection) => return Ok(connection),
            Err(TryLockError::Poisoned(_)) => return Err(anyhow!("sqlite mutex poisoned")),
            // A Stop flag cannot wake a blocking mutex acquisition.
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn collect_recall_rows(
    mut rows: rusqlite::Rows<'_>,
    cancelled: Option<&RecallProbe<'_>>,
) -> Result<Vec<MemoryItem>> {
    let mut items = Vec::new();
    loop {
        check_recall(cancelled)?;
        let Some(row) = rows.next()? else {
            return Ok(items);
        };
        items.push(row_to_item(row)?);
    }
}

fn recall_rows(conn: &Mutex<Connection>, query: &MemoryQuery) -> Result<Vec<MemoryItem>> {
    recall_rows_with_cancel(conn, query, None)
}

fn recall_rows_with_cancel(
    conn: &Mutex<Connection>,
    query: &MemoryQuery,
    cancelled: Option<&RecallProbe<'_>>,
) -> Result<Vec<MemoryItem>> {
    if query.limit == 0 {
        check_recall(cancelled)?;
        return Ok(Vec::new());
    }
    let limit = i64::try_from(query.limit).unwrap_or(i64::MAX);
    // Preparing the literal FTS expression does not access the connection.
    // Stop before doing it, and again before SQL in lock_for_recall.
    check_recall(cancelled)?;
    #[cfg(test)]
    observe_local_preparation(conn);
    let match_expr = fts_match_expression(&query.text);
    let c = lock_for_recall(conn, cancelled)?;

    // The bound is always an i64. Applying unary + keeps the same limit,
    // without asking SQLite to replan these ordered reads on each rebind.
    let items: Vec<MemoryItem> = if match_expr.is_empty() {
        let mut stmt = c.prepare_cached(
            "SELECT kind, content, metadata FROM memory_items ORDER BY id DESC LIMIT +?1",
        )?;
        collect_recall_rows(stmt.query([limit])?, cancelled)?
    } else {
        let mut stmt = c.prepare_cached(
            "SELECT memory_items.kind, memory_items.content, memory_items.metadata \
             FROM memory_items \
             JOIN memory_fts ON memory_items.id = memory_fts.rowid \
             WHERE memory_fts MATCH ?1 \
             ORDER BY rank LIMIT +?2",
        )?;
        collect_recall_rows(stmt.query(params![match_expr, limit])?, cancelled)?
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
    let store = match SqliteMemoryStore::open(config.path, config.schema_version) {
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
        let mut conn = Connection::open_in_memory().expect("in-memory sqlite");
        schema::prepare(&mut conn, None).expect("schema");
        Mutex::new(conn)
    }

    #[test]
    fn canceled_recall_exits_while_another_operation_holds_connection() {
        use std::{
            sync::{
                atomic::{AtomicBool, Ordering::Relaxed},
                mpsc,
            },
            thread,
            time::Duration,
        };
        let store = SqliteMemoryStore { conn: fresh_conn() };
        let query = MemoryQuery::new("fixture", 8);
        let cancelled = AtomicBool::new(false);
        let result = thread::scope(|scope| {
            let held = store.conn.lock().unwrap();
            let (started, ready) = mpsc::channel();
            let (send, observe) = mpsc::channel();
            let (store, query, cancelled) = (&store, &query, &cancelled);
            scope.spawn(move || {
                started.send(()).unwrap();
                let result = store.recall_cancellable(query, &|| Ok(cancelled.load(Relaxed)));
                let _ = send.send(result);
            });
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            cancelled.store(true, Relaxed);
            let result = observe.recv_timeout(Duration::from_millis(500));
            drop(held);
            result
        });
        let error = result
            .expect("canceled recall stayed behind the SQLite lock")
            .unwrap_err();
        assert_eq!(error.message, "memory recall was canceled");
        assert!(store.recall(&query).unwrap().is_empty());
    }

    #[test]
    fn cancellation_between_rows_preserves_recent_and_fts_retries() {
        use std::cell::Cell;
        let store = SqliteMemoryStore { conn: fresh_conn() };
        for i in 0..128 {
            store
                .remember(&MemoryItem::new(
                    "fact",
                    format!("fixture {i}"),
                    Value::Null,
                ))
                .unwrap();
        }
        for text in ["", "fixture"] {
            let query = MemoryQuery::new(text, 128);
            let polls = Cell::new(0);
            let error = store
                .recall_cancellable(&query, &|| {
                    polls.set(polls.get() + 1);
                    Ok(polls.get() >= 8)
                })
                .unwrap_err();
            assert_eq!(error.message, "memory recall was canceled");
            assert_eq!(polls.get(), 8);
            let expected = store.recall(&query).unwrap();
            assert_eq!(expected.len(), 128);
            assert_eq!(
                store.recall_cancellable(&query, &|| Ok(false)).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn numeric_recall_normalizes_metadata_without_replacing_text_allocations() {
        let mut items = Vec::with_capacity(97);
        for i in 0..8 {
            items.push(MemoryItem::new(
                "note",
                format!("fact {i}: {}", "x".repeat(1024 * 1024)),
                Value::Null,
            ));
        }
        items.insert(
            3,
            MemoryItem::new(
                "number",
                format!("numeric metadata: {}", "α\n\"note\" 🦀".repeat(80_000)),
                serde_json::json!({"count": 2}),
            ),
        );
        let before = items.as_ptr();
        let capacity = items.capacity();
        let addresses: Vec<_> = items.iter().map(|item| item.content.as_ptr()).collect();
        let wire = serde_json::to_string(&items).unwrap();
        let expected: Vec<MemoryItem> = serde_json::from_str(&wire).unwrap();
        let actual = normalize_recall(items, None).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            actual.capacity(),
            capacity,
            "the store vector must be reused"
        );
        assert_eq!(actual.as_ptr(), before);
        for (index, item) in actual.iter().enumerate() {
            assert_eq!(item.content.as_ptr(), addresses[index], "row {index}");
        }
    }

    #[test]
    fn invalid_deep_metadata_keeps_the_original_envelope_diagnostic() {
        let mut rejected = 0;
        for depth in [1, 100, 124, 125, 126, 127, 128, 130] {
            let metadata =
                (0..depth).fold(serde_json::json!(42), |value, _| Value::Array(vec![value]));
            let mut item = MemoryItem::new("α\n", "a\t\"record\" 🌲".repeat(64), metadata);
            let expected = normalize_recall_wire(&item);
            match expected {
                Ok(normalized) => {
                    normalize_recalled_item(&mut item).unwrap();
                    assert_eq!(item, normalized);
                }
                Err(error) => {
                    rejected += 1;
                    assert_eq!(
                        normalize_recalled_item(&mut item).unwrap_err().message,
                        error.message,
                        "depth {depth}"
                    );
                }
            }
        }
        assert!(rejected > 0);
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
        let long = MemoryItem::new(
            "fact",
            format!("needle match {}", "строка\n🦀\"".repeat(16_384)),
            json!({"score": -0.0, "details": [{"count": 1, "value": 1.2345678901234567}]}),
        );
        store.remember(&long).unwrap();
        remember_impl(&reference, &serde_json::to_string(&long).unwrap()).unwrap();
        let text_columns = |conn: &Mutex<Connection>| {
            conn.lock()
                .unwrap()
                .query_row(
                    "SELECT kind, content, metadata FROM memory_items ORDER BY id DESC LIMIT 1",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .unwrap()
        };
        assert_eq!(text_columns(&store.conn), text_columns(&reference));
        let last = MemoryItem::new("fact", "lookup fixture phrase", Value::Null);
        store.remember(&last).unwrap();
        remember_impl(&reference, &serde_json::to_string(&last).unwrap()).unwrap();
        for term in ["", "lookup fixture", "needle match"] {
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
