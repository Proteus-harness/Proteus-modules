//! `list_dir` tool: показывает содержимое директории внутри workspace.

use std::{collections::BinaryHeap, fmt::Write as _, io, path::Path};

use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::{Value, json};

use crate::util::{err_result, ok_result, parse_invocation, workspace_path};

const MAX_ENTRIES: usize = 4096;
const CANCEL_CHECK_INTERVAL: usize = 128;
const MAX_JSON_OUTPUT_BYTES: usize = 1024 * 1024;
const TRUNCATION: &str =
    "[Directory listing truncated. Use find_files with a narrower pattern or list a subdirectory.]";

type Row = (&'static str, String);

#[cfg(test)]
thread_local! {
    static RENDER_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENTRY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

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
        host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        let (call, context) = parse_invocation(call_json, context_json)?;
        let canceled = || err_result(&call.id, &call.name, "list_dir canceled".to_owned());
        if host.is_cancelled()? {
            return canceled();
        }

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

        let mut entries = match std::fs::read_dir(&target_path) {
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
        loop {
            // Even a capped listing enumerates every entry for the sorted
            // prefix and total count. Stop before requesting the next batch.
            if count != 0 && count % CANCEL_CHECK_INTERVAL == 0 && host.is_cancelled()? {
                return canceled();
            }
            let Some(entry) = entries.next() else {
                break;
            };
            #[cfg(test)]
            ENTRY_VISITS.with(|count| count.set(count.get() + 1));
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
            let kind = match entry.file_type() {
                Ok(ft) if ft.is_dir() => "dir",
                Ok(ft) if ft.is_symlink() => "symlink",
                Ok(_) => "file",
                Err(_) => "unknown",
            };
            count += 1;
            retain_directory_row(&mut rows, &mut largest_first, kind, || {
                entry
                    .file_name()
                    .into_string()
                    .unwrap_or_else(|name| name.to_string_lossy().into_owned())
            });
        }
        if host.is_cancelled()? {
            return canceled();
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
        let Some((output, returned, encoded_bytes)) =
            render_listing(rows, count, || host.is_cancelled())?
        else {
            return canceled();
        };
        if host.is_cancelled()? {
            return canceled();
        }
        let mut result_metadata = json!({
            "path": target_path.display().to_string(),
            "entry_count": count,
        });
        if returned < count {
            result_metadata["returned_entries"] = json!(returned);
            result_metadata["truncated"] = json!(true);
        }
        encode_listing(&call.id, &call.name, output, encoded_bytes, result_metadata)
    }
}

fn retain_directory_row(
    rows: &mut Vec<Row>,
    largest_first: &mut Option<BinaryHeap<Row>>,
    kind: &'static str,
    name: impl FnOnce() -> String,
) {
    // Most directories keep the original vector/sort path. After
    // hitting the cap, retain exactly the first rows in that ordering.
    if rows.len() == MAX_ENTRIES {
        *largest_first = Some(BinaryHeap::from(std::mem::take(rows)));
    }
    if let Some(heap) = largest_first {
        let mut largest = heap.peek_mut().expect("nonempty capped directory listing");
        // The kind is the primary sort key. A later kind cannot win no
        // matter what its filename is; do not copy that filename.
        if kind > largest.0 {
            return;
        }
        let row = (kind, name());
        if row < *largest {
            *largest = row;
        }
    } else {
        rows.push((kind, name()));
    }
}

#[test]
fn capped_directory_never_stages_names_ordered_after_every_retained_row() {
    let mut rows = Vec::new();
    let mut heap = None;
    for i in 0..MAX_ENTRIES {
        retain_directory_row(&mut rows, &mut heap, "dir", || format!("retained-{i:04}"));
    }
    let mut skipped_name_copies = 0;
    for i in 0..20_000 {
        let kind = match i % 3 {
            0 => "file",
            1 => "symlink",
            _ => "unknown",
        };
        retain_directory_row(&mut rows, &mut heap, kind, || {
            skipped_name_copies += 1;
            format!("later-{i:04}")
        });
    }
    // A better name of the same kind must still displace the previous tail.
    retain_directory_row(&mut rows, &mut heap, "dir", || "earlier".to_owned());
    let rendered = heap.unwrap().into_sorted_vec();
    assert_eq!(rendered.len(), MAX_ENTRIES);
    assert_eq!(rendered.first().unwrap().1, "earlier");
    assert_eq!(rendered.last().unwrap().1, "retained-4094");
    assert!(rendered.iter().all(|row| row.0 == "dir"));
    eprintln!("constructed discarded directory names: {skipped_name_copies}");
    assert_eq!(skipped_name_copies, 0);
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

fn render_listing(
    mut rows: Vec<Row>,
    entry_count: usize,
    mut is_cancelled: impl FnMut() -> Result<bool, ProcessModuleError>,
) -> Result<Option<(String, usize, usize)>, ProcessModuleError> {
    let note = json_body_bytes(TRUNCATION);
    let mut encoded = 2; // JSON string quotes
    let mut raw = 0;
    let mut prefix = (0, 0, 2);
    let mut with_note = (0, 0, 2 + note);
    for (index, (kind, name)) in rows.iter().enumerate() {
        // Escape-heavy names can require scanning nearly the whole output
        // budget. Do not wait for render completion to observe Stop.
        if index != 0 && index % CANCEL_CHECK_INTERVAL == 0 && is_cancelled()? {
            return Ok(None);
        }
        #[cfg(test)]
        RENDER_VISITS.with(|count| count.set(count.get() + 1));
        let new_line = usize::from(index != 0);
        // Tab and LF are two bytes each in a JSON string.
        encoded += kind.len() + 2 + json_body_bytes(name) + 2 * new_line;
        if encoded > MAX_JSON_OUTPUT_BYTES {
            break;
        }
        raw += kind.len() + 1 + name.len() + new_line;
        prefix = (index + 1, raw, encoded);
        let annotated = encoded + 2 + note;
        if annotated <= MAX_JSON_OUTPUT_BYTES {
            with_note = (index + 1, raw, annotated);
        }
    }
    let truncated = prefix.0 < entry_count;
    let (returned, bytes, encoded_bytes) = if truncated { with_note } else { prefix };
    // Do not retain the omitted filenames alongside the rendered prefix.
    rows.truncate(returned);
    let mut output = String::with_capacity(
        bytes
            + if truncated {
                TRUNCATION.len() + usize::from(returned != 0)
            } else {
                0
            },
    );
    for (index, (kind, name)) in rows.into_iter().enumerate() {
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
    Ok(Some((output, returned, encoded_bytes)))
}

fn encode_listing(
    call_id: &str,
    tool: &str,
    output: String,
    encoded_bytes: usize,
    metadata: Value,
) -> Result<String, ProcessModuleError> {
    if encoded_bytes < 64 * 1024 {
        return ok_result(call_id, tool, output, metadata);
    }
    // Keep the SDK's exact field order and metadata. The escaped output size
    // above already includes its quotes; charge that instead of repeatedly
    // growing a complete reply while the large listing is still live.
    const SLOT: &str = "\"output\":\"\"";
    let shell = ok_result(call_id, tool, String::new(), metadata.clone())?;
    let mut slots = shell.match_indices(SLOT);
    let (Some((key, _)), None) = (slots.next(), slots.next()) else {
        return ok_result(call_id, tool, output, metadata);
    };
    // Listing metadata is flat, so the literal is the outer field. Quotes
    // inside the call ID, tool name and path are escaped by the SDK.
    let quote = key + SLOT.len() - 2;
    let mut reply = String::with_capacity(shell.len() - 2 + encoded_bytes);
    reply.push_str(&shell[..quote]);
    write!(&mut reply, "{}", Value::String(output)).expect("JSON output to a String");
    reply.push_str(&shell[quote + 2..]);
    debug_assert_eq!(reply.len(), shell.len() - 2 + encoded_bytes);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_dir_stop_discards_a_wide_directory_before_scanning_all_entries() {
        use proteus_contracts::{
            contracts::ExecutionAttribution,
            domain::new_execution_id,
            process_module::{ToolModuleHost, ToolModuleInvocationContext},
        };
        use std::{
            cell::Cell,
            sync::atomic::{AtomicUsize, Ordering::Relaxed},
        };

        struct Probe(AtomicUsize, usize);
        impl ToolModuleHost for Probe {
            fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
                Ok(self.0.fetch_add(1, Relaxed) + 1 >= self.1)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let count = 513;
        for index in (0..count).rev() {
            std::fs::write(dir.path().join(format!("notes-{index:03}.txt")), "").unwrap();
        }
        let call = json!({"id": "list", "name": "list_dir", "args": {"path": "."}});
        let context = ToolModuleInvocationContext {
            cwd: dir.path().to_path_buf(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: json!({}),
            skills: Default::default(),
        };
        let run = |stop_at| {
            RENDER_VISITS.with(|count| count.set(0));
            ENTRY_VISITS.with(|count| count.set(0));
            let mut host = Probe(AtomicUsize::new(0), stop_at);
            let result = ListDirTool
                .invoke_json(
                    call.to_string(),
                    serde_json::to_string(&context).unwrap(),
                    &mut host,
                )
                .unwrap();
            (
                serde_json::from_str::<Value>(&result).unwrap(),
                ENTRY_VISITS.with(Cell::get),
            )
        };
        let (stopped, visits) = run(2);
        println!("enumerated {visits} of {count} entries after Stop");
        assert_eq!(stopped["ok"], false);
        assert_eq!(visits, 128);
        assert!(
            stopped["error"]
                .as_str()
                .unwrap()
                .contains("list_dir canceled")
        );
        assert!(!stopped["output"].as_str().unwrap().contains("notes-"));

        let (early, visits) = run(1);
        assert_eq!(early["ok"], false);
        assert_eq!(visits, 0);
        let (during_render, visits) = run(7);
        assert_eq!(during_render["ok"], false);
        assert_eq!(visits, count);
        let render_visits = RENDER_VISITS.with(Cell::get);
        println!("encoded {render_visits} of {count} row lengths after Stop");
        assert_eq!(render_visits, 128);
        assert_eq!(during_render["output"], "");

        let (late, visits) = run(6);
        assert_eq!(late["ok"], false);
        assert_eq!(visits, count);
        let (ordinary, visits) = run(usize::MAX);
        assert_eq!(ordinary["ok"], true);
        assert_eq!(visits, count);
        assert_eq!(ordinary["metadata"]["entry_count"], count);
        assert_eq!(
            ordinary["output"].as_str().unwrap().lines().next(),
            Some("file\tnotes-000.txt")
        );
        assert_eq!(
            ordinary["output"].as_str().unwrap().lines().last(),
            Some("file\tnotes-512.txt")
        );
    }

    #[test]
    fn listing_budget_accounts_for_each_json_escape() {
        // Exercise encoding without requiring special names on the host filesystem.
        let rows: Vec<Row> = (0..MAX_ENTRIES)
            .map(|n| ("file", format!("{n:04}: {}", "\"🦀".repeat(44))))
            .collect();
        let expected = rows.clone();
        let (output, returned, encoded_bytes) = render_listing(rows, MAX_ENTRIES, || Ok(false))
            .unwrap()
            .unwrap();
        assert!(returned > 0 && returned < MAX_ENTRIES);
        let encoded = serde_json::to_string(&output).unwrap();
        assert_eq!(encoded.len(), encoded_bytes);
        assert!(encoded.len() <= MAX_JSON_OUTPUT_BYTES);
        assert!(MAX_JSON_OUTPUT_BYTES - encoded.len() < 400);
        let mut output_lines = output.lines();
        for (_, name) in expected.iter().take(returned) {
            assert_eq!(output_lines.next().unwrap(), format!("file\t{name}"));
        }
        assert_eq!(output_lines.next(), Some(TRUNCATION));
        assert_eq!(output_lines.next(), None);
    }

    #[test]
    fn encoded_listing_matches_sdk_for_escaped_and_empty_names() {
        for (rows, count) in [
            (vec![], 0),
            (vec![], 1),
            (vec![("file", "\"\\\t\r\né蟹".repeat(64))], 1),
            (
                (0..MAX_ENTRIES)
                    .map(|n| ("file", format!("{n:04} {}", "\"\\\t\ré蟹".repeat(20))))
                    .collect(),
                MAX_ENTRIES + 1,
            ),
        ] {
            let (output, returned, encoded_bytes) =
                render_listing(rows, count, || Ok(false)).unwrap().unwrap();
            assert_eq!(serde_json::to_vec(&output).unwrap().len(), encoded_bytes);
            let id = "\\\"output\\\":\\\"\\\"";
            let tool = "list_dir";
            let metadata = json!({"entry_count": count, "returned_entries": returned, "path": "é蟹\"output\":\"\""});
            let expected = ok_result(id, tool, output.clone(), metadata.clone()).unwrap();
            let actual = encode_listing(id, tool, output, encoded_bytes, metadata).unwrap();
            assert!(actual == expected);
            if encoded_bytes >= 64 * 1024 {
                assert_eq!(actual.capacity(), actual.len());
            }
        }
    }
}
