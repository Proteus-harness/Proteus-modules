use super::*;

#[test]
fn edit_file_counts_original_nonoverlapping_matches_and_utf8_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edit.txt");
    for (input, needle, replacement, expected, n) in [
        ("🙂яяяяя\r\n🙂", "яя", "яя⭐", "🙂яя⭐яя⭐я\r\n🙂", 2),
        ("aaaaa", "aa", "", "a", 2),
        ("終a終", "終", "end", "endaend", 2),
        ("aaa", "aa", "b", "ba", 1),
    ] {
        std::fs::write(&path, input).unwrap();
        let result = invoke(
            &EditFileTool,
            dir.path(),
            json!({
                "path": "edit.txt", "old_string": needle, "new_string": replacement,
                "replace_all": n != 1
            }),
        );
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["metadata"]["replacements"], n);
        assert_eq!(result["metadata"]["bytes_written"], expected.len());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }
}

#[test]
fn edit_file_rejects_ambiguous_edits_without_replacing_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edit.txt");
    let original = "aaaaaaa";
    std::fs::write(&path, original).unwrap();
    let result = invoke(
        &EditFileTool,
        dir.path(),
        json!({
            "path":"edit.txt", "old_string":"aa", "new_string":"z"
        }),
    );
    assert_eq!(result["ok"], false);
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("matches 3 locations")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn sparse_shrinking_edit_does_not_build_another_full_file() {
    use crate::edit::MATERIALIZED_EDIT_BYTES;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.txt");
    let block = "🌲α".repeat(60_000);
    let input = format!("{block}old mark\r\n{block}old mark\n{block}");
    let expected = format!("{block}new\r\n{block}new\n{block}");
    std::fs::write(&path, &input).unwrap();
    MATERIALIZED_EDIT_BYTES.set(0);
    let result = invoke(
        &EditFileTool,
        dir.path(),
        json!({
            "path": "large.txt", "old_string": "old mark", "new_string": "new",
            "replace_all": true,
        }),
    );
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["metadata"]["replacements"], 2);
    assert_eq!(result["metadata"]["bytes_written"], expected.len());
    assert!(std::fs::read_to_string(&path).unwrap() == expected);
    let owned = MATERIALIZED_EDIT_BYTES.get();
    println!("materialized replacement bytes: {owned}");
    assert_eq!(owned, 0);

    let repeated = "старый\n".repeat(60_000);
    let dense_expected = "new\n".repeat(60_000);
    std::fs::write(&path, repeated).unwrap();
    let dense = invoke(
        &EditFileTool,
        dir.path(),
        json!({
            "path": "large.txt", "old_string": "старый", "new_string": "new",
            "replace_all": true,
        }),
    );
    assert_eq!(dense["ok"], true, "{dense}");
    assert!(std::fs::read_to_string(&path).unwrap() == dense_expected);
    assert_eq!(MATERIALIZED_EDIT_BYTES.get(), dense_expected.len());
}
