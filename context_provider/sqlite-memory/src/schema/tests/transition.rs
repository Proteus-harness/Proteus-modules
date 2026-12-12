use super::*;
use crate::{MemoryQuery, recall_rows};
use std::sync::Mutex;

fn facts(conn: &Connection) -> Vec<(i64, String, String, String, i64)> {
    conn.prepare("SELECT id,kind,content,metadata,created_at FROM memory_items ORDER BY id")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn explicit_prefix_upgrade_and_rollback_preserve_fact_bytes_ids_and_sequence() {
    let mut conn = Connection::open_in_memory().unwrap();
    prepare(&mut conn, None).unwrap();
    conn.execute_batch(
        r#"
        INSERT INTO memory_items VALUES
            (4, 'fact', 'project alpha', '{  "data": ["π", 1.0] }', 101),
            (8, 'preference', 'проект beta', 'null', 102),
            (16, 'fact', 'discarded', '{}', 103);
        DELETE FROM memory_items WHERE id=16;
        ANALYZE;
    "#,
    )
    .unwrap();
    let before = facts(&conn);
    let v1 = stored_schema(&conn).unwrap();
    assert_eq!(version(&conn), (APPLICATION_ID, 1));
    prepare(&mut conn, Some(Version::Prefix)).unwrap();
    assert_eq!(version(&conn), (APPLICATION_ID, 2));
    assert_ne!(stored_schema(&conn).unwrap(), v1);
    assert_eq!(facts(&conn), before);
    assert_eq!(matching_ids(&conn, "pro*"), [4]);
    assert_eq!(matching_ids(&conn, "про*"), [8]);

    let v2 = stored_schema(&conn).unwrap();
    let changes = conn.total_changes();
    prepare(&mut conn, None).unwrap();
    prepare(&mut conn, Some(Version::Prefix)).unwrap();
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(version(&conn), (APPLICATION_ID, 2));
    assert_eq!(stored_schema(&conn).unwrap(), v2);
    conn.execute_batch(
        "INSERT INTO memory_items(kind,content,created_at)
                       VALUES ('fact','project gamma',104);",
    )
    .unwrap();
    let both = facts(&conn);
    assert_eq!(both[2].0, 17);
    assert_eq!(matching_ids(&conn, "pro*"), [4, 17]);

    prepare(&mut conn, Some(Version::Original)).unwrap();
    assert_eq!(version(&conn), (APPLICATION_ID, 1));
    assert_eq!(stored_schema(&conn).unwrap(), v1);
    assert_eq!(facts(&conn), both);
    assert_eq!(matching_ids(&conn, "pro*"), [4, 17]);
    conn.execute_batch(
        "UPDATE memory_items SET content='another' WHERE id=4;
                       DELETE FROM memory_items WHERE id=17;",
    )
    .unwrap();
    assert!(matching_ids(&conn, "pro*").is_empty());
    assert_eq!(matching_ids(&conn, "ano*"), [4]);
}

#[test]
fn refuse_unknown_versions_and_unrecognized_derived_objects_before_rebuilding() {
    for requested in [0, 3, 127] {
        assert!(
            serde_json::from_value::<crate::SqliteMemoryConfig>(
                serde_json::json!({"schema_version":requested})
            )
            .is_err()
        );
    }
    let mut conn = Connection::open_in_memory().unwrap();
    prepare(&mut conn, Some(Version::Prefix)).unwrap();
    conn.execute_batch(
        "CREATE TABLE unrelated(extra TEXT);
                       INSERT INTO unrelated VALUES('keep');",
    )
    .unwrap();
    let schema = stored_schema(&conn).unwrap();
    assert!(prepare(&mut conn, Some(Version::Original)).is_err());
    assert_eq!(stored_schema(&conn).unwrap(), schema);
    assert_eq!(version(&conn), (APPLICATION_ID, 2));
    conn.pragma_update(None, "user_version", 777).unwrap();
    assert!(prepare(&mut conn, Some(Version::Prefix)).is_err());
    assert_eq!(version(&conn), (APPLICATION_ID, 777));
    assert_eq!(stored_schema(&conn).unwrap(), schema);
}

fn corpus() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    prepare(&mut conn, None).unwrap();
    conn.execute_batch(
        "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n < 24000)
         INSERT INTO memory_items(kind,content,created_at)
             SELECT 'fact', printf('%s%06d task%d release%d',
               CASE n%8 WHEN 0 THEN 'project' WHEN 1 THEN 'prototype'
               WHEN 2 THEN 'program' WHEN 3 THEN 'profile' WHEN 4 THEN 'agent'
               WHEN 5 THEN 'automation' WHEN 6 THEN 'client' ELSE 'metadata' END,
               n,n%17,n%8),n FROM ids;
         INSERT INTO memory_fts(memory_fts) VALUES('rebuild');
         VACUUM;",
    )
    .unwrap();
    conn
}

#[test]
fn running_out_of_space_during_rebuild_restores_the_previous_search_index() {
    let mut db = corpus();
    let before = matching_ids(&db, "pro*");
    let schema = stored_schema(&db).unwrap();
    let pages: i64 = db
        .pragma_query_value(None, "page_count", |r| r.get(0))
        .unwrap();
    db.pragma_update(None, "max_page_count", pages).unwrap();
    let error = prepare(&mut db, Some(Version::Prefix)).unwrap_err();
    assert!(format!("{error:#}").contains("disk is full"), "{error:#}");
    assert_eq!(version(&db), (APPLICATION_ID, 1));
    assert_eq!(stored_schema(&db).unwrap(), schema);
    assert_eq!(matching_ids(&db, "pro*"), before);
}

#[test]
#[ignore = "manual timing of the real recall query with bundled SQLite"]
fn compare_prefix_index_with_identical_ordered_queries() {
    use std::time::Instant;
    let original = corpus();
    let mut indexed = corpus();
    prepare(&mut indexed, Some(Version::Prefix)).unwrap();
    indexed.execute_batch("VACUUM;").unwrap();
    let size = |db: &Connection| -> i64 {
        db.query_row(
            "SELECT page_size * page_count FROM pragma_page_size(),pragma_page_count()",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    println!(
        "SQLite {} bytes v1={} v2={}",
        rusqlite::version(),
        size(&original),
        size(&indexed)
    );
    let stores = [Mutex::new(original), Mutex::new(indexed)];
    for term in ["pro", "pro task11", "project0001", "task1", ""] {
        let query = MemoryQuery::new(term, 16);
        let expected = recall_rows(&stores[0], &query).unwrap();
        assert_eq!(recall_rows(&stores[1], &query).unwrap(), expected);
        let mut samples = [vec![], vec![]];
        for round in 0..21 {
            for i in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                let rows = recall_rows(&stores[i], &query).unwrap();
                samples[i].push(start.elapsed().as_micros());
                assert_eq!(rows, expected);
            }
        }
        for sample in &mut samples {
            sample.sort_unstable();
        }
        println!(
            "term={term:?} rows={} median_us v1={} v2={}",
            expected.len(),
            samples[0][10],
            samples[1][10]
        );
    }
}
