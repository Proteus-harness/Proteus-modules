//! `read_file` tool: чтение файла целиком или по диапазону строк.

use std::{
    fmt::Write as _,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::json;

use crate::read_text::decode_read_bytes;
use crate::util::{
    err_result, ok_result, optional_positive_usize, parse_invocation, required_string,
    workspace_path,
};

pub(crate) const MAX_READ_FILE_BYTES: u64 = 2 * 1024 * 1024;
// Range selection may skip a prefix, but it cannot scan an unbounded log.
const MAX_RANGE_SCAN_BYTES: u64 = 16 * 1024 * 1024;

pub struct ReadFileTool;

impl ToolModule for ReadFileTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "read_file",
            "description": "Read a UTF-8 file inside the current workspace, optionally by line range. Unnumbered ranges preserve separators between returned lines but omit the last selected line ending; numbered output uses LF separators. Output and each line are limited to 2 MiB; ranged reads scan at most 16 MiB. Truncated ranges report total_lines as unknown.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based first line to read. Defaults to 1."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum number of lines to return."
                    },
                    "line_numbers": {
                        "type": "boolean",
                        "description": "Prefix each returned line with its 1-based line number."
                    }
                },
                "required": ["path"]
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "ReadOnly",
            "supports_parallel_tool_calls": true,
            "timeout_ms": 60000,
            "metadata": {
                "hot": true,
                "category": "filesystem",
                "tags": ["filesystem", "read", "file", "code"],
                "aliases": ["cat", "open file", "inspect file", "view source"]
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
        let canceled = || err_result(&call.id, &call.name, "read_file canceled".to_owned());
        if host.is_cancelled()? {
            return canceled();
        }

        let path_str = match required_string(&call.args, "path", &call.name) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let cwd_path = context.cwd.as_path();
        let path = match workspace_path(cwd_path, Path::new(path_str)) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };

        let metadata_res = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to inspect {}: {e}", path.display()),
                );
            }
        };
        if metadata_res.is_dir() {
            return err_result(
                &call.id,
                &call.name,
                format!(
                    "path is a directory; use list_dir to list entries: {}",
                    path.display()
                ),
            );
        }

        let options = match ReadOptions::from_args(&call.args, &call.name) {
            Ok(o) => o,
            Err(e) => return err_result(&call.id, &call.name, e),
        };

        let (output, metadata) = if options.is_default() {
            if metadata_res.len() > MAX_READ_FILE_BYTES {
                return err_result(
                    &call.id,
                    &call.name,
                    format!(
                        "file is too large to read fully ({} bytes > {} bytes); use start_line and limit",
                        metadata_res.len(),
                        MAX_READ_FILE_BYTES
                    ),
                );
            }
            let content =
                match read_full_cancellable(&path, metadata_res.len(), || host.is_cancelled()) {
                    Ok(c) => c,
                    Err(e) => {
                        return err_result(
                            &call.id,
                            &call.name,
                            format!("failed to read {}: {e}", path.display()),
                        );
                    }
                };
            let total_lines = content.lines().count();
            (
                content,
                json!({
                    "path": path.display().to_string(),
                    "total_lines": total_lines,
                    "returned_lines": total_lines,
                    "truncated": false,
                }),
            )
        } else {
            match render_read_output_streaming_cancellable(&path, options, || host.is_cancelled()) {
                Ok(rendered) => rendered,
                Err(error) => return err_result(&call.id, &call.name, error),
            }
        };
        if host.is_cancelled()? {
            return canceled();
        }
        ok_result(&call.id, &call.name, output, metadata)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ReadOptions {
    start_line: Option<usize>,
    limit: Option<usize>,
    line_numbers: bool,
}

impl ReadOptions {
    fn from_args(args: &serde_json::Value, tool_name: &str) -> Result<Self, String> {
        Ok(Self {
            start_line: optional_positive_usize(args, "start_line", tool_name)?,
            limit: optional_positive_usize(args, "limit", tool_name)?,
            line_numbers: args
                .get("line_numbers")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        })
    }

    fn is_default(self) -> bool {
        self.start_line.is_none() && self.limit.is_none() && !self.line_numbers
    }
}

struct FullReadCheck<F> {
    file: File,
    remaining: usize,
    is_cancelled: F,
}

const FULL_CANCEL_INTERVAL: usize = 64 * 1024;

impl<F: FnMut() -> Result<bool, ProcessModuleError>> Read for FullReadCheck<F> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        // Bound physical reads even though whole-file mode bypasses BufReader.
        // Cancellation is not Interrupted: read_to_end would otherwise retry it.
        if self.remaining == 0 {
            if (self.is_cancelled)().map_err(std::io::Error::other)? {
                return Err(std::io::Error::other("read_file canceled"));
            }
            self.remaining = FULL_CANCEL_INTERVAL;
        }
        let allowed = output.len().min(self.remaining);
        let bytes = self.file.read(&mut output[..allowed])?;
        self.remaining -= bytes;
        #[cfg(test)]
        FULL_READ_BYTES.with(|count| count.set(count.get() + bytes));
        Ok(bytes)
    }
}

#[cfg(test)]
fn read_full(path: &Path, size_hint: u64) -> Result<String, String> {
    read_full_cancellable(path, size_hint, || Ok(false))
}

fn read_full_cancellable(
    path: &Path,
    size_hint: u64,
    mut is_cancelled: impl FnMut() -> Result<bool, ProcessModuleError>,
) -> Result<String, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut checked = FullReadCheck {
        file,
        remaining: FULL_CANCEL_INTERVAL,
        is_cancelled: &mut is_cancelled,
    }
    .take(MAX_READ_FILE_BYTES + 1);
    // Reserve the overflow probe alongside an accurate stat hint so a file
    // exactly at the limit does not double its allocation to check EOF.
    let mut bytes = Vec::with_capacity(size_hint.min(MAX_READ_FILE_BYTES) as usize + 1);
    checked.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_READ_FILE_BYTES {
        return Err("file grew beyond the 2 MiB read budget; use start_line and limit".into());
    }
    if is_cancelled().map_err(|e| e.to_string())? {
        return Err("read_file canceled".into());
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

#[test]
fn stop_during_whole_file_read_does_not_finish_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.txt");
    let expected = "я".repeat(MAX_READ_FILE_BYTES as usize / 2);
    std::fs::write(&path, &expected).unwrap();
    FULL_READ_BYTES.with(|count| count.set(0));
    let error = read_full_cancellable(&path, MAX_READ_FILE_BYTES, || Ok(true)).unwrap_err();
    let bytes = FULL_READ_BYTES.with(std::cell::Cell::get);
    eprintln!("whole file bytes read before Stop: {bytes}");
    assert_eq!(error, "read_file canceled");
    assert_eq!(bytes, 64 * 1024);
    let output = read_full(&path, MAX_READ_FILE_BYTES).unwrap();
    assert_eq!(output, expected);
    assert!(output.capacity() <= MAX_READ_FILE_BYTES as usize + 1);

    std::fs::write(&path, format!("{expected}!")).unwrap();
    assert!(
        read_full(&path, MAX_READ_FILE_BYTES)
            .unwrap_err()
            .contains("grew beyond")
    );
}

#[cfg(test)]
fn render_read_output_streaming(
    path: &Path,
    options: ReadOptions,
) -> Result<(String, serde_json::Value), String> {
    render_read_output_streaming_cancellable(path, options, || Ok(false))
}

const RANGE_CANCEL_INTERVAL: usize = 64 * 1024;

fn render_read_output_streaming_cancellable(
    path: &Path,
    options: ReadOptions,
    is_cancelled: impl FnMut() -> Result<bool, ProcessModuleError>,
) -> Result<(String, serde_json::Value), String> {
    let file = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;

    struct CheckedReader<F> {
        file: File,
        remaining: usize,
        is_cancelled: F,
    }
    impl<F: FnMut() -> Result<bool, ProcessModuleError>> Read for CheckedReader<F> {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                if (self.is_cancelled)().map_err(std::io::Error::other)? {
                    // Do not use Interrupted: BufRead operations would retry it.
                    return Err(std::io::Error::other("read_file canceled"));
                }
                self.remaining = RANGE_CANCEL_INTERVAL;
            }
            let limit = output.len().min(self.remaining);
            let n = self.file.read(&mut output[..limit])?;
            self.remaining -= n;
            #[cfg(test)]
            RANGE_READ_BYTES.with(|bytes| bytes.set(bytes.get() + n));
            Ok(n)
        }
    }
    // Check actual file reads so a single long line and skipped prefixes
    // obey the same cancellation interval.
    let reader = CheckedReader {
        file,
        remaining: RANGE_CANCEL_INTERVAL,
        is_cancelled,
    };
    render_range(BufReader::new(reader), path, options)
}

#[cfg(test)]
thread_local! {
    static PEAK_SELECTED_LINE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RANGE_READ_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FULL_READ_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn render_range(
    mut reader: impl BufRead,
    path: &Path,
    options: ReadOptions,
) -> Result<(String, serde_json::Value), String> {
    let start_line = options.start_line.unwrap_or(1);
    let limit = options.limit.unwrap_or(usize::MAX);
    let mut scanned_lines = 0usize;
    let mut scanned_bytes = 0u64;
    let mut returned = 0usize;
    let mut output = String::new();
    let mut separator = "";
    let mut prefix = String::new();
    let mut line = Vec::new();
    let truncation_reason = loop {
        if returned >= limit {
            // Do not read a new buffer merely to discover a total after the
            // requested range. Without observing EOF the remainder is unknown.
            break Some("line_limit");
        }
        let remaining_scan = MAX_RANGE_SCAN_BYTES - scanned_bytes;
        if remaining_scan == 0 {
            break Some("scan_budget");
        }
        let allowance = remaining_scan.min(MAX_READ_FILE_BYTES + 1);
        let read_error = |e| format!("failed to read {}: {e}", path.display());
        if scanned_lines + 1 < start_line {
            let (read, rows, complete) = skip_range_lines(
                &mut reader,
                allowance as usize,
                start_line - scanned_lines - 1,
            )
            .map_err(read_error)?;
            scanned_bytes += read as u64;
            if read == 0 {
                break None;
            }
            scanned_lines += rows;
            if !complete {
                break Some("line_budget");
            }
            continue;
        }
        if options.line_numbers {
            prefix.clear();
            write!(prefix, "{}\t", scanned_lines + 1).expect("writing to String is infallible");
        }
        let available = (MAX_READ_FILE_BYTES as usize)
            .saturating_sub(output.len() + prefix.len() + separator.len());
        line.clear();
        // Keep at most the returnable prefix plus both possible delimiter
        // bytes. The rest of this line still counts toward the same scan cap.
        let retained_limit = allowance.min(available as u64 + 2);
        let prefix_read = reader
            .by_ref()
            .take(retained_limit)
            .read_until(b'\n', &mut line)
            .map_err(read_error)?;
        let (skipped, complete) = if prefix_read as u64 == retained_limit
            && retained_limit < allowance
            && !line.ends_with(b"\n")
        {
            let (bytes, _, complete) =
                skip_range_lines(&mut reader, (allowance - retained_limit) as usize, 1)
                    .map_err(read_error)?;
            (bytes, complete)
        } else {
            (0, line.ends_with(b"\n") || (prefix_read as u64) < allowance)
        };
        #[cfg(test)]
        PEAK_SELECTED_LINE.with(|peak| peak.set(peak.get().max(line.len())));
        let read = prefix_read + skipped;
        scanned_bytes += read as u64;
        if read == 0 {
            break None;
        }
        scanned_lines += 1;
        let line_ending = if line.ends_with(b"\n") {
            line.pop();
            if line.ends_with(b"\r") {
                line.pop();
                "\r\n"
            } else {
                "\n"
            }
        } else {
            ""
        };
        if available == 0 {
            break Some("output_budget");
        }
        let end = line.len().min(available);
        let text = decode_read_bytes(&line[..end], end < line.len() || skipped != 0 || !complete)
            .map_err(|error| format!("invalid UTF-8 in {}: {error}", path.display()))?;
        let end = text.len();
        output.push_str(separator);
        output.push_str(&prefix);
        output.push_str(text);
        returned += 1;
        // Keep the previous selected line's delimiter, not the current one's.
        // Delaying it preserves the existing omission of the final delimiter.
        separator = if options.line_numbers {
            "\n"
        } else {
            line_ending
        };
        if end < line.len() || skipped != 0 || !complete {
            break Some("output_budget");
        }
        // A complete row without LF means read_until already observed EOF.
        // Neither the row limit nor an exactly full output implies more data.
        if line_ending.is_empty() {
            break None;
        }
        if output.len() == MAX_READ_FILE_BYTES as usize {
            break Some("output_budget");
        }
    };

    let end_line = if returned == 0 {
        None
    } else {
        Some(start_line + returned - 1)
    };
    Ok((
        output,
        json!({
            "path": path.display().to_string(),
            "start_line": start_line,
            "end_line": end_line,
            "limit": options.limit,
            "line_numbers": options.line_numbers,
            "total_lines": truncation_reason.is_none().then_some(scanned_lines),
            "returned_lines": returned,
            "truncated": truncation_reason.is_some(),
            "truncation_reason": truncation_reason,
            "scanned_bytes": scanned_bytes,
        }),
    ))
}

/// Skip complete prefix lines without retaining them. If the first line
/// spans buffers, finish it under the existing single-line allowance.
fn skip_range_lines(
    reader: &mut impl BufRead,
    allowance: usize,
    row_limit: usize,
) -> std::io::Result<(usize, usize, bool)> {
    let mut read = 0;
    while read < allowance {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return Ok((read, usize::from(read != 0), true));
        }
        // Restrict the whole batch to one allowance. This preserves both
        // the scan budget and the per-line maximum for each completed row.
        let bytes = &available[..available.len().min(allowance - read)];
        let (rows, delimiter) = if read == 0 && row_limit > 1 {
            memchr::memchr_iter(b'\n', bytes)
                .take(row_limit)
                .fold((0, None), |(rows, _), end| (rows + 1, Some(end)))
        } else {
            let end = memchr::memchr(b'\n', bytes);
            (usize::from(end.is_some()), end)
        };
        let consumed = delimiter.map_or(bytes.len(), |end| end + 1);
        reader.consume(consumed);
        read += consumed;
        if delimiter.is_some() {
            return Ok((read, rows, true));
        }
    }
    // The allowance ended inside a line even if it also happened to be EOF.
    Ok((read, usize::from(read != 0), false))
}

#[cfg(test)]
#[path = "read_budget_tests.rs"]
mod budget_tests;

#[cfg(test)]
#[path = "read_eol_tests.rs"]
mod eol_tests;

#[cfg(test)]
#[path = "read_observed_eof_tests.rs"]
mod observed_eof_tests;
