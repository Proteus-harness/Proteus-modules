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
    encode_owned_ascii_result, err_result, ok_result, optional_positive_usize, parse_invocation,
    read_reply_shell, required_string, workspace_path,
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
            let total_lines = complete_file_line_count(&content);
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
        read_result(&call.id, &call.name, output, metadata)
    }
}

// The SDK's ordinary String formatter grows geometrically. Large file
// content can fill that allocation exactly, then double it for a final
// quote. Reserve the unescaped length plus the actual small envelope.
// Grow escaped replies in smaller steps during the same formatter pass.
fn read_result(
    id: &str,
    name: &str,
    output: String,
    metadata: serde_json::Value,
) -> Result<String, ProcessModuleError> {
    if output.len() < 128 * 1024 {
        return ok_result(id, name, output, metadata);
    }
    // The in-place ASCII encoder avoids keeping an owned raw file and a
    // separately grown reply live together. Unicode still uses the stock
    // formatter, whose Unicode validation is faster on that input.
    if output.is_ascii() {
        return encode_owned_ascii_result(id, name, output, metadata);
    }
    use serde_json::Value;

    let (mut envelope, shell) = read_reply_shell(id, name, metadata)?;
    let mut reply = ReadReplyBuffer(String::with_capacity(shell + output.len()));
    envelope["output"] = Value::String(output);
    write!(reply, "{envelope}").expect("writing JSON into a String is infallible");
    Ok(reply.0)
}

struct ReadReplyBuffer(String);

impl std::fmt::Write for ReadReplyBuffer {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let required = self.0.len() + text.len();
        let capacity = self.0.capacity();
        if required > capacity {
            let target = required.max(capacity + capacity / 8);
            self.0.reserve_exact(target - self.0.len());
        }
        self.0.push_str(text);
        Ok(())
    }
}

#[test]
fn large_read_reply_is_exactly_the_sdk_result_with_bounded_growth() {
    for unit in [
        "long continuous ascii bytes ",
        " имя с пробелами 🙂\r\n",
        "docs \\\"quote\" \t\u{0000}\u{001f}\u{2028}\u{2029}\n",
    ] {
        let output = unit.repeat(10_000);
        let metadata = json!({
            "path": "code/файл \".txt",
            "truncated": false,
            "total_lines": output.lines().count(),
            "nullable": null,
        });
        let id = "call \t🦀";
        let expected = ok_result(id, "read_file", output.clone(), metadata.clone()).unwrap();
        let actual = read_result(id, "read_file", output, metadata).unwrap();
        assert!(actual == expected);
        assert!(actual.capacity() <= actual.len() + actual.len() / 8);
    }
}

fn complete_file_line_count(text: &str) -> usize {
    let bytes = text.as_bytes();
    // CRLF is one line ending; a nonempty tail without LF is one more line.
    // Count all delimiters in bulk without finding and stripping each line.
    memchr::memchr_iter(b'\n', bytes).count()
        + usize::from(bytes.last().is_some_and(|&last| last != b'\n'))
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
    static PEAK_SELECTED_PREFIX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
    let mut output = Vec::new();
    let mut separator = "";
    let mut number = itoa::Buffer::new();
    let mut can_batch = true;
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
        if returned == 0 && !options.line_numbers && limit <= MAX_DIRECT_RANGE_LINES {
            match complete_buffered_range(&mut reader, remaining_scan as usize, limit)
                .map_err(read_error)?
            {
                DirectRange::Complete { text, bytes } => {
                    return Ok(range_reply(
                        text,
                        path,
                        options,
                        limit,
                        scanned_lines + limit,
                        scanned_bytes + bytes as u64,
                        Some("line_limit"),
                    ));
                }
                DirectRange::Eof => break None,
                DirectRange::Unavailable => {}
            }
        }
        if can_batch && limit - returned >= MIN_RANGE_BATCH_LINES {
            match append_range_batch(
                &mut reader,
                remaining_scan as usize,
                limit - returned,
                separator,
                options.line_numbers.then_some(scanned_lines + 1),
                &mut number,
                &mut output,
            )
            .map_err(read_error)?
            {
                RangeBatch::Appended {
                    bytes,
                    rows,
                    line_ending,
                } => {
                    scanned_bytes += bytes as u64;
                    scanned_lines += rows;
                    returned += rows;
                    separator = line_ending;
                    continue;
                }
                RangeBatch::Eof => break None,
                // Let the old per-row decoder report its precise error. Do
                // not retry validation of overlapping groups on this range.
                RangeBatch::Invalid => can_batch = false,
                RangeBatch::Unavailable => {}
            }
        }
        let digits = if options.line_numbers {
            number.format(scanned_lines + 1)
        } else {
            ""
        };
        let prefix_len = digits.len() + usize::from(options.line_numbers);
        let available = (MAX_READ_FILE_BYTES as usize)
            .saturating_sub(output.len() + prefix_len + separator.len());
        let start = output.len();
        let content_start = start + prefix_len + separator.len();
        // Keep at most the returnable prefix plus both possible delimiter
        // bytes. Read it directly into the response buffer, not a second Vec
        // that could retain 2 MiB alongside the returned text.
        let retained_limit = allowance.min(available as u64 + 2);
        let (prefix_read, ends_with_lf) = if available == 0 {
            // None of this row fits, but preserve EOF, scan errors and Stop.
            let mut probe = Vec::with_capacity(2);
            let bytes = reader
                .by_ref()
                .take(retained_limit)
                .read_until(b'\n', &mut probe)
                .map_err(read_error)?;
            (bytes, probe.ends_with(b"\n"))
        } else {
            reserve_range_output(&mut output, separator.len() + prefix_len);
            output.extend_from_slice(separator.as_bytes());
            if options.line_numbers {
                output.extend_from_slice(digits.as_bytes());
                output.push(b'\t');
            }
            let bytes = append_range_prefix(&mut reader, retained_limit as usize, &mut output)
                .map_err(read_error)?;
            (bytes, output[content_start..].ends_with(b"\n"))
        };
        let (skipped, complete) = if prefix_read as u64 == retained_limit
            && retained_limit < allowance
            && !ends_with_lf
        {
            let (bytes, _, complete) =
                skip_range_lines(&mut reader, (allowance - retained_limit) as usize, 1)
                    .map_err(read_error)?;
            (bytes, complete)
        } else {
            (0, ends_with_lf || (prefix_read as u64) < allowance)
        };
        #[cfg(test)]
        PEAK_SELECTED_PREFIX.with(|peak| peak.set(peak.get().max(prefix_read)));
        let read = prefix_read + skipped;
        scanned_bytes += read as u64;
        if read == 0 {
            // Delimiters between selected lines must not be kept on EOF.
            output.truncate(start);
            break None;
        }
        scanned_lines += 1;
        if available == 0 {
            break Some("output_budget");
        }
        let line = &output[content_start..];
        let (line, line_ending) = match line.strip_suffix(b"\r\n") {
            Some(line) => (line, "\r\n"),
            None => match line.strip_suffix(b"\n") {
                Some(line) => (line, "\n"),
                None => (line, ""),
            },
        };
        let end = line.len().min(available);
        let text = decode_read_bytes(&line[..end], end < line.len() || skipped != 0 || !complete)
            .map_err(|error| format!("invalid UTF-8 in {}: {error}", path.display()))?;
        let truncated = text.len() < line.len() || skipped != 0 || !complete;
        output.truncate(content_start + text.len());
        returned += 1;
        // Keep the previous selected line's delimiter, not the current one's.
        // Delaying it preserves the existing omission of the final delimiter.
        separator = if options.line_numbers {
            "\n"
        } else {
            line_ending
        };
        if truncated {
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

    let output = String::from_utf8(output).map_err(|error| {
        format!(
            "invalid UTF-8 in {}: {}",
            path.display(),
            error.utf8_error()
        )
    })?;
    Ok(range_reply(
        output,
        path,
        options,
        returned,
        scanned_lines,
        scanned_bytes,
        truncation_reason,
    ))
}

fn range_reply(
    output: String,
    path: &Path,
    options: ReadOptions,
    returned: usize,
    scanned_lines: usize,
    scanned_bytes: u64,
    truncation_reason: Option<&'static str>,
) -> (String, serde_json::Value) {
    let start_line = options.start_line.unwrap_or(1);
    let end_line = if returned == 0 {
        None
    } else {
        Some(start_line + returned - 1)
    };
    (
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
    )
}

const MAX_DIRECT_RANGE_LINES: usize = 128;
const MAX_DIRECT_RANGE_BYTES: usize = 8 * 1024;

enum DirectRange {
    Unavailable,
    Eof,
    Complete { text: String, bytes: usize },
}

// The complete unnumbered selection already lies in this read window.
// Validate it once and copy directly into the final owned String. Do not
// guess whether a missing delimiter is EOF or just a buffer boundary.
#[inline(never)]
fn complete_buffered_range(
    reader: &mut impl BufRead,
    scan_budget: usize,
    rows: usize,
) -> std::io::Result<DirectRange> {
    let bytes = loop {
        match reader.fill_buf() {
            Ok(bytes) => break bytes,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    };
    if bytes.is_empty() {
        return Ok(DirectRange::Eof);
    }
    let bounded = &bytes[..bytes.len().min(scan_budget).min(MAX_DIRECT_RANGE_BYTES)];
    let Some(last) = memchr::memchr_iter(b'\n', bounded).nth(rows - 1) else {
        return Ok(DirectRange::Unavailable);
    };
    let prefix = &bounded[..last];
    let prefix = prefix.strip_suffix(b"\r").unwrap_or(prefix);
    let Ok(text) = std::str::from_utf8(prefix) else {
        // The scalar renderer reports malformed bytes relative to their row.
        return Ok(DirectRange::Unavailable);
    };
    let text = text.to_owned();
    reader.consume(last + 1);
    Ok(DirectRange::Complete {
        text,
        bytes: last + 1,
    })
}

#[cfg(test)]
#[test]
fn a_complete_unnumbered_selection_borrows_the_window_and_keeps_range_semantics() {
    use std::io::Cursor;
    let bytes = "pre\r\nА\r\nrow\nпоследняя🦀\r\nследующая".as_bytes();
    let options = ReadOptions {
        start_line: Some(2),
        limit: Some(3),
        line_numbers: false,
    };
    let path = Path::new("fixture");
    let (out, meta) = render_range(Cursor::new(bytes), path, options).unwrap();
    assert_eq!(out, "А\r\nrow\nпоследняя🦀");
    assert_eq!(out.capacity(), out.len());
    assert_eq!(meta["scanned_bytes"], bytes.len() - "следующая".len());
    assert_eq!(meta["truncation_reason"], "line_limit");
    assert_eq!(meta["total_lines"], serde_json::Value::Null);
    let mut too_short = Cursor::new(bytes);
    assert!(matches!(
        complete_buffered_range(&mut too_short, 4, 2).unwrap(),
        DirectRange::Unavailable
    ));
    assert_eq!(too_short.position(), 0);

    let invalid = b"before\nraw\xff\nlate\n";
    let mut cursor = Cursor::new(invalid);
    assert!(matches!(
        complete_buffered_range(&mut cursor, invalid.len(), 2).unwrap(),
        DirectRange::Unavailable
    ));
    assert_eq!(cursor.position(), 0);
    assert_eq!(
        render_range(Cursor::new(invalid), path, options).unwrap_err(),
        "invalid UTF-8 in fixture: invalid utf-8 sequence of 1 bytes from index 3",
    );
}

const MIN_RANGE_BATCH_LINES: usize = 8;

enum RangeBatch {
    Unavailable,
    Eof,
    Invalid,
    Appended {
        bytes: usize,
        rows: usize,
        line_ending: &'static str,
    },
}

// A group of short complete lines already in this input buffer can share
// one UTF-8 validation. Copy unnumbered runs verbatim and keep their last
// delimiter pending; numbered runs still write their individual labels.
#[inline(never)]
fn append_range_batch(
    reader: &mut impl BufRead,
    scan_budget: usize,
    row_limit: usize,
    prior_separator: &str,
    first_number: Option<usize>,
    number: &mut itoa::Buffer,
    output: &mut Vec<u8>,
) -> std::io::Result<RangeBatch> {
    const MIN_BATCH_BYTES: usize = 512;
    const MAX_BATCH_BYTES: usize = 4096;
    const MAX_BATCH_ROWS: usize = 128;
    const MAX_ROW_BYTES: usize = 256;
    let base = output.len() + prior_separator.len();
    let labels = if first_number.is_some() {
        // Each optional label is a decimal usize, a tab and at most one LF.
        row_limit.min(MAX_BATCH_ROWS) * (usize::MAX.ilog10() as usize + 3)
    } else {
        0
    };
    // Keep budget edges on the old path, including its precedence when
    // reaching the final selected row and output limit together.
    let allowance = (MAX_READ_FILE_BYTES as usize)
        .saturating_sub(base + labels + 1)
        .min(scan_budget)
        .min(MAX_BATCH_BYTES);
    if allowance < MIN_BATCH_BYTES {
        return Ok(RangeBatch::Unavailable);
    }
    let available = loop {
        match reader.fill_buf() {
            Ok(available) => break available,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    };
    if available.is_empty() {
        return Ok(RangeBatch::Eof);
    }
    if available.len() < MIN_BATCH_BYTES {
        return Ok(RangeBatch::Unavailable);
    }
    let buffer = &available[..available.len().min(allowance)];

    let Some(first) = memchr::memchr(b'\n', &buffer[..MAX_ROW_BYTES]) else {
        return Ok(RangeBatch::Unavailable);
    };
    let first = first + 1;
    let mut ends = [0u16; MAX_BATCH_ROWS];
    ends[0] = first as u16;
    let mut rows = 1;
    let mut bytes = first;
    let mut capacity = range_output_capacity(output.capacity(), base + bytes);
    for end in memchr::memchr_iter(b'\n', &buffer[first..]).take(row_limit.min(MAX_BATCH_ROWS) - 1)
    {
        let next = first + end + 1;
        if next - bytes > MAX_ROW_BYTES {
            break;
        }
        ends[rows] = next as u16;
        rows += 1;
        bytes = next;
        capacity = range_output_capacity(capacity, base + bytes);
    }
    if rows < MIN_RANGE_BATCH_LINES {
        return Ok(RangeBatch::Unavailable);
    }
    if std::str::from_utf8(&buffer[..bytes]).is_err() {
        return Ok(RangeBatch::Invalid);
    }

    let line_ending = if let Some(first_number) = first_number {
        let mut start = 0;
        let mut separator = prior_separator;
        for (index, &end) in ends[..rows].iter().enumerate() {
            let end = end as usize;
            let digits = number.format(first_number + index);
            reserve_range_output(output, separator.len() + digits.len() + 1);
            output.extend_from_slice(separator.as_bytes());
            output.extend_from_slice(digits.as_bytes());
            output.push(b'\t');
            let raw = &buffer[start..end];
            // Preserve the scalar path's capacity growth without writing
            // the line's discarded LF/CRLF to the output.
            reserve_range_output(output, raw.len());
            let text = raw.strip_suffix(b"\r\n").unwrap_or(&raw[..raw.len() - 1]);
            output.extend_from_slice(text);
            start = end;
            separator = "\n";
        }
        "\n"
    } else {
        let ending = if buffer[bytes - 2] == b'\r' {
            "\r\n"
        } else {
            "\n"
        };
        if output.capacity() < capacity {
            output.reserve_exact(capacity - output.len());
        }
        output.extend_from_slice(prior_separator.as_bytes());
        output.extend_from_slice(&buffer[..bytes - ending.len()]);
        ending
    };
    reader.consume(bytes);
    Ok(RangeBatch::Appended {
        bytes,
        rows,
        line_ending,
    })
}

// Like read_until, but cap geometric buffer growth near the output budget.
fn append_range_prefix(
    reader: &mut impl BufRead,
    allowance: usize,
    output: &mut Vec<u8>,
) -> std::io::Result<usize> {
    let start = output.len();
    while output.len() - start < allowance {
        let bytes = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if bytes.is_empty() {
            break;
        }
        let bytes = &bytes[..bytes.len().min(allowance - (output.len() - start))];
        let newline = memchr::memchr(b'\n', bytes);
        let take = newline.map_or(bytes.len(), |index| index + 1);
        reserve_range_output(output, take);
        output.extend_from_slice(&bytes[..take]);
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }
    Ok(output.len() - start)
}

fn reserve_range_output(output: &mut Vec<u8>, additional: usize) {
    let needed = output.len() + additional;
    if needed > output.capacity() {
        let capacity = (output.capacity() * 2)
            .max(64)
            .max(needed)
            .min(MAX_READ_FILE_BYTES as usize + 2);
        output.reserve_exact(capacity - output.len());
    }
}

fn range_output_capacity(capacity: usize, needed: usize) -> usize {
    if needed <= capacity {
        capacity
    } else {
        (capacity * 2)
            .max(64)
            .max(needed)
            .min(MAX_READ_FILE_BYTES as usize + 2)
    }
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
            if row_limit >= bytes.len() {
                // A far-away range cannot start inside this buffer. Only
                // the count and the final delimiter are needed; leave any
                // unfinished row for the same per-line budget next time.
                match memchr::memrchr(b'\n', bytes) {
                    Some(end) => (
                        1 + memchr::memchr_iter(b'\n', &bytes[..end]).count(),
                        Some(end),
                    ),
                    None => (0, None),
                }
            } else if row_limit >= 2048 {
                // Long seeks usually span the available window. Count its
                // complete rows together, and locate only the wanted delimiter.
                // Keep a short seek on the original early-exit path.
                let total = memchr::memchr_iter(b'\n', bytes).count();
                let end = match total.saturating_sub(row_limit) {
                    0 if total == 0 => None,
                    0 => memchr::memrchr(b'\n', bytes),
                    after if after < row_limit => {
                        memchr::memchr_iter(b'\n', bytes).rev().nth(after)
                    }
                    _ => memchr::memchr_iter(b'\n', bytes).nth(row_limit - 1),
                };
                (total.min(row_limit), end)
            } else {
                memchr::memchr_iter(b'\n', bytes)
                    .take(row_limit)
                    .fold((0, None), |(rows, _), end| (rows + 1, Some(end)))
            }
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

#[test]
fn bulk_range_skip_preserves_the_exact_last_consumed_delimiter() {
    for input in [
        "\n".repeat(8193),
        "ab é\r\n".repeat(2200),
        "行🙂\n".repeat(600),
    ] {
        let bytes = input.as_bytes();
        let allowance = bytes.len().min(8192);
        for limit in [1, 2047, 2048, 2500, 8190] {
            let (rows, consumed) = bytes[..allowance]
                .iter()
                .enumerate()
                .filter_map(|(i, &b)| (b == b'\n').then_some(i + 1))
                .take(limit)
                .fold((0, 0), |(rows, _), next| (rows + 1, next));
            let mut reader = std::io::Cursor::new(bytes);
            assert_eq!(
                skip_range_lines(&mut reader, allowance, limit).unwrap(),
                (consumed, rows, true)
            );
            assert_eq!(reader.position(), consumed as u64);
        }
    }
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
