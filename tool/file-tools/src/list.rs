//! `list_dir` tool: показывает содержимое директории внутри workspace.

use std::{collections::BinaryHeap, io, path::Path};

use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::{Value, json};

use crate::util::{err_result, ok_result, parse_invocation, workspace_path};

const MAX_ENTRIES: usize = 4096;
const MAX_JSON_OUTPUT_BYTES: usize = 1024 * 1024;
const TRUNCATION: &str =
    "[Directory listing truncated. Use find_files with a narrower pattern or list a subdirectory.]";

type Row = (&'static str, String);

pub struct ListDirTool;

impl ToolModule for ListDirTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "list_dir",
            "description": "List sorted entries (files and subdirectories) inside a workspace directory. Large listings return a prefix, up to 4096 entries and 1 MiB of JSON-encoded output, with the total entry count.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path relative to workspace. Defaults to workspace root."
                    }
                },
                "required": []
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "ReadOnly",
            "supports_parallel_tool_calls": true,
            "timeout_ms": 60000,
            "metadata": {
                "hot": true,
                "category": "filesystem",
                "tags": ["filesystem", "directory", "list", "files"],
                "aliases": ["ls", "list directory", "show folder"]
            }
        });
        String::from(spec.to_string())
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        _host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        let (call, context) = parse_invocation(call_json, context_json)?;

        let path_str = call.args.get("path").and_then(Value::as_str).unwrap_or(".");
        let cwd_path = context.cwd.as_path();
        let target_path = match workspace_path(cwd_path, Path::new(path_str)) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };

        let metadata = match std::fs::metadata(&target_path) {
            Ok(m) => m,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to inspect {}: {e}", target_path.display()),
                );
            }
        };
        if !metadata.is_dir() {
            return err_result(
                &call.id,
                &call.name,
                format!("path is not a directory: {}", target_path.display()),
            );
        }

        let entries = match std::fs::read_dir(&target_path) {
            Ok(e) => e,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to read directory {}: {e}", target_path.display()),
                );
            }
        };

        let mut rows = Vec::new();
        let mut largest_first = None::<BinaryHeap<Row>>;
        let mut count = 0usize;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    return err_result(
                        &call.id,
                        &call.name,
                        format!(
                            "failed to enumerate directory {}: {error}",
                            target_path.display()
                        ),
                    );
                }
            };
            let name = entry
                .file_name()
                .into_string()
                .unwrap_or_else(|name| name.to_string_lossy().into_owned());
            let kind = match entry.file_type() {
                Ok(ft) if ft.is_dir() => "dir",
                Ok(ft) if ft.is_symlink() => "symlink",
                Ok(_) => "file",
                Err(_) => "unknown",
            };
            let row = (kind, name);
            count += 1;
            // Most directories keep the original vector/sort path. After
            // hitting the cap, retain exactly the first rows in that ordering.
            if rows.len() == MAX_ENTRIES {
                largest_first = Some(BinaryHeap::from(std::mem::take(&mut rows)));
            }
            if let Some(heap) = &mut largest_first {
                let mut largest = heap.peek_mut().expect("nonempty capped directory listing");
                if row < *largest {
                    *largest = row;
                }
            } else {
                rows.push(row);
            }
        }
        // Kinds are distinct fixed tokens, so (kind, name) has the same
        // ordering as the formatted rows. Equal rows have identical text.
        let rows = match largest_first {
            Some(heap) => heap.into_sorted_vec(),
            None => {
                rows.sort_unstable();
                rows
            }
        };
        let (output, returned) = render_listing(rows, count);
        let mut result_metadata = json!({
            "path": target_path.display().to_string(),
            "entry_count": count,
        });
        if returned < count {
            result_metadata["returned_entries"] = json!(returned);
            result_metadata["truncated"] = json!(true);
        }
        ok_result(&call.id, &call.name, output, result_metadata)
    }
}

/// Count serde_json's actual string escapes without allocating a second copy
/// of the listing. The byte budget applies to the encoded output field.
fn json_body_bytes(text: &str) -> usize {
    #[derive(Default)]
    struct Counter(usize);

    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut count = Counter::default();
    serde_json::to_writer(&mut count, text).expect("counting JSON bytes is infallible");
    count.0 - 2
}

fn render_listing(rows: Vec<Row>, entry_count: usize) -> (String, usize) {
    let note = json_body_bytes(TRUNCATION);
    let mut encoded = 2; // JSON string quotes
    let mut raw = 0;
    let mut prefix = (0, 0);
    let mut with_note = (0, 0);
    for (index, (kind, name)) in rows.iter().enumerate() {
        let new_line = usize::from(index != 0);
        // Tab and LF are two bytes each in a JSON string.
        encoded += kind.len() + 2 + json_body_bytes(name) + 2 * new_line;
        if encoded > MAX_JSON_OUTPUT_BYTES {
            break;
        }
        raw += kind.len() + 1 + name.len() + new_line;
        prefix = (index + 1, raw);
        if encoded + 2 + note <= MAX_JSON_OUTPUT_BYTES {
            with_note = prefix;
        }
    }
    let truncated = prefix.0 < entry_count;
    let (returned, bytes) = if truncated { with_note } else { prefix };
    let mut output = String::with_capacity(
        bytes
            + if truncated {
                TRUNCATION.len() + usize::from(returned != 0)
            } else {
                0
            },
    );
    for (index, (kind, name)) in rows.into_iter().take(returned).enumerate() {
        if index != 0 {
            output.push('\n');
        }
        output.push_str(kind);
        output.push('\t');
        output.push_str(&name);
    }
    if truncated {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(TRUNCATION);
    }
    (output, returned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_budget_accounts_for_each_json_escape() {
        // Exercise encoding without requiring special names on the host filesystem.
        let rows: Vec<Row> = (0..MAX_ENTRIES)
            .map(|n| ("file", format!("{n:04}: {}", "\"🦀".repeat(44))))
            .collect();
        let expected = rows.clone();
        let (output, returned) = render_listing(rows, MAX_ENTRIES);
        assert!(returned > 0 && returned < MAX_ENTRIES);
        let encoded = serde_json::to_string(&output).unwrap();
        assert!(encoded.len() <= MAX_JSON_OUTPUT_BYTES);
        assert!(MAX_JSON_OUTPUT_BYTES - encoded.len() < 400);
        let mut output_lines = output.lines();
        for (_, name) in expected.iter().take(returned) {
            assert_eq!(output_lines.next().unwrap(), format!("file\t{name}"));
        }
        assert_eq!(output_lines.next(), Some(TRUNCATION));
        assert_eq!(output_lines.next(), None);
    }
}
