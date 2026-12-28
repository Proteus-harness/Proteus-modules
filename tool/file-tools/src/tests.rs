use proteus_contracts::{
    contracts::ExecutionAttribution,
    domain::new_execution_id,
    process_module::{ProcessModuleError, ToolModule, ToolModuleHost, ToolModuleInvocationContext},
};
use serde_json::{Value, json};

use super::*;
use crate::{find::FindFilesTool, read_many::ReadManyFilesTool, search::GrepTool};

mod edit_stream;
mod read_eol;
mod read_utf8;

struct TestToolHost;

impl ToolModuleHost for TestToolHost {
    fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
        Ok(false)
    }
}

fn invoke<T: ToolModule>(tool: &T, cwd: &std::path::Path, args: Value) -> Value {
    let call = json!({
        "id": "call_test",
        "name": serde_json::from_str::<Value>(tool.spec_json().as_str())
            .expect("spec json")["name"]
            .as_str()
            .expect("tool name"),
        "args": args
    });
    let context = ToolModuleInvocationContext {
        skills: Default::default(),
        cwd: cwd.to_path_buf(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        config: json!({}),
    };
    let mut host = TestToolHost;
    match tool.invoke_json(
        call.to_string(),
        serde_json::to_string(&context).expect("context json"),
        &mut host,
    ) {
        Ok(result) => serde_json::from_str(result.as_str()).expect("tool result"),
        Err(err) => panic!("module error: {}", err.message),
    }
}

#[test]
fn grep_budgets_real_json_output_from_generated_logs() {
    let workspace = tempfile::tempdir().unwrap();
    let source_line = format!("needle {}\n", "🦀\"\\\t".repeat(210));
    std::fs::write(
        workspace.path().join("generated.log"),
        source_line.repeat(580),
    )
    .unwrap();

    let result = invoke(
        &GrepTool,
        workspace.path(),
        json!({"pattern":"needle","max_results":1000}),
    );
    assert_eq!(result["ok"], true, "{result}");
    let output = result["output"].as_str().unwrap();
    let wire_bytes = serde_json::to_vec(output).unwrap().len();
    let count = result["metadata"]["match_count"].as_u64().unwrap();
    println!("generated grep output: {wire_bytes} serialized bytes, {count} matches returned");
    assert!(wire_bytes <= 1024 * 1024);
    assert!(count > 0 && count < 580);
    assert_eq!(result["metadata"]["truncated"], true);
    assert_eq!(result["metadata"]["truncation_reason"], "output_budget");
    assert!(output.lines().last().unwrap().contains("Narrow"));
    assert_eq!(output.lines().count(), count as usize + 1);
}

#[test]
fn read_file_supports_line_ranges_and_line_numbers() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("sample.txt"), "one\ntwo\nthree\n").expect("sample");

    let result = invoke(
        &ReadFileTool,
        dir.path(),
        json!({
            "path": "sample.txt",
            "start_line": 2,
            "limit": 1,
            "line_numbers": true
        }),
    );

    assert_eq!(result["ok"], true);
    assert_eq!(result["output"], "2\ttwo");
    assert_eq!(result["metadata"]["start_line"], 2);
    assert_eq!(result["metadata"]["end_line"], 2);
    assert_eq!(result["metadata"]["truncated"], true);
}

#[test]
fn read_file_rejects_full_read_above_size_limit_but_allows_ranges() {
    let dir = tempfile::tempdir().expect("workspace");
    let content = "x\n".repeat(crate::read::MAX_READ_FILE_BYTES as usize / 2 + 1);
    std::fs::write(dir.path().join("large.txt"), content).expect("large file");

    let full = invoke(&ReadFileTool, dir.path(), json!({ "path": "large.txt" }));

    assert_eq!(full["ok"], false);
    assert!(full["error"].as_str().unwrap().contains("too large"));

    let ranged = invoke(
        &ReadFileTool,
        dir.path(),
        json!({
            "path": "large.txt",
            "start_line": 2,
            "limit": 2,
            "line_numbers": true
        }),
    );

    assert_eq!(ranged["ok"], true);
    assert_eq!(ranged["output"], "2\tx\n3\tx");
    assert_eq!(ranged["metadata"]["truncated"], true);
}

#[test]
fn read_file_preserves_counts_and_endings_when_reading_past_many_short_rows() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = "\r\nя\n".repeat(20_000);
    let tail = "€\r\nконец\r";
    let content = prefix + tail;
    std::fs::write(dir.path().join("mixed.txt"), &content).unwrap();
    let full = invoke(&ReadFileTool, dir.path(), json!({"path": "mixed.txt"}));
    assert_eq!(full["ok"], true);
    assert_eq!(full["output"], content);
    assert_eq!(full["metadata"]["total_lines"], 40_002);
    assert_eq!(full["metadata"]["returned_lines"], 40_002);
    assert_eq!(full["metadata"]["truncated"], false);

    let ranged = invoke(
        &ReadFileTool,
        dir.path(),
        json!({"path": "mixed.txt", "start_line": 40_001, "limit": 2}),
    );
    assert_eq!(ranged["ok"], true);
    assert_eq!(ranged["output"], tail);
    assert_eq!(ranged["metadata"]["scanned_bytes"], content.len());
    assert_eq!(ranged["metadata"]["total_lines"], 40_002);
    assert_eq!(ranged["metadata"]["end_line"], 40_002);
    assert_eq!(ranged["metadata"]["truncated"], false);
}

#[test]
fn write_file_creates_file_inside_workspace() {
    let dir = tempfile::tempdir().expect("workspace");

    let result = invoke(
        &WriteFileTool,
        dir.path(),
        json!({
            "path": "notes/out.txt",
            "content": "hello"
        }),
    );

    assert_eq!(result["ok"], true);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes/out.txt")).expect("written file"),
        "hello"
    );
    assert_eq!(result["metadata"]["bytes_written"], 5);
}

#[test]
fn edit_file_replaces_unique_match() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("main.rs"), "fn main() {\n    old();\n}\n").expect("file");

    let result = invoke(
        &EditFileTool,
        dir.path(),
        json!({
            "path": "main.rs",
            "old_string": "    old();",
            "new_string": "    new();"
        }),
    );

    assert_eq!(result["ok"], true);
    assert_eq!(result["metadata"]["replacements"], 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("main.rs")).expect("edited"),
        "fn main() {\n    new();\n}\n"
    );
}

#[test]
fn growing_wide_edits_resume_at_the_first_unsaved_match() {
    let dir = tempfile::tempdir().expect("workspace");
    let path = dir.path().join("wide.txt");
    let needle = "replace_🧭";
    let replacement = "добавить содержимое";
    let source = format!(
        "{}{}end",
        "x".repeat(512 * 1024),
        "replace_🧭\r\n".repeat(35)
    );
    std::fs::write(&path, &source).unwrap();
    let result = invoke(
        &EditFileTool,
        dir.path(),
        json!({ "path": "wide.txt", "old_string": needle, "new_string": replacement, "replace_all": true }),
    );
    let expected = source.replace(needle, replacement);
    assert_eq!(result["ok"], true);
    assert_eq!(result["metadata"]["replacements"], 35);
    assert_eq!(result["metadata"]["bytes_written"], expected.len());
    assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
}

#[test]
fn edit_file_requires_unique_match_unless_replace_all() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("dup.txt"), "x\nx\n").expect("file");

    let ambiguous = invoke(
        &EditFileTool,
        dir.path(),
        json!({ "path": "dup.txt", "old_string": "x", "new_string": "y" }),
    );
    assert_eq!(ambiguous["ok"], false);
    assert!(
        ambiguous["error"]
            .as_str()
            .unwrap()
            .contains("matches 2 locations")
    );

    let replaced = invoke(
        &EditFileTool,
        dir.path(),
        json!({ "path": "dup.txt", "old_string": "x", "new_string": "y", "replace_all": true }),
    );
    assert_eq!(replaced["ok"], true);
    assert_eq!(replaced["metadata"]["replacements"], 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("dup.txt")).expect("edited"),
        "y\ny\n"
    );
}

#[test]
fn edit_file_errors_when_old_string_is_missing_or_degenerate() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("a.txt"), "content\n").expect("file");

    let not_found = invoke(
        &EditFileTool,
        dir.path(),
        json!({ "path": "a.txt", "old_string": "absent", "new_string": "x" }),
    );
    assert_eq!(not_found["ok"], false);
    assert!(not_found["error"].as_str().unwrap().contains("not found"));

    let identical = invoke(
        &EditFileTool,
        dir.path(),
        json!({ "path": "a.txt", "old_string": "content", "new_string": "content" }),
    );
    assert_eq!(identical["ok"], false);
    assert!(identical["error"].as_str().unwrap().contains("identical"));

    let empty = invoke(
        &EditFileTool,
        dir.path(),
        json!({ "path": "a.txt", "old_string": "", "new_string": "x" }),
    );
    assert_eq!(empty["ok"], false);
    assert!(empty["error"].as_str().unwrap().contains("write_file"));
}

#[test]
fn read_and_edit_tools_report_missing_files() {
    let dir = tempfile::tempdir().expect("workspace");
    for (name, result) in [
        (
            "read_file",
            invoke(&ReadFileTool, dir.path(), json!({ "path": "missing.txt" })),
        ),
        (
            "read_many_files",
            invoke(
                &ReadManyFilesTool,
                dir.path(),
                json!({ "paths": ["missing.txt"] }),
            ),
        ),
        (
            "edit_file",
            invoke(
                &EditFileTool,
                dir.path(),
                json!({ "path": "missing.txt", "old_string": "a", "new_string": "b" }),
            ),
        ),
    ] {
        assert_eq!(result["ok"], false, "{name}: {result}");
        assert!(
            result["error"].as_str().unwrap().contains("canonicalize"),
            "{name}: {result}"
        );
    }
}

#[test]
fn list_dir_returns_sorted_entries_with_kind() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("b.txt"), "b").expect("b");
    std::fs::create_dir(dir.path().join("a_dir")).expect("a_dir");

    let result = invoke(&ListDirTool, dir.path(), json!({ "path": "." }));

    assert_eq!(result["ok"], true);
    assert_eq!(result["output"], "dir\ta_dir\nfile\tb.txt");
    assert_eq!(
        result["metadata"],
        json!({
            "entry_count": 2, "tool": "list_dir", "path": dir.path().canonicalize().unwrap(),
        })
    );
}

#[test]
fn read_many_files_reads_multiple_files_with_line_numbers() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("a");
    std::fs::write(dir.path().join("b.txt"), "three\n").expect("b");

    let result = invoke(
        &ReadManyFilesTool,
        dir.path(),
        json!({
            "paths": ["a.txt", "b.txt"],
            "line_numbers": true,
            "max_bytes_total": 200
        }),
    );

    assert_eq!(result["ok"], true);
    assert_eq!(result["metadata"]["file_count"], 2);
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("== a.txt ==\n1\tone\n2\ttwo"), "{output}");
    assert!(output.contains("== b.txt ==\n1\tthree"), "{output}");
}

#[test]
fn read_many_files_enforces_shared_budget() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("a.txt"), "abcd").expect("a");

    let header_bytes = "== a.txt ==\n".len();
    for budget in [1, 3, header_bytes + 3] {
        let result = invoke(
            &ReadManyFilesTool,
            dir.path(),
            json!({"paths":["a.txt"], "max_bytes_total":budget}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["metadata"]["truncated"], true);
        let output = result["output"].as_str().unwrap();
        assert!(output.len() <= budget, "budget {budget}, output {output:?}");
        assert_eq!(result["metadata"]["total_returned_bytes"], output.len());
        if budget < header_bytes {
            assert!(output.is_empty());
            assert_eq!(result["metadata"]["file_count"], 0);
        } else {
            assert_eq!(output, "== a.txt ==\nabc");
            assert_eq!(result["metadata"]["files"][0]["returned_bytes"], 3);
        }
    }

    let paths = ["long-name-first-é.txt", "long-name-second-é.txt"];
    for path in paths {
        std::fs::write(dir.path().join(path), "ééé").unwrap();
    }
    let full = format!("== {} ==\nééé\n\n== {} ==\nééé", paths[0], paths[1]);
    for budget in [1, 35, full.len() - 1, full.len()] {
        let result = invoke(
            &ReadManyFilesTool,
            dir.path(),
            json!({"paths":paths, "max_bytes_total":budget}),
        );
        assert_eq!(result["ok"], true);
        let output = result["output"].as_str().unwrap();
        assert!(output.len() <= budget);
        assert_eq!(result["metadata"]["total_returned_bytes"], output.len());
        if budget == full.len() {
            assert_eq!(output, full);
            assert_eq!(result["metadata"]["truncated"], false);
        } else {
            assert_eq!(result["metadata"]["truncated"], true);
        }
    }
}

#[test]
fn read_many_files_reports_truncated_with_line_numbers_when_rendered_output_is_longer() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("a.txt"), "abcd").expect("a");

    let result = invoke(
        &ReadManyFilesTool,
        dir.path(),
        json!({
            "paths": ["a.txt"],
            "line_numbers": true,
            "max_bytes_total": 20,
            "max_bytes_per_file": 3
        }),
    );

    assert_eq!(result["ok"], true);
    assert_eq!(result["metadata"]["files"][0]["truncated"], true);
    assert_eq!(result["metadata"]["truncated"], true);
    let output = result["output"].as_str().unwrap();
    assert!(output.len() <= 20);
    assert_eq!(result["metadata"]["total_returned_bytes"], output.len());
}

#[test]
fn read_many_numbered_budget_preserves_partial_prefixes_and_utf8() {
    let dir = tempfile::tempdir().expect("workspace");
    let text = "\n".repeat(9) + "😀\r\nend\n";
    std::fs::write(dir.path().join("f"), text).unwrap();
    let header = "== f ==\n";
    let numbered = "1\t\n2\t\n3\t\n4\t\n5\t\n6\t\n7\t\n8\t\n9\t\n10\t😀\n11\tend";
    // Cut the first overflowing line's number, tab, scalar or separator.
    for budget in 27..=numbered.len() + 1 {
        let result = invoke(
            &ReadManyFilesTool,
            dir.path(),
            json!({"paths":["f"], "line_numbers":true, "max_bytes_total":header.len() + budget}),
        );
        let bytes = numbered.floor_char_boundary(budget.min(numbered.len()));
        assert_eq!(result["output"], format!("{header}{}", &numbered[..bytes]));
        assert_eq!(result["metadata"]["files"][0]["returned_bytes"], bytes);
        assert_eq!(result["metadata"]["truncated"], budget < numbered.len());
    }
}

#[test]
fn find_files_returns_glob_matches() {
    if std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::create_dir(dir.path().join("src")).expect("src");
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn ok() {}\n").expect("lib");
    std::fs::write(dir.path().join("src/skip.txt"), "skip\n").expect("skip");

    let result = invoke(
        &FindFilesTool,
        dir.path(),
        json!({
            "pattern": "**/*.rs",
            "max_results": 10
        }),
    );

    assert_eq!(result["ok"], true);
    assert_eq!(result["output"], "src/lib.rs");
    assert_eq!(result["metadata"]["match_count"], 1);
}

#[test]
fn grep_distinguishes_no_matches_from_invalid_regex() {
    let dir = tempfile::tempdir().expect("workspace");
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();

    let absent = invoke(&GrepTool, dir.path(), json!({ "pattern": "absent" }));
    assert_eq!(absent["ok"], true);
    assert_eq!(absent["metadata"]["match_count"], 0);

    let invalid = invoke(&GrepTool, dir.path(), json!({ "pattern": "[" }));
    assert_eq!(invalid["ok"], false);
    assert!(
        invalid["error"]
            .as_str()
            .unwrap_or_default()
            .contains("regex parse error"),
        "{invalid}"
    );
}

#[test]
fn list_dir_bounds_a_generated_directory_without_losing_order_or_count() {
    const KEPT: usize = 4096;
    const TOTAL_FILES: usize = 4300;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("z-subdirectory")).unwrap();
    // Generated artifacts commonly land in a single directory. Their on-disk
    // creation order must not choose the prefix returned by the listing.
    for n in (0..TOTAL_FILES).rev() {
        std::fs::File::create(dir.path().join(format!("part-{n:04}.dat"))).unwrap();
    }
    let result = invoke(&ListDirTool, dir.path(), json!({}));
    assert_eq!(result["ok"], true);
    assert_eq!(result["metadata"]["entry_count"], TOTAL_FILES + 1);
    assert_eq!(result["metadata"]["returned_entries"], KEPT);
    assert_eq!(result["metadata"]["truncated"], true);
    let output = result["output"].as_str().unwrap();
    let mut lines = output.lines();
    assert_eq!(lines.next(), Some("dir\tz-subdirectory"));
    for n in 0..KEPT - 1 {
        assert_eq!(lines.next().unwrap(), format!("file\tpart-{n:04}.dat"));
    }
    assert_eq!(
        lines.next(),
        Some(
            "[Directory listing truncated. Use find_files with a narrower pattern or list a subdirectory.]"
        )
    );
    assert_eq!(lines.next(), None);
    assert!(serde_json::to_string(output).unwrap().len() <= 1024 * 1024);
}
