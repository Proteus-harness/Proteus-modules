use super::*;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, symlink};

#[test]
fn mounts_reject_missing_work_aliases_and_non_session_paths() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("working-context/project/aa");
    let workspace = root.path().join("workspace");
    let work = dir.join("work");
    let open = || ManagedContext::open(&dir, "aa", &workspace);
    let create = |path: &Path| {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)
            .unwrap()
    };
    create(&dir);
    create(&workspace);
    assert!(open().is_err());
    symlink(&workspace, &work).unwrap();
    assert!(open().is_err());
    fs::remove_file(&work).unwrap();
    create(&work);
    assert!(open().is_ok());
    assert!(ManagedContext::open(&dir, "bb", &workspace).is_err());
    assert!(ManagedContext::open(Path::new("/"), "aa", &workspace).is_err());
    assert!(ManagedContext::open(&dir, "aa", &work).is_err());

    let memory = work.join("memory.json");
    let source = dir.join("index.jsonl");
    fs::write(&source, "read-only archive").unwrap();
    symlink(&source, &memory).unwrap();
    assert!(open().is_err());
    fs::remove_file(&memory).unwrap();
    fs::hard_link(&source, &memory).unwrap();
    assert!(open().is_err());
    fs::remove_file(&memory).unwrap();
    let original = root.path().join("original");
    fs::rename(&dir, &original).unwrap();
    symlink(original, &dir).unwrap();
    assert!(open().is_err());
}
