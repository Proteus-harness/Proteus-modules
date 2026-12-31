//! `read_many_files` tool: пакетное чтение нескольких UTF-8 файлов.

use std::{io::Read, path::Path};

use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::{Value, json};

use crate::read_text::decode_read_bytes;
use crate::util::{
    err_result, exact_batch_read_result, optional_positive_usize, parse_invocation, workspace_path,
};

const DEFAULT_MAX_BYTES_TOTAL: usize = 120 * 1024;
const MAX_MAX_BYTES_TOTAL: usize = 200 * 1024;
const DEFAULT_MAX_BYTES_PER_FILE: usize = 40 * 1024;
const MAX_MAX_BYTES_PER_FILE: usize = 100 * 1024;
const MAX_FILES: usize = 20;
const MIN_RAW_PREFIX_FOR_EXACT_APPEND: usize = 8 * 1024;
const RAW_APPEND_HEADROOM: usize = 4 * 1024;
const MIN_SINGLE_RAW_BYTES: usize = 64 * 1024;

pub struct ReadManyFilesTool;

impl ToolModule for ReadManyFilesTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "read_many_files",
            "description": "Read multiple UTF-8 files inside the current workspace with a shared byte budget.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Workspace-relative file paths to read. Maximum 20 files."
                    },
                    "max_bytes_total": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Total output byte budget. Defaults to 122880 and is capped at 204800."
                    },
                    "max_bytes_per_file": {
                        "type": "integer",
                        "minimum": 1,
                        "description": format!(
                            "Per-file source-text byte budget before adding line numbers. Defaults to {DEFAULT_MAX_BYTES_PER_FILE} and is capped at {MAX_MAX_BYTES_PER_FILE}. Line-number prefixes count toward the total output budget."
                        )
                    },
                    "line_numbers": {
                        "type": "boolean",
                        "description": "Prefix each returned line with its 1-based line number."
                    }
                },
                "required": ["paths"]
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "ReadOnly",
            "supports_parallel_tool_calls": true,
            "timeout_ms": 60000,
            "metadata": {
                "hot": true,
                "category": "filesystem",
                "tags": ["filesystem", "read", "files", "code"],
                "aliases": ["read files", "open multiple files", "inspect files"]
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
        let (call, context) = parse_invocation(call_json, context_json)?;

        let paths = match required_paths(&call.args, &call.name) {
            Ok(paths) => paths,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let max_bytes_total =
            match optional_positive_usize(&call.args, "max_bytes_total", &call.name) {
                Ok(value) => value
                    .unwrap_or(DEFAULT_MAX_BYTES_TOTAL)
                    .min(MAX_MAX_BYTES_TOTAL),
                Err(e) => return err_result(&call.id, &call.name, e),
            };
        let max_bytes_per_file =
            match optional_positive_usize(&call.args, "max_bytes_per_file", &call.name) {
                Ok(value) => value
                    .unwrap_or(DEFAULT_MAX_BYTES_PER_FILE)
                    .min(MAX_MAX_BYTES_PER_FILE),
                Err(e) => return err_result(&call.id, &call.name, e),
            };
        let line_numbers = call
            .args
            .get("line_numbers")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let cwd_path = context.cwd.as_path();
        let mut output = String::new();
        let mut scratch = Vec::new();
        let mut files = Vec::new();
        let mut remaining = max_bytes_total;
        let mut total_original_bytes = 0usize;
        let mut stopped_by_budget = false;
        let mut any_file_truncated = false;

        // The SDK cancellation probe is local. Stop between files, before
        // resolving or opening the next path, and never publish partial text.
        let canceled = || err_result(&call.id, &call.name, "read_many_files canceled".into());
        let path_count = paths.len();
        for (index, requested_path) in paths.into_iter().enumerate() {
            if remaining == 0 {
                stopped_by_budget = true;
                break;
            }
            let header_prefix = if output.is_empty() { "== " } else { "\n\n== " };
            let header_suffix = " ==\n";
            let header_len = header_prefix.len() + requested_path.len() + header_suffix.len();
            if header_len > remaining {
                stopped_by_budget = true;
                break;
            }
            if host.is_cancelled()? {
                return canceled();
            }
            let content_budget = remaining - header_len;
            let absolute = match workspace_path(cwd_path, Path::new(requested_path)) {
                Ok(path) => path,
                Err(e) => return err_result(&call.id, &call.name, e),
            };
            let metadata = match std::fs::metadata(&absolute) {
                Ok(metadata) => metadata,
                Err(e) => {
                    return err_result(
                        &call.id,
                        &call.name,
                        format!("failed to inspect {}: {e}", absolute.display()),
                    );
                }
            };
            if metadata.is_dir() {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("path is a directory; use list_dir to list entries: {requested_path}"),
                );
            }

            let limit = content_budget.min(max_bytes_per_file);
            let original_bytes = metadata.len().try_into().unwrap_or(usize::MAX);
            let (returned_bytes, file_truncated) = if !line_numbers
                && path_count == 1
                && original_bytes.min(limit) >= MIN_SINGLE_RAW_BYTES
            {
                let header = [header_prefix, requested_path, header_suffix];
                let (text, truncated) =
                    match read_single_raw(&absolute, header, limit, original_bytes) {
                        Ok(read) => read,
                        Err(e) => return err_result(&call.id, &call.name, e),
                    };
                output = text;
                (output.len() - header_len, truncated)
            } else {
                let file_read =
                    match read_text_prefix(&absolute, limit, original_bytes, &mut scratch) {
                        Ok(read) => read,
                        Err(e) => return err_result(&call.id, &call.name, e),
                    };
                if line_numbers {
                    output.reserve(header_len);
                } else {
                    reserve_raw_append(
                        &mut output,
                        header_len,
                        file_read.text.len(),
                        remaining,
                        index + 1 < path_count,
                    );
                }
                output.push_str(header_prefix);
                output.push_str(requested_path);
                output.push_str(header_suffix);
                let start = output.len();
                let rendered_truncated_by_budget = if line_numbers {
                    append_line_numbers(&mut output, file_read.text, content_budget)
                } else {
                    // The raw read is already bounded by content_budget.
                    output.push_str(file_read.text);
                    false
                };
                (
                    output.len() - start,
                    file_read.truncated || rendered_truncated_by_budget,
                )
            };
            any_file_truncated |= file_truncated;
            total_original_bytes += original_bytes;
            remaining -= header_len + returned_bytes;

            files.push(json!({
                "path": requested_path,
                "original_bytes": original_bytes,
                "returned_bytes": returned_bytes,
                "truncated": file_truncated,
            }));
            if file_truncated && remaining == 0 {
                stopped_by_budget = true;
                break;
            }
        }

        if host.is_cancelled()? {
            return canceled();
        }
        drop(scratch);
        if line_numbers {
            // Incremental formatting can grow the String past the byte budget.
            output.shrink_to(max_bytes_total);
        }
        let total_returned_bytes = output.len();
        exact_batch_read_result(
            &call.id,
            &call.name,
            output,
            json!({
                "files": files,
                "file_count": files.len(),
                "max_files": MAX_FILES,
                "max_bytes_total": max_bytes_total,
                "max_bytes_per_file": max_bytes_per_file,
                "line_numbers": line_numbers,
                "total_original_bytes": total_original_bytes,
                "total_returned_bytes": total_returned_bytes,
                "truncated": stopped_by_budget || any_file_truncated,
            }),
        )
    }
}

#[derive(Debug)]
struct FileRead<'a> {
    text: &'a str,
    truncated: bool,
}

fn required_paths<'a>(args: &'a Value, tool_name: &str) -> Result<Vec<&'a str>, String> {
    let Some(value) = args.get("paths") else {
        return Err(format!("tool '{tool_name}' requires array arg 'paths'"));
    };
    let Some(paths) = value.as_array() else {
        return Err(format!("tool '{tool_name}' requires array arg 'paths'"));
    };
    if paths.is_empty() {
        return Err(format!("tool '{tool_name}' requires at least one path"));
    }
    let not_string =
        || format!("tool '{tool_name}' requires array arg 'paths' to contain only strings");
    if paths.len() > MAX_FILES {
        // Keep the type diagnostic ahead of the count error, without building
        // a second array of paths we already know cannot reach file reads.
        if paths.iter().any(|path| !path.is_string()) {
            return Err(not_string());
        }
        return Err(format!(
            "tool '{tool_name}' accepts at most {MAX_FILES} paths"
        ));
    }
    let mut result = Vec::with_capacity(paths.len());
    for path in paths {
        result.push(path.as_str().ok_or_else(not_string)?);
    }
    Ok(result)
}

fn read_text_prefix<'a>(
    path: &Path,
    limit: usize,
    original_bytes: usize,
    bytes: &'a mut Vec<u8>,
) -> Result<FileRead<'a>, String> {
    bytes.clear();
    let (at_budget_boundary, truncated) = read_raw_prefix(path, limit, original_bytes, bytes)?;
    let text = decode_read_bytes(bytes, at_budget_boundary)
        .map_err(|e| format!("failed to decode {} as UTF-8: {e}", path.display()))?;
    Ok(FileRead { text, truncated })
}

fn read_raw_prefix(
    path: &Path,
    limit: usize,
    original_bytes: usize,
    bytes: &mut Vec<u8>,
) -> Result<(bool, bool), String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let start = bytes.len();
    let read_limit = limit.saturating_add(1);
    // Metadata is a capacity hint only. A growing file must still be read
    // through the actual budget probe, while tiny files need little scratch.
    bytes.reserve_exact(original_bytes.min(read_limit));
    file.by_ref()
        .take(read_limit as u64)
        .read_to_end(bytes)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let bytes_read = bytes.len() - start;
    let at_budget_boundary = bytes_read > limit;
    let truncated = at_budget_boundary || original_bytes > bytes_read;
    if at_budget_boundary {
        bytes.truncate(start + limit);
    }
    Ok((at_budget_boundary, truncated))
}

fn read_single_raw(
    path: &Path,
    header: [&str; 3],
    limit: usize,
    original_bytes: usize,
) -> Result<(String, bool), String> {
    let header_len: usize = header.iter().map(|part| part.len()).sum();
    let mut bytes = Vec::with_capacity(header_len + original_bytes.min(limit.saturating_add(1)));
    for part in header {
        bytes.extend_from_slice(part.as_bytes());
    }
    let (at_budget_boundary, truncated) = read_raw_prefix(path, limit, original_bytes, &mut bytes)?;
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let failure = error.utf8_error();
            let mut bytes = error.into_bytes();
            let valid = if at_budget_boundary && failure.error_len().is_none() {
                // This incomplete scalar follows an already validated
                // header and text prefix. Its absolute offset is sufficient
                // to omit the budget-cut tail without validating again.
                failure.valid_up_to()
            } else {
                // Keep the body-relative diagnostic and strict observed EOF.
                header_len
                    + decode_read_bytes(&bytes[header_len..], at_budget_boundary)
                        .map_err(|e| format!("failed to decode {} as UTF-8: {e}", path.display()))?
                        .len()
            };
            bytes.truncate(valid);
            String::from_utf8(bytes).expect("UTF-8 header and checked raw body")
        }
    };
    Ok((text, truncated))
}

/// A short raw suffix needs only the header and known body length, not
/// another full output's worth of capacity. Runs of medium-sized files and
/// small or balanced batches keep geometric growth.
fn reserve_raw_append(
    output: &mut String,
    header: usize,
    body: usize,
    remaining: usize,
    more_paths: bool,
) {
    let append = header + body;
    if output.len() >= MIN_RAW_PREFIX_FOR_EXACT_APPEND
        && append <= output.len() / 4
        && (!more_paths || append <= RAW_APPEND_HEADROOM)
    {
        if append > output.capacity() - output.len() {
            let headroom = RAW_APPEND_HEADROOM * usize::from(more_paths);
            output.reserve_exact((append + headroom).min(remaining));
        }
    } else {
        output.reserve(header);
    }
}

// A numbered line replaces its consumed LF/CRLF and adds at least two
// ASCII bytes (number and tab). Full numbered output therefore cannot be
// shorter than the source. A partial UTF-8 output can lose at most three
// bytes at the last boundary. Only reserve when even that lower bound
// proves that the stock growth would exceed the whole batch budget.
fn reserve_certain_numbered_growth(output: &mut String, text_len: usize, budget: usize) {
    let capacity = output.capacity();
    let ceiling = output.len().saturating_add(budget);
    // A marginal fit does not justify retiring the allocator's ordinary
    // growth pattern. Require a meaningful difference from Vec's doubling.
    const MIN_SAVING: usize = 16 * 1024;
    if capacity < ceiling
        && capacity.saturating_mul(2).saturating_sub(ceiling) >= MIN_SAVING
        && text_len.min(budget).saturating_sub(3) > capacity - output.len()
    {
        output.reserve_exact(budget);
    }
}

/// Appends at most budget UTF-8 bytes and reports a cut in the numbered output.
fn append_line_numbers(output: &mut String, text: &str, mut remaining: usize) -> bool {
    reserve_certain_numbered_growth(output, text.len(), remaining);
    let mut number = itoa::Buffer::new();
    for (index, line) in numbered_lines(text).enumerate() {
        let separator = if index == 0 { "" } else { "\n" };
        let digits = number.format(index + 1);
        let size = separator.len() + digits.len() + 1 + line.len();
        if size <= remaining {
            output.push_str(separator);
            output.push_str(digits);
            output.push('\t');
            output.push_str(line);
            remaining -= size;
            continue;
        }

        // Preserve the old partial append, including a cut in the number,
        // delimiter or UTF-8 body. Only the final over-budget row needs it.
        for part in [separator, digits, "\t", line] {
            if part.len() > remaining {
                output.push_str(&part[..part.floor_char_boundary(remaining)]);
                return true;
            }
            output.push_str(part);
            remaining -= part.len();
        }
    }
    false
}

// A LF ends one valid UTF-8 line. CRLF removes only that preceding CR;
// a bare carriage return in the final unterminated line is content.
fn numbered_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut start = 0;
    let tail = (!text.is_empty() && !text.ends_with('\n')).then_some(text.len());
    memchr::memchr_iter(b'\n', text.as_bytes())
        .chain(tail)
        .map(move |end| {
            let line = &text[start..end];
            start = end + 1;
            if end < text.len() {
                line.strip_suffix('\r').unwrap_or(line)
            } else {
                line
            }
        })
}

#[test]
fn numbered_line_iteration_keeps_bare_cr_and_empty_tail_rules() {
    for text in ["", "\n", "\r", "\r\r\n", "a\n\n", "я\r🦀\r\n\n尾\r"] {
        assert!(numbered_lines(text).eq(text.lines()), "input {text:?}");
    }
}

#[test]
fn numbered_append_matches_utf8_prefix_at_every_budget_boundary() {
    let text = "é\r\n\nabc🦀\r\n".repeat(45) + "tail\r";
    let full = text
        .lines()
        .enumerate()
        .map(|(i, line)| format!("{}\t{line}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    for budget in 0..=full.len() + 3 {
        let mut output = "existing prefix:".to_owned();
        assert_eq!(
            append_line_numbers(&mut output, &text, budget),
            budget < full.len()
        );
        assert_eq!(
            output,
            format!(
                "existing prefix:{}",
                &full[..full.floor_char_boundary(budget.min(full.len()))]
            ),
        );
    }
}

#[test]
fn proven_numbered_growth_uses_the_batch_limit_instead_of_doubling() {
    let text = "я文🦀\r\n".repeat(8_192) + &"x".repeat(96_000);
    let expected = text
        .lines()
        .enumerate()
        .map(|(i, line)| format!("{}\t{line}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    for (prefix, total) in [(49_152, 65_537), (90_000, 122_880), (131_072, 204_800)] {
        for adjustment in 0..=3 {
            let total = total + adjustment;
            let mut out = "a".repeat(prefix);
            let remaining = total - prefix;
            let actual_cut = append_line_numbers(&mut out, &text, remaining);
            assert_eq!(actual_cut, expected.len() > remaining);
            assert_eq!(
                &out[prefix..],
                &expected[..expected.floor_char_boundary(remaining.min(expected.len()))]
            );
            assert_eq!(out.capacity(), total);
        }
    }
    // A potentially incomplete scalar at the cutoff is not proof of growth.
    let mut uncertain = String::with_capacity(96_009);
    uncertain.push_str(&"a".repeat(96_000));
    let capacity = uncertain.capacity();
    assert!(capacity - uncertain.len() >= 9);
    reserve_certain_numbered_growth(&mut uncertain, 100_000, 12);
    assert_eq!(uncertain.capacity(), capacity);
    reserve_certain_numbered_growth(&mut uncertain, 5, 20_000);
    assert_eq!(uncertain.capacity(), capacity);

    let mut marginal = "a".repeat(65_536);
    reserve_certain_numbered_growth(&mut marginal, 45_000, 63_391);
    assert_eq!(marginal.capacity(), 65_536);
}

#[test]
fn short_raw_append_does_not_double_an_existing_large_output() {
    for (remaining, more_paths, expected_slack) in [
        (102400, false, 0),
        (102400, true, RAW_APPEND_HEADROOM),
        (128, true, 96),
    ] {
        let rendered = "я".repeat(50_000);
        let mut output = rendered.into_boxed_str().into_string();
        reserve_raw_append(&mut output, 24, 8, remaining, more_paths);
        let expected = output.len() + 32 + expected_slack;
        assert_eq!(output.capacity(), expected);
        assert!(output.capacity() <= output.len() + remaining);
        assert_eq!(output, "я".repeat(50_000));
    }
}

#[test]
fn raw_runs_with_medium_followups_keep_geometric_growth() {
    let mut control = "я".repeat(50_000).into_boxed_str().into_string();
    let mut actual = control.clone();
    control.reserve(24);
    reserve_raw_append(&mut actual, 24, RAW_APPEND_HEADROOM, 102400, true);
    assert_eq!(actual.capacity(), control.capacity());
}

#[cfg(test)]
mod utf8_tests;

#[test]
fn per_file_help_distinguishes_source_bytes_from_numbered_output() {
    let text = "ёж";
    let mut output = String::new();
    assert!(!append_line_numbers(&mut output, text, 64));
    assert!(output.len() > text.len());

    let spec: serde_json::Value = serde_json::from_str(&ReadManyFilesTool.spec_json()).unwrap();
    assert_eq!(
        spec["input_schema"]["properties"]["max_bytes_per_file"]["description"],
        format!(
            "Per-file source-text byte budget before adding line numbers. Defaults to {DEFAULT_MAX_BYTES_PER_FILE} and is capped at {MAX_MAX_BYTES_PER_FILE}. Line-number prefixes count toward the total output budget."
        )
    );
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use proteus_contracts::{
        contracts::ExecutionAttribution,
        domain::new_execution_id,
        process_module::{ToolModuleHost, ToolModuleInvocationContext},
    };
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    struct Host {
        checks: AtomicUsize,
        stop_at: usize,
    }

    impl ToolModuleHost for Host {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(self.checks.fetch_add(1, Relaxed) + 1 >= self.stop_at)
        }
    }

    #[test]
    fn read_many_stop_discards_partial_or_finished_results() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "first\n").unwrap();
        std::fs::write(dir.path().join("summary.txt"), "second\n").unwrap();
        let context = ToolModuleInvocationContext {
            cwd: dir.path().to_path_buf(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: json!({}),
            skills: Default::default(),
        };
        let call = json!({
            "id": "read-pair",
            "name": "read_many_files",
            "args": { "paths": ["notes.txt", "summary.txt"], "line_numbers": true }
        });
        let run = |stop_at| {
            let mut host = Host {
                checks: AtomicUsize::new(0),
                stop_at,
            };
            let result = ReadManyFilesTool
                .invoke_json(
                    call.to_string(),
                    serde_json::to_string(&context).unwrap(),
                    &mut host,
                )
                .unwrap();
            (
                serde_json::from_str::<Value>(&result).unwrap(),
                host.checks.load(Relaxed),
            )
        };
        // Stop before opening the first file, between two ordinary files,
        // and after the last file but before reply serialization.
        for stop_at in 1..=3 {
            let (result, checks) = run(stop_at);
            assert_eq!(result["ok"], false, "Stop before checkpoint {stop_at}");
            assert_eq!(checks, stop_at);
            assert_eq!(result["call_id"], "read-pair");
            assert_eq!(result["output"], "");
            assert_eq!(result["error"], "read_many_files canceled");
        }
        let (result, _) = run(usize::MAX);
        assert_eq!(result["ok"], true);
        assert_eq!(
            result["output"],
            "== notes.txt ==\n1\tfirst\n\n== summary.txt ==\n1\tsecond"
        );
        assert_eq!(result["metadata"]["file_count"], 2);
    }
    #[test]
    fn large_batch_wire_matches_sdk_and_keeps_reply_capacity_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let source = "const value = \"запись 🦀\";\n".repeat(1_600);
        for path in ["first.rs", "second.rs"] {
            std::fs::write(dir.path().join(path), &source).unwrap();
        }
        let context = ToolModuleInvocationContext {
            cwd: dir.path().to_path_buf(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: json!({}),
            skills: Default::default(),
        };
        let mut host = Host {
            checks: AtomicUsize::new(0),
            stop_at: usize::MAX,
        };
        let wire = ReadManyFilesTool.invoke_json(
            json!({
                "id":"batch",
                "name":"read_many_files",
                "args":{"paths":["first.rs","second.rs"],"max_bytes_per_file":102400,"max_bytes_total":204800}
            }).to_string(),
            serde_json::to_string(&context).unwrap(),
            &mut host,
        ).unwrap();
        let decoded: proteus_contracts::domain::ToolResult = serde_json::from_str(&wire).unwrap();
        assert!(decoded.output.len() >= 96 * 1024);
        assert_eq!(
            decoded.output,
            format!("== first.rs ==\n{source}\n\n== second.rs ==\n{source}")
        );
        let expected = proteus_contracts::tool_support::ok_result(
            "batch",
            "read_many_files",
            decoded.output,
            decoded.metadata,
        )
        .unwrap();
        assert_eq!(wire, expected);
        assert_eq!(wire.capacity(), wire.len());
    }

    #[test]
    fn direct_raw_read_preserves_metadata_at_a_split_utf8_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = "a".repeat(MIN_SINGLE_RAW_BYTES - 1);
        let source = format!("{prefix}🦀tail");
        std::fs::write(dir.path().join("тест"), &source).unwrap();
        let context = ToolModuleInvocationContext {
            cwd: dir.path().to_path_buf(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: json!({}),
            skills: Default::default(),
        };
        let call = json!({
            "id": "read-single",
            "name": "read_many_files",
            "args": {
                "paths": ["тест"],
                "max_bytes_per_file": MIN_SINGLE_RAW_BYTES,
                "max_bytes_total": 102400,
            }
        });
        let mut host = Host {
            checks: AtomicUsize::new(0),
            stop_at: usize::MAX,
        };
        let result = ReadManyFilesTool
            .invoke_json(
                call.to_string(),
                serde_json::to_string(&context).unwrap(),
                &mut host,
            )
            .unwrap();
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["output"], format!("== тест ==\n{prefix}"));
        let metadata = &result["metadata"];
        assert_eq!(metadata["total_original_bytes"], source.len());
        assert_eq!(metadata["files"][0]["original_bytes"], source.len());
        assert_eq!(metadata["files"][0]["returned_bytes"], prefix.len());
        assert_eq!(metadata["files"][0]["truncated"], true);
    }

    #[test]
    fn short_append_after_large_raw_file_keeps_output_and_stop_contract() {
        let dir = tempfile::tempdir().unwrap();
        let source = "быстрый UTF-8 🙂\r\n".repeat(2500);
        std::fs::write(dir.path().join("история.rs"), &source).unwrap();
        std::fs::write(dir.path().join("notes"), "tail").unwrap();
        let context = ToolModuleInvocationContext {
            cwd: dir.path().to_path_buf(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: json!({}),
            skills: Default::default(),
        };
        let call = json!({
            "id": "read-pair",
            "name": "read_many_files",
            "args": {
                "paths": ["история.rs", "notes"],
                "max_bytes_per_file": 102400,
                "max_bytes_total": 102400,
            }
        });
        let invoke = |stop_at| {
            let mut host = Host {
                checks: AtomicUsize::new(0),
                stop_at,
            };
            let result = ReadManyFilesTool
                .invoke_json(
                    call.to_string(),
                    serde_json::to_string(&context).unwrap(),
                    &mut host,
                )
                .unwrap();
            assert_eq!(host.checks.load(Relaxed), stop_at.min(3));
            serde_json::from_str::<Value>(&result).unwrap()
        };
        let result = invoke(usize::MAX);
        assert_eq!(
            result["output"],
            format!("== история.rs ==\n{source}\n\n== notes ==\ntail")
        );
        assert_eq!(
            result["metadata"]["files"][0]["returned_bytes"],
            source.len()
        );
        assert_eq!(result["metadata"]["total_original_bytes"], source.len() + 4);
        assert_eq!(result["metadata"]["truncated"], false);
        for point in 1..=3 {
            let result = invoke(point);
            assert_eq!(result["ok"], false);
            assert_eq!(result["output"], "");
            assert_eq!(result["error"], "read_many_files canceled");
        }
    }
}

#[test]
fn oversized_batch_rejects_before_staging_paths_with_the_same_type_error_priority() {
    let mut args = json!({ "paths": vec!["notes.txt"; 100_000] });
    let oversize = required_paths(&args, "read_many_files");
    let staged = oversize.as_ref().map_or(0, Vec::capacity);
    eprintln!("staged path slots for rejected batch: {staged}");
    assert_eq!(staged, 0);
    assert_eq!(
        oversize.unwrap_err(),
        "tool 'read_many_files' accepts at most 20 paths"
    );

    args["paths"][95_000] = json!({"path": "not a string"});
    assert_eq!(
        required_paths(&args, "read_many_files").unwrap_err(),
        "tool 'read_many_files' requires array arg 'paths' to contain only strings",
    );
    let valid = json!({"paths": vec!["notes.txt"; MAX_FILES]});
    assert_eq!(
        required_paths(&valid, "read_many_files").unwrap(),
        vec!["notes.txt"; MAX_FILES]
    );
}
