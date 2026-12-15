use std::os::unix::fs::PermissionsExt;

use super::*;

fn private_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

const SCOPE: &str = "00000000-0000-0000-0000-000000000001";
const LOG: &str = "00000000-0000-0000-0000-000000000002";
const GENERATION: &str = "00000000-0000-0000-0000-000000000003";
const OTHER: &str = "00000000-0000-0000-0000-000000000004";

fn identity() -> StageIdentity<'static> {
    StageIdentity {
        scope: SCOPE,
        log_id: LOG,
        incarnation: GENERATION,
        source_manifest: br#"{"revision":12,"format":"synthetic"}"#,
    }
}

#[test]
fn dense_cold_opaque_rows_survive_without_sidecars() {
    let dir = private_tempdir();
    let path = dir.path().join("records.sqlite");
    let first = [0xf0, 0x00, 0x42];
    let large = vec![0xa0; 8192];
    let id = identity();
    let receipt = write_stage(
        &path,
        &id,
        [
            StageRecord {
                key: SCOPE,
                body: &first,
            },
            StageRecord {
                key: OTHER,
                body: &large,
            },
        ],
    )
    .unwrap();
    assert_eq!(receipt.rows, 2);
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    let before = fs::read(&path).unwrap();
    let duplicate = write_stage(&path, &id, []).unwrap_err();
    assert_eq!(
        duplicate.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let mut rows = Vec::new();
    let cold = verify_stage(&path, &id, &receipt.seal_sha256, |seq, key, body| {
        rows.push((seq, key.to_owned(), body.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(receipt, cold);
    assert_eq!(
        rows,
        [
            (1, SCOPE.to_owned(), first.to_vec()),
            (2, OTHER.to_owned(), large)
        ]
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn cold_read_rejects_foreign_expected_identity_or_seal_before_rows() {
    let dir = private_tempdir();
    let path = dir.path().join("records.sqlite");
    let id = identity();
    let row = [StageRecord {
        key: OTHER,
        body: b"record",
    }];
    let receipt = write_stage(&path, &id, row).unwrap();
    let mut foreign = identity();
    foreign.incarnation = OTHER;
    assert!(verify_stage(&path, &foreign, &receipt.seal_sha256, |_, _, _| panic!()).is_err());
    foreign = identity();
    foreign.source_manifest = br#"{"revision":13}"#;
    assert!(verify_stage(&path, &foreign, &receipt.seal_sha256, |_, _, _| panic!()).is_err());
    assert!(verify_stage(&path, &id, &"0".repeat(64), |_, _, _| panic!()).is_err());
}

#[test]
fn tampered_body_and_extra_or_missing_rows_are_rejected() {
    for update in [
        "UPDATE journal SET payload=x'AB' WHERE sequence=1",
        "DELETE FROM journal WHERE sequence=1",
        "INSERT INTO journal VALUES (2, '00000000-0000-0000-0000-000000000001', x'FF')",
    ] {
        let dir = private_tempdir();
        let path = dir.path().join("records.sqlite");
        let id = identity();
        let row = [StageRecord {
            key: OTHER,
            body: b"record",
        }];
        let receipt = write_stage(&path, &id, row).unwrap();
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .execute_batch(update)
            .unwrap();
        assert!(verify_stage(&path, &id, &receipt.seal_sha256, |_, _, _| Ok(())).is_err());
    }
}

#[test]
fn failed_second_row_rolls_back_rows_and_seal_and_does_not_enable_reuse() {
    let dir = private_tempdir();
    let path = dir.path().join("records.sqlite");
    let id = identity();
    let row = || StageRecord {
        key: OTHER,
        body: b"record",
    };
    assert!(write_stage(&path, &id, [row(), row()]).is_err());
    let db = sqlite_rows::open_pinned(&path).unwrap();
    let objects: i64 = db
        .query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(objects, 0);
    assert!(verify_stage(&path, &id, &"0".repeat(64), |_, _, _| panic!()).is_err());
    assert!(write_stage(&path, &id, [row()]).is_err());
}

#[test]
fn streaming_source_failure_cannot_publish_a_partial_stage() {
    let dir = private_tempdir();
    let path = dir.path().join("records.sqlite");
    let error = write_stage_from(&path, &identity(), |insert| {
        let decoded_row = b"streamed record".to_vec();
        insert(StageRecord {
            key: OTHER,
            body: &decoded_row,
        })?;
        anyhow::bail!("old journal record unavailable")
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "old journal record unavailable");
    let db = sqlite_rows::open_pinned(&path).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn streaming_source_cannot_commit_after_ignoring_a_rejected_row() {
    let dir = private_tempdir();
    let path = dir.path().join("records.sqlite");
    let error = write_stage_from(&path, &identity(), |insert| {
        let row = || StageRecord {
            key: OTHER,
            body: b"streamed record",
        };
        insert(row())?;
        assert!(insert(row()).is_err());
        let next = insert(row()).unwrap_err();
        assert_eq!(next.to_string(), "SQLite append sequence conflict");
        Ok(())
    })
    .unwrap_err();
    assert!(error.to_string().contains("ignored a rejected row"));
    assert!(verify_stage(&path, &identity(), &"0".repeat(64), |_, _, _| panic!()).is_err());
}

#[test]
fn unexpected_sidecar_is_never_used_removed_or_overwritten() {
    let dir = private_tempdir();
    let path = dir.path().join("records.sqlite");
    let sidecar = dir.path().join("records.sqlite-wal");
    let id = identity();
    fs::write(&sidecar, b"retained").unwrap();
    assert!(write_stage(&path, &id, []).is_err());
    assert!(!path.exists());
    assert_eq!(fs::read(&sidecar).unwrap(), b"retained");

    let other = dir.path().join("other.sqlite");
    let receipt = write_stage(&other, &id, []).unwrap();
    let sidecar = dir.path().join("other.sqlite-journal");
    fs::write(&sidecar, b"retained").unwrap();
    assert!(verify_stage(&other, &id, &receipt.seal_sha256, |_, _, _| panic!()).is_err());
    assert_eq!(fs::read(&sidecar).unwrap(), b"retained");
}

#[test]
fn large_pinned_stage_reads_original_rows_after_path_replacement() {
    let dir = private_tempdir();
    let live = dir.path().join("live.sqlite");
    let old = dir.path().join("old.sqlite");
    let id = identity();
    let body = vec![0x51; 4 * 1024 * 1024];
    let first = write_stage(
        &live,
        &id,
        [StageRecord {
            key: SCOPE,
            body: &body,
        }],
    )
    .unwrap();
    let pin = PinnedStage::open(&live, &id, &first.seal_sha256, |_, _, _| Ok(())).unwrap();
    pin.release_read_cache();
    fs::rename(&live, old).unwrap();
    let second = write_stage(
        &live,
        &id,
        [StageRecord {
            key: OTHER,
            body: b"new",
        }],
    )
    .unwrap();

    let check = |key: &str, value: &[u8]| {
        assert_eq!((key, value), (SCOPE, body.as_slice()));
        Ok(())
    };
    pin.read(1, check).unwrap();
    assert!(PinnedStage::open(&live, &id, &first.seal_sha256, |_, _, _| Ok(())).is_err());
    let newer = PinnedStage::open(&live, &id, &second.seal_sha256, |_, _, _| Ok(())).unwrap();
    newer
        .read(1, |key, value| {
            assert_eq!((key, value), (OTHER, &b"new"[..]));
            Ok(())
        })
        .unwrap();
    pin.read(1, check).unwrap();
}
