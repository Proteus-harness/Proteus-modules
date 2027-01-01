//! `find_files` tool: поиск файлов по glob через ripgrep `--files`.

use std::{path::Path, process::Command, time::Duration};

use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::{Value, json};

use crate::util::{
    err_result, optional_positive_usize, parse_invocation, required_string, run_lines_limited,
    workspace_path,
};

const FIND_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_MAX_RESULTS: usize = 100;
const MAX_MAX_RESULTS: usize = 1_000;

pub struct FindFilesTool;

impl ToolModule for FindFilesTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "find_files",
            "description": "Find workspace files by glob pattern using ripgrep --files. Prefer this over shell find/ls for read-only file discovery. Output is bounded to 1 MiB of JSON-encoded text.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern, for example \"**/*.rs\" or \"crates/**/Cargo.toml\"."
                    },
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative search root. Defaults to workspace root."
                    },
                    "exclude": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional glob patterns to exclude."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum paths to return. Defaults to 100 and is capped at 1000."
                    }
                },
                "required": ["pattern"]
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "ReadOnly",
            "supports_parallel_tool_calls": true,
            "timeout_ms": FIND_TIMEOUT.as_millis() as u64,
            "metadata": {
                "hot": true,
                "category": "filesystem",
                "tags": ["filesystem", "find", "glob", "files"],
                "aliases": ["find files", "list matching files", "file glob"]
            }
        });
        String::from(spec.to_string())
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        let (mut call, context) = parse_invocation(call_json, context_json)?;

        let pattern = match required_string(&call.args, "pattern", &call.name) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let cwd_path = context.cwd.as_path();
        let base = match std::fs::canonicalize(cwd_path) {
            Ok(path) => path,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to canonicalize cwd {}: {e}", cwd_path.display()),
                );
            }
        };
        let root_arg = call.args.get("path").and_then(Value::as_str).unwrap_or(".");
        let root = match workspace_path(&base, Path::new(root_arg)) {
            Ok(path) => path,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let root_relative = match root.strip_prefix(&base) {
            Ok(path) if path.as_os_str().is_empty() => ".".to_owned(),
            Ok(path) => path.display().to_string(),
            Err(_) => return err_result(&call.id, &call.name, "path escapes workspace".to_owned()),
        };
        let max_results = match optional_positive_usize(&call.args, "max_results", &call.name) {
            Ok(value) => value.unwrap_or(DEFAULT_MAX_RESULTS).min(MAX_MAX_RESULTS),
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let exclude = match validated_exclusions(&call.args, &call.name) {
            Ok(value) => value,
            Err(e) => return err_result(&call.id, &call.name, e),
        };

        let command = find_command(&base, &root_relative, pattern, exclude);
        // Command owns its arguments. The successful reply echoes these two
        // original JSON fields, so retain their owners instead of cloning
        // every exclusion before the search and again into metadata.
        let (pattern, exclude) = take_metadata_arguments(std::mem::take(&mut call.args));

        let collected = match run_lines_limited(
            command,
            max_results,
            FIND_TIMEOUT,
            normalize_rg_file_path,
            || host.is_cancelled().map_err(std::io::Error::other),
        ) {
            Ok(result) => result,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to run ripgrep files search: {e} (is 'rg' installed?)"),
                );
            }
        };
        let metadata = find_metadata(
            pattern,
            &root,
            exclude,
            collected.count,
            max_results,
            collected.byte_limited,
        );
        collected.into_reply(&call.id, &call.name, metadata)
    }
}

// Validate precisely the existing optional string-array contract without
// allocating another vector of already-owned strings.
fn validated_exclusions<'a>(args: &'a Value, tool_name: &str) -> Result<&'a [Value], String> {
    let Some(value) = args.get("exclude") else {
        return Ok(&[]);
    };
    let Some(values) = value.as_array() else {
        return Err(format!("tool '{tool_name}' requires array arg 'exclude'"));
    };
    for value in values {
        if !value.is_string() {
            return Err(format!(
                "tool '{tool_name}' requires array arg 'exclude' to contain only strings"
            ));
        }
    }
    Ok(values)
}

fn find_command(base: &Path, root_relative: &str, pattern: &str, exclude: &[Value]) -> Command {
    let mut command = Command::new("rg");
    command
        .current_dir(base)
        .arg("--files")
        .arg("--glob")
        .arg(pattern);
    for value in exclude {
        let pattern = value.as_str().expect("validated exclude");
        command.arg("--glob").arg(format!("!{pattern}"));
    }
    command
        .arg("--")
        .arg(root_relative)
        .stdin(std::process::Stdio::null());
    command
}

fn take_metadata_arguments(mut args: Value) -> (Value, Value) {
    let pattern = args
        .get_mut("pattern")
        .map(Value::take)
        .expect("validated pattern");
    let exclude = args
        .get_mut("exclude")
        .map(Value::take)
        .unwrap_or_else(|| Value::Array(Vec::new()));
    (pattern, exclude)
}

fn find_metadata(
    pattern: Value,
    root: &Path,
    exclude: Value,
    match_count: usize,
    max_results: usize,
    byte_limited: bool,
) -> Value {
    // Same insertion order as the previous json! object, including builds
    // with serde_json's preserve_order feature. Both large fields move.
    let mut metadata = Value::Object(serde_json::Map::from_iter([
        ("pattern".to_owned(), pattern),
        ("path".to_owned(), Value::String(root.display().to_string())),
        ("exclude".to_owned(), exclude),
        ("match_count".to_owned(), Value::from(match_count)),
        ("max_results".to_owned(), Value::from(max_results)),
        (
            "truncated".to_owned(),
            Value::Bool(byte_limited || match_count >= max_results),
        ),
    ]));
    if byte_limited {
        metadata["truncation_reason"] = json!("output_budget");
    }
    metadata
}

fn normalize_rg_file_path(path: &str) -> &str {
    path.strip_prefix("./").unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::ExecutionAttribution,
        domain::new_execution_id,
        process_module::{ToolModuleHost, ToolModuleInvocationContext},
        tool_support::{ok_result, optional_string_array},
    };

    const CALL_ID: &str = "find\\\"🦀";
    const TOOL_NAME: &str = "find_files";

    struct Host(bool);

    impl ToolModuleHost for Host {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(self.0)
        }
    }

    fn invoke(cwd: &Path, args: Value, canceled: bool) -> String {
        let context = ToolModuleInvocationContext {
            skills: Default::default(),
            cwd: cwd.to_path_buf(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: json!({}),
        };
        FindFilesTool
            .invoke_json(
                json!({"id":CALL_ID,"name":TOOL_NAME,"args":args}).to_string(),
                serde_json::to_string(&context).unwrap(),
                &mut Host(canceled),
            )
            .unwrap()
    }

    // Exact original metadata projection through the pinned SDK validator.
    fn reference_metadata(
        args: &Value,
        root: &Path,
        match_count: usize,
        max_results: usize,
        byte_limited: bool,
    ) -> Value {
        let pattern = required_string(args, "pattern", TOOL_NAME)
            .unwrap()
            .to_owned();
        let exclude = optional_string_array(args, "exclude", TOOL_NAME).unwrap();
        let mut metadata = json!({
            "pattern": pattern,
            "path": root.display().to_string(),
            "exclude": exclude,
            "match_count": match_count,
            "max_results": max_results,
            "truncated": byte_limited || match_count >= max_results,
        });
        if byte_limited {
            metadata["truncation_reason"] = json!("output_budget");
        }
        metadata
    }

    fn reference_command(base: &Path, root_relative: &str, args: &Value) -> Command {
        let pattern = required_string(args, "pattern", TOOL_NAME)
            .unwrap()
            .to_owned();
        let exclude = optional_string_array(args, "exclude", TOOL_NAME).unwrap();
        let mut command = Command::new("rg");
        command
            .current_dir(base)
            .arg("--files")
            .arg("--glob")
            .arg(&pattern);
        for pattern in &exclude {
            command.arg("--glob").arg(format!("!{pattern}"));
        }
        command
            .arg("--")
            .arg(root_relative)
            .stdin(std::process::Stdio::null());
        command
    }

    fn wide_exclusions() -> Vec<String> {
        let mut exclude = vec!["drop.rs".to_owned()];
        let tail = "x".repeat(116);
        exclude.extend((1..4000).map(|i| format!("unused-{i:04}-{tail}")));
        exclude
    }

    #[test]
    fn metadata_arguments_preserve_wire_and_original_string_owners() {
        for args in [
            json!({"pattern":"**/*.rs"}),
            json!({"pattern":"**/*.rs","exclude":[]}),
            json!({
                "pattern":"quote\\\"🦀.rs",
                "exclude":["a\\b", "a\\b", "quote\"é", "", "nul\u{0000}"],
                "unused":{"large":"not echoed"}
            }),
        ] {
            let root = Path::new("root/é");
            let before = reference_command(root, ".", &args);
            let after = find_command(
                root,
                ".",
                required_string(&args, "pattern", TOOL_NAME).unwrap(),
                validated_exclusions(&args, TOOL_NAME).unwrap(),
            );
            assert_eq!(before.get_program(), after.get_program());
            assert_eq!(before.get_current_dir(), after.get_current_dir());
            assert_eq!(
                before.get_args().collect::<Vec<_>>(),
                after.get_args().collect::<Vec<_>>()
            );
            let pattern_ptr = args["pattern"].as_str().unwrap().as_ptr();
            let exclude_ptr = args
                .get("exclude")
                .and_then(Value::as_array)
                .filter(|items| !items.is_empty())
                .map(|items| (items.as_ptr(), items[0].as_str().unwrap().as_ptr()));
            let expected: Vec<_> = [(0, false), (1, false), (2, true)]
                .into_iter()
                .map(|(count, limited)| reference_metadata(&args, root, count, 2, limited))
                .collect();
            let (pattern, exclude) = take_metadata_arguments(args);
            assert_eq!(pattern.as_str().unwrap().as_ptr(), pattern_ptr);
            if let Some((items, first)) = exclude_ptr {
                let exclude = exclude.as_array().unwrap();
                assert_eq!(exclude.as_ptr(), items);
                assert_eq!(exclude[0].as_str().unwrap().as_ptr(), first);
            }
            let mut expected = expected.into_iter();
            for (count, limited) in [(0, false), (1, false)] {
                let actual =
                    find_metadata(pattern.clone(), root, exclude.clone(), count, 2, limited);
                assert_eq!(
                    ok_result(CALL_ID, TOOL_NAME, "out\\\"🦀".to_owned(), actual).unwrap(),
                    ok_result(
                        CALL_ID,
                        TOOL_NAME,
                        "out\\\"🦀".to_owned(),
                        expected.next().unwrap(),
                    )
                    .unwrap()
                );
            }
            let actual = find_metadata(pattern, root, exclude, 2, 2, true);
            assert_eq!(actual["pattern"].as_str().unwrap().as_ptr(), pattern_ptr);
            if let Some((items, first)) = exclude_ptr {
                let exclude = actual["exclude"].as_array().unwrap();
                assert_eq!(exclude.as_ptr(), items);
                assert_eq!(exclude[0].as_str().unwrap().as_ptr(), first);
            }
            assert_eq!(
                ok_result(CALL_ID, TOOL_NAME, "out\\\"🦀".to_owned(), actual).unwrap(),
                ok_result(
                    CALL_ID,
                    TOOL_NAME,
                    "out\\\"🦀".to_owned(),
                    expected.next().unwrap(),
                )
                .unwrap()
            );
            assert!(expected.next().is_none());
        }
    }

    #[test]
    fn find_files_owned_metadata_matches_real_rg_default_and_small_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep.rs"), "keep").unwrap();
        std::fs::write(dir.path().join("drop.rs"), "drop").unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (args, max_results, count, output) in [
            (json!({"pattern":"keep.rs"}), 100, 1, "keep.rs"),
            (json!({"pattern":"keep.rs","exclude":[]}), 100, 1, "keep.rs"),
            (
                json!({"pattern":"*.rs","exclude":["drop.rs","drop.rs","unseen \"é.rs"],"max_results":1}),
                1,
                1,
                "keep.rs",
            ),
            (json!({"pattern":"absent.rs"}), 100, 0, "(no matches)"),
        ] {
            let expected = ok_result(
                CALL_ID,
                TOOL_NAME,
                output.to_owned(),
                reference_metadata(&args, &root, count, max_results, false),
            )
            .unwrap();
            assert_eq!(invoke(dir.path(), args, false), expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn find_files_owned_metadata_matches_real_rg_wide_exclusions() {
        // A real Linux child receives 4,000 exclusion values, not one oversized
        // argument. All long exclusions are literal and leave keep.rs visible.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep.rs"), "keep").unwrap();
        std::fs::write(dir.path().join("drop.rs"), "drop").unwrap();
        let root = dir.path().canonicalize().unwrap();
        // The first request also fits code_mode's actual 64 KiB per-call
        // JSON argument cap; 501 such exclusions would exceed it by 4 B.
        // The larger native tool invocation is conditional direct-input stress.
        for (n, argument_bytes) in [(500, 65_409), (4000, 523_909)] {
            let mut exclude = wide_exclusions();
            exclude.truncate(n);
            assert_eq!(exclude.len(), n);
            assert!(exclude[1..].iter().all(|value| value.len() == 128));
            let args = json!({"pattern":"*.rs","exclude":exclude});
            assert_eq!(args.to_string().len(), argument_bytes);
            if n == 500 {
                assert!(argument_bytes <= 64 * 1024);
            } else {
                assert!(argument_bytes > 64 * 1024);
            }
            let expected = ok_result(
                CALL_ID,
                TOOL_NAME,
                "keep.rs".to_owned(),
                reference_metadata(&args, &root, 1, DEFAULT_MAX_RESULTS, false),
            )
            .unwrap();
            assert!(expected.len() < 1024 * 1024);
            assert_eq!(invoke(dir.path(), args, false), expected);
        }
    }

    #[test]
    fn exclusions_preserve_schema_diagnostics_and_admission_order() {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            json!({}),
            json!({"exclude":[]}),
            json!({"exclude":["one","one","é"]}),
            json!({"exclude":null}),
            json!({"exclude":"one"}),
            json!({"exclude":["one",false]}),
        ] {
            let original = optional_string_array(&args, "exclude", TOOL_NAME);
            let borrowed = validated_exclusions(&args, TOOL_NAME).map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            });
            assert_eq!(original, borrowed);
        }
        let mut invalid = json!(wide_exclusions());
        invalid.as_array_mut().unwrap().push(Value::Null);
        let args = json!({"pattern":"*.rs","exclude":invalid});
        let error = optional_string_array(&args, "exclude", TOOL_NAME).unwrap_err();
        assert_eq!(validated_exclusions(&args, TOOL_NAME).unwrap_err(), error);
        assert_eq!(
            invoke(dir.path(), args, false),
            err_result(CALL_ID, TOOL_NAME, error).unwrap()
        );
        let invalid = json!({"exclude":null,"max_results":0});
        assert_eq!(
            invoke(dir.path(), invalid.clone(), false),
            err_result(
                CALL_ID,
                TOOL_NAME,
                required_string(&invalid, "pattern", TOOL_NAME).unwrap_err(),
            )
            .unwrap()
        );
        let args = json!({"pattern":"*.rs","exclude":null,"max_results":0});
        let absent = dir.path().join("missing");
        let error = std::fs::canonicalize(&absent).unwrap_err();
        assert_eq!(
            invoke(&absent, args.clone(), false),
            err_result(
                CALL_ID,
                TOOL_NAME,
                format!("failed to canonicalize cwd {}: {error}", absent.display()),
            )
            .unwrap()
        );
        assert_eq!(
            invoke(dir.path(), args.clone(), false),
            err_result(
                CALL_ID,
                TOOL_NAME,
                optional_positive_usize(&args, "max_results", TOOL_NAME).unwrap_err(),
            )
            .unwrap()
        );
    }

    #[test]
    fn find_files_keeps_cancel_and_spawn_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let args = json!({"pattern":"*.rs", "exclude":["skip.rs"]});
        assert_eq!(
            invoke(dir.path(), args, true),
            err_result(
                CALL_ID,
                TOOL_NAME,
                "failed to run ripgrep files search: rg canceled (is 'rg' installed?)".to_owned(),
            )
            .unwrap()
        );
        let args = json!({"pattern":"*.rs", "exclude":["nul\u{0000}"]});
        let error = run_lines_limited(
            reference_command(&root, ".", &args),
            DEFAULT_MAX_RESULTS,
            FIND_TIMEOUT,
            normalize_rg_file_path,
            || Ok(false),
        )
        .err()
        .unwrap();
        assert_eq!(
            invoke(dir.path(), args, false),
            err_result(
                CALL_ID,
                TOOL_NAME,
                format!("failed to run ripgrep files search: {error} (is 'rg' installed?)"),
            )
            .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn find_files_keeps_workspace_containment_before_exclusion_validation() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("outside")).unwrap();
        let base = dir.path().canonicalize().unwrap();
        let error = workspace_path(&base, Path::new("outside")).unwrap_err();
        assert_eq!(
            invoke(
                dir.path(),
                json!({"pattern":"*.rs","path":"outside","exclude":null}),
                false,
            ),
            err_result(CALL_ID, TOOL_NAME, error).unwrap()
        );
    }

    #[test]
    fn strips_exactly_one_leading_prefix() {
        let paths = [".//abs", "./путь.txt", "a/./b", "././a", "./", "", "tail"];
        assert_eq!(
            paths.map(normalize_rg_file_path),
            ["/abs", "путь.txt", "a/./b", "./a", "", "", "tail"]
        );
    }
}
