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
fn edit_file_preserves_output_across_the_saved_match_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide.txt");
    let gap = "α🦀 block\r\n".repeat(460);
    for count in [1, 2, 31, 32, 33, 64] {
        let input = (gap.clone() + "旧旧\r\n").repeat(count) + "tail\r";
        for replacement in ["", "replacement-旧旧🧪"] {
            let expected = input.replace("旧旧", replacement);
            std::fs::write(&path, &input).unwrap();
            let result = invoke(
                &EditFileTool,
                dir.path(),
                json!({
                    "path": "wide.txt",
                    "old_string": "旧旧",
                    "new_string": replacement,
                    "replace_all": true
                }),
            );
            assert_eq!(result["ok"], true, "count {count}: {result}");
            assert_eq!(result["metadata"]["replacements"], count);
            assert_eq!(result["metadata"]["bytes_written"], expected.len());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        }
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
    assert_eq!(MATERIALIZED_EDIT_BYTES.get(), 0);
}

#[test]
fn large_dense_edits_reuse_the_input_allocation() {
    use crate::edit::MATERIALIZED_EDIT_BYTES;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dense.txt");
    for (part, needle, replacement) in [
        ("α₀\r\nx\0xxyx\n", "x", ""),
        (
            "/// λ🌲 original identifier = α; keep this\r\n",
            "identifier",
            "field",
        ),
        (
            "/// λ🌲 оригинал = α; everything else stays\r\n",
            "оригинал",
            "пример α",
        ),
        ("/// λ🌲 aaaa = α; unchanged data remains\r\n", "aaaa", "aa"),
    ] {
        let input = part.repeat(36_000);
        let expected = input.replace(needle, replacement);
        let count = input.matches(needle).count();
        std::fs::write(&path, &input).unwrap();
        MATERIALIZED_EDIT_BYTES.set(0);
        let result = invoke(
            &EditFileTool,
            dir.path(),
            json!({"path":"dense.txt","old_string":needle,"new_string":replacement,"replace_all":true}),
        );
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["metadata"]["replacements"], count);
        assert_eq!(result["metadata"]["bytes_written"], expected.len());
        assert!(std::fs::read_to_string(&path).unwrap() == expected);
        assert_eq!(MATERIALIZED_EDIT_BYTES.get(), 0, "needle {needle:?}");
    }
}

#[test]
fn edit_file_counts_only_unsaved_single_byte_matches_in_large_utf8_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.txt");
    let gap = "α🦀日\n".repeat(4200);
    for needle in [";", "\0", "\n"] {
        let gap = if needle == "\n" {
            gap.replace('\n', "")
        } else {
            gap.clone()
        };
        for count in [1, 2, 31, 32, 33, 97] {
            let head = needle.repeat(count - 1);
            let input = format!("{head}{gap}{needle}");
            for replace_all in [false, true] {
                std::fs::write(&path, &input).unwrap();
                let replacement = "готово";
                let result = invoke(
                    &EditFileTool,
                    dir.path(),
                    json!({
                        "path": "large.txt", "old_string": needle, "new_string": replacement,
                        "replace_all": replace_all,
                    }),
                );
                if replace_all || count == 1 {
                    let expected = input.replace(needle, replacement);
                    assert_eq!(result["ok"], true, "{result}");
                    assert_eq!(result["metadata"]["replacements"], count);
                    assert_eq!(result["metadata"]["bytes_written"], expected.len());
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
                } else {
                    assert_eq!(result["ok"], false, "{result}");
                    assert_eq!(
                        result["error"],
                        format!(
                            "old_string matches {count} locations; provide more surrounding context to make it unique or set replace_all"
                        )
                    );
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), input);
                }
                assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
            }
        }
    }
}

#[test]
fn large_single_ascii_substitutions_reuse_the_input_and_preserve_utf8() {
    use crate::edit::MATERIALIZED_EDIT_BYTES;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("separators.txt");
    let input = "Пример; retained 🦀; поля\0разделены\0\r\n".repeat(24_000);
    for (old, new) in [(";", ","), ("\0", "\t"), ("\r", " ")] {
        let want = input.replace(old, new);
        let count = input.matches(old).count();
        std::fs::write(&path, &input).unwrap();
        MATERIALIZED_EDIT_BYTES.set(0);
        let result = invoke(
            &EditFileTool,
            dir.path(),
            json!({
                "path": "separators.txt", "old_string": old, "new_string": new,
                "replace_all": true
            }),
        );
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["metadata"]["replacements"], count);
        assert_eq!(result["metadata"]["bytes_written"], input.len());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        assert_eq!(MATERIALIZED_EDIT_BYTES.get(), 0, "needle {old:?}");
    }
}

#[test]
fn dense_equal_width_edits_keep_the_owned_buffer_and_original_match_order() {
    use crate::edit::MATERIALIZED_EDIT_BYTES;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dense-equal.txt");
    for (needle, replacement, gap, prefix) in [
        ("abcdefgh", "ijklmnop", "xyz", 0),
        ("aaaaaaaa", "aaaaaaba", "a", 0),
        ("🦀🦀", "éééé", "α", 32 * 1024),
        ("ABCDEFGHIJKLMNOP", "qrstuvwxyz012345", "x", 256 * 1024),
    ] {
        let input = "x".repeat(prefix) + &format!("{needle}{gap}").repeat(60_000);
        assert!(input.len() >= 512 * 1024 && input.len() <= 2 * 1024 * 1024);
        let expected = input.replace(needle, replacement);
        let count = input.matches(needle).count();
        assert!(input.len() / count < 32);
        std::fs::write(&path, &input).unwrap();
        MATERIALIZED_EDIT_BYTES.set(0);
        let result = invoke(
            &EditFileTool,
            dir.path(),
            json!({"path":"dense-equal.txt","old_string":needle,"new_string":replacement,"replace_all":true}),
        );
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["metadata"]["replacements"], count);
        assert_eq!(result["metadata"]["bytes_written"], expected.len());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(MATERIALIZED_EDIT_BYTES.get(), 0);
    }
}

#[test]
fn equal_width_replace_all_keeps_missing_and_ambiguous_edits_unpublished() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("equal.txt");
    let original = "🌲aaaaa\r\n";
    for (needle, replacement, replace_all, error) in [
        ("zz", "aa", true, "old_string not found"),
        ("aa", "ba", false, "matches 2 locations"),
        ("aa", "aa", true, "old_string and new_string are identical"),
    ] {
        std::fs::write(&path, original).unwrap();
        let result = invoke(
            &EditFileTool,
            dir.path(),
            json!({"path":"equal.txt","old_string":needle,"new_string":replacement,"replace_all":replace_all}),
        );
        assert_eq!(result["ok"], false, "{result}");
        assert!(
            result["error"].as_str().unwrap().contains(error),
            "{result}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    let result = invoke(
        &EditFileTool,
        dir.path(),
        json!({"path":"equal.txt","old_string":"aa","new_string":"ba","replace_all":true}),
    );
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["metadata"]["replacements"], 2);
    assert_eq!(result["metadata"]["bytes_written"], original.len());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "🌲babaa\r\n");
}
#[test]
fn canceled_edit_does_not_publish_stage_or_keep_temporary_file() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StopOnProbe {
        probes: AtomicUsize,
        stop_on: usize,
        fail: bool,
    }
    impl ToolModuleHost for StopOnProbe {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            let probe = self.probes.fetch_add(1, Ordering::Relaxed) + 1;
            if probe >= self.stop_on && self.fail {
                return Err(ProcessModuleError::new("fixture cancellation probe failed"));
            }
            Ok(probe >= self.stop_on)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edit.txt");
    let context = ToolModuleInvocationContext {
        skills: Default::default(),
        cwd: dir.path().to_path_buf(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        config: json!({}),
    };
    for (original, old, replacement, stop_on, fail) in [
        ("a".repeat(1024), "a", "z".repeat(4096), 1, false),
        ("a".repeat(1024), "a", "z".repeat(4096), 2, false),
        ("a".repeat(1024), "a", "z".repeat(4096), 3, false),
        ("a".repeat(1024), "a", "z".repeat(4096), 3, true),
        ("abc".to_owned(), "b", "z".to_owned(), 3, false),
        ("ab".repeat(70_000), "ab", "cd".to_owned(), 3, false),
    ] {
        std::fs::write(&path, &original).unwrap();
        let call = json!({
            "id":"edit-stop", "name":"edit_file",
            "args":{"path":"edit.txt","old_string":old,"new_string":replacement,"replace_all":true}
        });
        let mut host = StopOnProbe {
            probes: AtomicUsize::new(0),
            stop_on,
            fail,
        };
        let result = EditFileTool.invoke_json(
            call.to_string(),
            serde_json::to_string(&context).unwrap(),
            &mut host,
        );
        if fail {
            assert_eq!(
                result.unwrap_err().message,
                "fixture cancellation probe failed"
            );
        } else {
            let result: Value = serde_json::from_str(&result.unwrap()).unwrap();
            assert_eq!(result["ok"], false, "{result}");
            assert_eq!(result["error"], "edit_file canceled");
        }
        assert!(host.probes.load(Ordering::Relaxed) >= stop_on);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    std::fs::write(&path, "abc").unwrap();
    let next = invoke(
        &EditFileTool,
        dir.path(),
        json!({"path":"edit.txt","old_string":"b","new_string":"z"}),
    );
    assert_eq!(next["ok"], true, "{next}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "azc");
}
