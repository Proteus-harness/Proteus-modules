use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, TransactionBehavior};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"PMEM");
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "u8")]
pub(super) enum Version {
    Original = 1,
    Prefix = 2,
}

impl TryFrom<u8> for Version {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Original),
            2 => Ok(Self::Prefix),
            _ => Err("sqlite-memory schema_version must be 1 or 2"),
        }
    }
}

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

const PREFIX_DDL: &str = "
CREATE VIRTUAL TABLE memory_fts
    USING fts5(content, kind, content='memory_items', content_rowid='id', prefix='3');
";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Unmarked,
    Marked(Version),
}

impl Format {
    fn needs_change(self, requested: Option<Version>) -> bool {
        match self {
            Self::Unmarked => true,
            Self::Marked(current) => requested.is_some_and(|target| target != current),
        }
    }
}

pub(super) fn prepare(conn: &mut Connection, requested: Option<Version>) -> Result<()> {
    let preflight = conn.transaction()?;
    let initial = format(&preflight)?;
    if !initial.needs_change(requested) {
        preflight.commit()?;
        return Ok(());
    }
    let expected = reference_schema(initial)?;
    check_source(&preflight, initial, &expected)?;
    preflight.commit()?;

    // Both the format and the schema can change before we obtain the lock.
    let migration = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = format(&migration)?;
    if current.needs_change(requested) {
        let expected = if current == initial {
            expected
        } else {
            reference_schema(current)?
        };
        let empty = check_source(&migration, current, &expected)?;
        let target = requested.unwrap_or(Version::Original);
        let previous = match current {
            Format::Unmarked => {
                if empty {
                    migration.execute_batch(LEGACY_DDL)?;
                }
                migration.execute_batch(VERSION_ONE_DDL)?;
                Version::Original
            }
            Format::Marked(version) => version,
        };
        if previous != target {
            rebuild_index(&migration, target)?;
        }
        migration.pragma_update(None, "application_id", APPLICATION_ID)?;
        migration.pragma_update(None, "user_version", target as i32)?;
    }
    migration.commit().context("commit sqlite-memory schema")
}

/// Change only the derived index. The content table, its row IDs, the
/// AUTOINCREMENT sequence and the three maintenance triggers are untouched.
fn rebuild_index(conn: &Connection, target: Version) -> Result<()> {
    conn.execute_batch("DROP TABLE memory_fts;")?;
    conn.execute_batch(match target {
        Version::Original => LEGACY_DDL,
        Version::Prefix => PREFIX_DDL,
    })?;
    conn.execute_batch(
        "INSERT INTO memory_fts(memory_fts) VALUES ('rebuild');
         INSERT INTO memory_fts(memory_fts, rank) VALUES ('integrity-check', 1);",
    )
    .context("rebuild sqlite-memory search index")
}

fn reference_schema(format: Format) -> Result<Vec<SchemaObject>> {
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(LEGACY_DDL)?;
    if let Format::Marked(version) = format {
        reference.execute_batch(VERSION_ONE_DDL)?;
        if version == Version::Prefix {
            rebuild_index(&reference, version)?;
        }
    }
    stored_schema(&reference)
}

fn format(conn: &Connection) -> Result<Format> {
    let application_id =
        conn.pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0))?;
    let user_version = conn.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?;
    match (application_id, user_version) {
        (0, 0) => Ok(Format::Unmarked),
        (APPLICATION_ID, 1) => Ok(Format::Marked(Version::Original)),
        (APPLICATION_ID, 2) => Ok(Format::Marked(Version::Prefix)),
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

fn check_source(conn: &Connection, format: Format, expected: &[SchemaObject]) -> Result<bool> {
    let actual = stored_schema(conn)?;
    ensure!(
        (format == Format::Unmarked && actual.is_empty()) || actual == expected,
        "unsupported {}sqlite-memory database schema",
        if format == Format::Unmarked {
            "unmarked "
        } else {
            ""
        }
    );
    Ok(actual.is_empty())
}

#[cfg(test)]
mod tests;
