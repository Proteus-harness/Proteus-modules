use super::*;

fn legacy_database() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(LEGACY_DDL).unwrap();
    conn
}

fn version(conn: &Connection) -> (i32, i32) {
    let read = |name| {
        conn.pragma_query_value(None, name, |row| row.get(0))
            .unwrap()
    };
    (read("application_id"), read("user_version"))
}

fn matching_ids(conn: &Connection, text: &str) -> Vec<i64> {
    conn.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?1 ORDER BY rowid")
        .unwrap()
        .query_map([text], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn adopts_legacy_schema_without_rewriting_the_fact_or_fts_index() {
    let mut conn = legacy_database();
    conn.execute_batch(
        r#"INSERT INTO memory_items VALUES
               (40, 'fact', 'legacy needle', '{ "source": [0,"π",true] }', 123);
           ANALYZE;"#,
    )
    .unwrap();
    let original = (
        40,
        "fact".to_owned(),
        "legacy needle".to_owned(),
        r#"{ "source": [0,"π",true] }"#.to_owned(),
        123,
    );
    assert_eq!(version(&conn), (0, 0));
    prepare(&mut conn, None).unwrap();
    assert_eq!(version(&conn), (APPLICATION_ID, Version::Original as i32));
    assert_eq!(matching_ids(&conn, "needle"), [40]);
    let actual = conn
        .query_row("SELECT * FROM memory_items", [], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap();
    assert_eq!(original, actual);

    // An old worker reapplies the idempotent DDL and keeps its normal inserts.
    conn.execute_batch(&format!(
        "{LEGACY_DDL} INSERT INTO memory_items (kind, content, created_at)
                 VALUES ('fact', 'another needle', 124);"
    ))
    .unwrap();
    prepare(&mut conn, None).unwrap();
    assert_eq!(version(&conn), (APPLICATION_ID, Version::Original as i32));
    assert_eq!(matching_ids(&conn, "needle"), [40, 41]);
}

#[test]
fn fresh_schema_keeps_fts_current_on_row_updates_and_deletes() {
    let mut conn = Connection::open_in_memory().unwrap();
    prepare(&mut conn, None).unwrap();
    conn.execute_batch("INSERT INTO memory_items VALUES (4, 'fact', 'alpha', '{}', 1);")
        .unwrap();
    assert_eq!(matching_ids(&conn, "alpha"), [4]);
    conn.execute_batch(
        "UPDATE memory_items SET id = 8, kind = 'preference', content = 'beta' WHERE id = 4;",
    )
    .unwrap();
    assert!(matching_ids(&conn, "alpha").is_empty());
    assert!(matching_ids(&conn, "fact").is_empty());
    assert_eq!(matching_ids(&conn, "preference"), [8]);
    assert_eq!(matching_ids(&conn, "beta"), [8]);
    conn.execute_batch("DELETE FROM memory_items WHERE id = 8;")
        .unwrap();
    assert!(matching_ids(&conn, "beta").is_empty());
}

#[test]
fn preflight_refuses_foreign_marked_unmarked_and_partial_schemas() {
    for (application_id, user_version) in [
        (42, 0),
        (42, Version::Original as i32),
        (APPLICATION_ID, 777),
        (0, 777),
    ] {
        let mut conn = legacy_database();
        conn.pragma_update(None, "application_id", application_id)
            .unwrap();
        conn.pragma_update(None, "user_version", user_version)
            .unwrap();
        let before = stored_schema(&conn).unwrap();
        let err = prepare(&mut conn, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported sqlite-memory database")
        );
        assert_eq!(version(&conn), (application_id, user_version));
        assert_eq!(stored_schema(&conn).unwrap(), before);
    }
    for schema in [
        "CREATE TABLE unrelated(content TEXT);",
        "CREATE TABLE memory_items(id INTEGER PRIMARY KEY, content TEXT);",
        "CREATE TABLE memory_fts(content TEXT);",
    ] {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(schema).unwrap();
        let before = stored_schema(&conn).unwrap();
        let err = prepare(&mut conn, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported unmarked sqlite-memory database schema")
        );
        assert_eq!(version(&conn), (0, 0));
        assert_eq!(stored_schema(&conn).unwrap(), before);
    }
}

mod transition;
