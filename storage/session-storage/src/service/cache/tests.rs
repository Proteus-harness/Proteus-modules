use super::*;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, FileTimes},
    time::{Duration, UNIX_EPOCH},
};

fn legacy_classify(name: &OsStr) -> bool {
    let label = name.to_string_lossy();
    label.starts_with(".storage-cache-") && label.ends_with(".json")
}

#[test]
fn cache_name_checks_leave_ascii_boundary_behavior_exact() {
    let mut names: Vec<OsString> = [
        ".storage-cache-.json",
        ".storage-cache-normal.json",
        ".storage-cache-résumé-архив.json",
        ".storage-cache-old.JSON",
        ".storage-cache-write.tmp",
        "history.json",
        "other-.storage-cache-page.json",
        ".storage-cache-without-extension",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        // An older filename from a Latin locale, held in its original bytes.
        names.push(OsString::from_vec(b".storage-cache-caf\xe9.json".to_vec()));
        names.push(OsString::from_vec(b"caf\xe9.json".to_vec()));
    }
    for name in names {
        assert_eq!(is_cache_name(&name), legacy_classify(&name), "{name:?}");
    }
}

fn size_and_age(dir: &Path, name: &OsStr, bytes: u64, age: u64) {
    let file = File::create(dir.join(name)).unwrap();
    file.set_len(bytes).unwrap();
    file.set_times(
        FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000 + age)),
    )
    .unwrap();
}

#[test]
fn cache_name_filter_preserves_quota_keep_and_normal_missing_directory_error() {
    let mib = 1024 * 1024;
    let keep = OsStr::new(".storage-cache-protected.json");
    let oldest = OsStr::new(".storage-cache-oldest.json");
    let newest = OsStr::new(".storage-cache-newest.json");
    let temp = OsStr::new(".storage-cache-unpublished.tmp");
    for (other, remove_oldest) in [(56 * mib, false), (64 * mib, true)] {
        let dir = tempfile::tempdir().unwrap();
        size_and_age(dir.path(), keep, 16 * mib, 100);
        size_and_age(dir.path(), oldest, other, 200);
        size_and_age(dir.path(), newest, other, 300);
        size_and_age(dir.path(), temp, 24 * mib, 25);
        let ambiguous = dir.path().join(".storage-cache-directory.json");
        fs::create_dir(&ambiguous).unwrap();

        evict(dir.path(), &dir.path().join(keep)).unwrap();
        assert!(dir.path().join(keep).is_file());
        assert!(dir.path().join(newest).is_file());
        assert_eq!(dir.path().join(oldest).is_file(), !remove_oldest);
        assert!(dir.path().join(temp).is_file());
        assert!(ambiguous.is_dir());
    }

    let parent = tempfile::tempdir().unwrap();
    let gone = parent.path().join("normal-empty-derived-dir");
    fs::create_dir(&gone).unwrap();
    fs::remove_dir(&gone).unwrap();
    let err = evict(&gone, &gone.join(keep)).unwrap_err();
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn quota_prefers_obsolete_revisions_over_reused_pages_and_inflight_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mib = 1024 * 1024;
    let page = "a".repeat(64);
    let pack = "b".repeat(64);
    let other = "c".repeat(64);
    let file = |hash: &str| path(dir, &format!("display-data-{hash}"));
    let obsolete = path(dir, "display-revision-retired");
    let head = path(dir, "display-view-v2-head");
    let pending = path(dir, "display-data-pending");
    let keep = path(dir, "display-data-new");
    for (i, path) in [file(&page), file(&pack), file(&other), obsolete.clone()]
        .iter()
        .enumerate()
    {
        size_and_age(dir, path.file_name().unwrap(), 28 * mib, i as u64);
    }
    let index = serde_json::json!({"value": {
        "transcript":{"pages":[{"hash":page}],"packs":[{"hash":pack}]},
        "conversation":{"pages":[{"hash":other}]},"context":{"pages":[]}
    }});
    fs::write(&head, index.to_string()).unwrap();
    File::options()
        .write(true)
        .open(&head)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_004))
        .unwrap();
    size_and_age(dir, pending.file_name().unwrap(), 12 * mib, 5);
    size_and_age(dir, keep.file_name().unwrap(), 12 * mib, 6);
    evict(dir, &keep).unwrap();
    assert!(!obsolete.exists());
    for p in [file(&page), file(&pack), file(&other), head, pending] {
        assert!(p.exists());
    }
    // The quota is hard even when the working set itself no longer fits.
    size_and_age(dir, keep.file_name().unwrap(), 44 * mib, 7);
    evict(dir, &keep).unwrap();
    assert!(!file(&other).exists());
    assert!(file(&page).exists() && file(&pack).exists());
}

#[test]
fn quota_does_not_evict_a_second_page_after_a_peer_removed_the_oldest() {
    let dir = tempfile::tempdir().unwrap();
    let old = OsStr::new(".storage-cache-old.json");
    let next = OsStr::new(".storage-cache-next.json");
    let keep = OsStr::new(".storage-cache-new.json");
    let page = 48 * 1024 * 1024;
    for (name, age) in [(old, 1), (next, 2), (keep, 3)] {
        size_and_age(dir.path(), name, page, age);
    }
    let inventory = [old, next]
        .into_iter()
        .map(|name| {
            let meta = fs::metadata(dir.path().join(name)).unwrap();
            (meta.modified().unwrap(), name.to_owned(), meta.len())
        })
        .collect();
    fs::remove_file(dir.path().join(old)).unwrap();
    evict_oldest(dir.path(), 3 * page, inventory).unwrap();
    assert!(dir.path().join(next).is_file());
    assert!(dir.path().join(keep).is_file());
}

#[cfg(all(target_os = "linux", feature = "private-conversation"))]
mod cold {
    use super::*;
    use quota::ColdWrites;

    fn publish(quota: &mut ColdWrites, dir: &Path, key: &str, size: u64) -> bool {
        let tmp = dir.join(".storage-cache-unique.tmp");
        let keep = path(dir, key);
        File::create_new(&tmp).unwrap().set_len(size).unwrap();
        fs::rename(&tmp, &keep).unwrap();
        let counted = quota.account(dir, &tmp, &keep, key != "head");
        if !counted {
            evict(dir, &keep).unwrap();
        }
        counted
    }

    #[test]
    fn cold_pages_stop_skipping_inventory_at_the_exact_byte_limit() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let mut quota = ColdWrites::default();
        assert!(!publish(&mut quota, dir, "first", CACHE_QUOTA_BYTES - 8));
        let enabled = matches!(quota, ColdWrites::Counting(_));
        // A sandbox can deny watches. Even then the exact same files must survive.
        assert_eq!(publish(&mut quota, dir, "next", 8), enabled);
        assert!(path(dir, "first").is_file());
        assert!(!publish(&mut quota, dir, "latest", 1));
        assert!(path(dir, "latest").is_file());
        let total: u64 = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(total <= CACHE_QUOTA_BYTES);
    }

    #[test]
    fn publishing_the_head_releases_the_entire_watch_set() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let mut quota = ColdWrites::default();
        assert!(!publish(&mut quota, dir, "first", 1));
        let enabled = matches!(quota, ColdWrites::Counting(_));
        for i in 0..16 {
            assert_eq!(publish(&mut quota, dir, &i.to_string(), 1), enabled);
        }
        assert!(!publish(&mut quota, dir, "head", 1));
        assert!(matches!(quota, ColdWrites::Scan));
    }

    #[test]
    fn an_existing_cache_peer_or_external_alias_forces_a_fresh_inventory() {
        for change in ["existing", "peer", "alias", "overwrite", "replace-dir"] {
            let d = tempfile::tempdir().unwrap();
            let dir = &d.path().join("session");
            fs::create_dir(dir).unwrap();
            let mut quota = ColdWrites::default();
            if change == "existing" {
                fs::write(path(dir, "existing"), b"old").unwrap();
            }
            assert!(!publish(&mut quota, dir, "first", 1));
            let old = path(dir, "first");
            match change {
                "peer" => File::create(path(dir, "peer"))
                    .unwrap()
                    .set_len(CACHE_QUOTA_BYTES)
                    .unwrap(),
                "alias" => {
                    let alias = d.path().join("elsewhere");
                    fs::hard_link(&old, &alias).unwrap();
                    File::options()
                        .write(true)
                        .open(alias)
                        .unwrap()
                        .set_len(CACHE_QUOTA_BYTES)
                        .unwrap();
                }
                "overwrite" => fs::write(old, b"new contents").unwrap(),
                "replace-dir" => {
                    fs::rename(dir, d.path().join("previous")).unwrap();
                    fs::create_dir(dir).unwrap();
                }
                _ => {}
            }
            assert!(!publish(&mut quota, dir, "keep", 2), "{change}");
            assert!(matches!(quota, ColdWrites::Scan));
            assert_eq!(fs::metadata(path(dir, "keep")).unwrap().len(), 2);
            let total: u64 = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum();
            assert!(total <= CACHE_QUOTA_BYTES);
        }
    }
}
