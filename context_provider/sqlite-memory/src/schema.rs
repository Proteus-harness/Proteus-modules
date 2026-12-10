use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, TransactionBehavior};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"PMEM");
const VERSION: i32 = 1;

// The DDL emitted by the unmarked worker. Keep this immutable after shipping.
const LEGACY_DDL: &str = "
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

const VERSION_ONE_DDL: &str = "
CREATE TRIGGER memory_items_au AFTER UPDATE OF id, content, kind ON memory_items BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, content, kind)
    VALUES ('delete', old.id, old.content, old.kind);
    INSERT INTO memory_fts(rowid, content, kind)
    VALUES (new.id, new.content, new.kind);
END;
";

enum Format {
    Unmarked,
    VersionOne,
}

pub(super) fn prepare(conn: &mut Connection) -> Result<()> {
    let preflight = conn.transaction()?;
    if matches!(format(&preflight)?, Format::VersionOne) {
        preflight.commit()?;
        return Ok(());
    }
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(LEGACY_DDL)?;
    let legacy = stored_schema(&reference)?;
    check_unmarked_schema(&preflight, &legacy)?;
    preflight.commit()?;

    // Another worker can migrate while the preflight read releases its lock.
    // Resolve the actual format again under the writer lock before changing it.
    let migration = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if matches!(format(&migration)?, Format::Unmarked) {
        if check_unmarked_schema(&migration, &legacy)? {
            migration.execute_batch(LEGACY_DDL)?;
        }
        migration.execute_batch(VERSION_ONE_DDL)?;
        migration.pragma_update(None, "application_id", APPLICATION_ID)?;
        migration.pragma_update(None, "user_version", VERSION)?;
    }
    migration.commit().context("commit sqlite-memory schema")
}

fn format(conn: &Connection) -> Result<Format> {
    let application_id =
        conn.pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0))?;
    let user_version = conn.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?;
    match (application_id, user_version) {
        (0, 0) => Ok(Format::Unmarked),
        (APPLICATION_ID, VERSION) => Ok(Format::VersionOne),
        _ => bail!(
            "unsupported sqlite-memory database: application_id={application_id}, user_version={user_version}"
        ),
    }
}

type SchemaObject = (String, String, String, Option<String>);

fn stored_schema(conn: &Connection) -> Result<Vec<SchemaObject>> {
    // Compare what SQLite actually persists for the same legacy DDL, including
    // its FTS shadow objects. ANALYZE can create engine statistics independently.
    let mut statement = conn.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_schema
         WHERE name NOT IN ('sqlite_stat1', 'sqlite_stat4') ORDER BY type, name",
    )?;
    Ok(statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn check_unmarked_schema(conn: &Connection, legacy: &[SchemaObject]) -> Result<bool> {
    let actual = stored_schema(conn)?;
    ensure!(
        actual.is_empty() || actual == legacy,
        "unsupported unmarked sqlite-memory database schema"
    );
    Ok(actual.is_empty())
}

#[cfg(test)]
mod tests;
