use std::{
    fmt::{self, Write as _},
    path::Path,
};

use anyhow::{Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};

const MAX_DIAGNOSTICS: usize = 100;
const MAX_MESSAGE_BYTES: usize = 2 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct DiagnosticPosition {
    line: u64,
    character: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct DiagnosticRange {
    start: DiagnosticPosition,
    end: DiagnosticPosition,
}

#[derive(Clone, Debug)]
pub(crate) struct RustDiagnostic {
    severity: &'static str,
    code: Option<String>,
    source: Option<String>,
    message: String,
    range: DiagnosticRange,
}

#[derive(Clone, Debug)]
pub(crate) struct DiagnosticReport {
    pub(crate) document_version: i64,
    published_version: Option<i64>,
    diagnostic_count: usize,
    diagnostics: Vec<RustDiagnostic>,
}

struct BoundedLine<'a>(&'a mut String);

impl fmt::Write for BoundedLine<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > MAX_OUTPUT_BYTES.saturating_sub(self.0.len()) {
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

impl RustDiagnostic {
    fn write_line(&self, path: &Path, line: &mut impl fmt::Write) -> fmt::Result {
        line.write_str(self.severity)?;
        if let Some(code) = display_label(self.code.as_deref()) {
            write!(line, "[{code}]")?;
        }
        write!(
            line,
            " {}:{}:{}-{}:{}",
            path.display(),
            self.range.start.line + 1,
            self.range.start.character + 1,
            self.range.end.line + 1,
            self.range.end.character + 1,
        )?;
        if let Some(source) = display_label(self.source.as_deref()) {
            write!(line, " ({source})")?;
        }
        writeln!(line, ": {}", self.message)
    }

    fn into_metadata(self) -> Value {
        Value::Object(
            [
                ("severity", self.severity.into()),
                ("code", self.code.into()),
                ("source", self.source.into()),
                ("message", Value::String(self.message)),
                ("range", json!(self.range)),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
        )
    }
}

impl DiagnosticReport {
    pub(crate) fn render(&self, path: &Path) -> String {
        if self.diagnostic_count == 0 {
            return format!("No Rust diagnostics for {}.", path.display());
        }

        let mut output = format!(
            "Rust diagnostics for {} ({}):\n",
            path.display(),
            self.diagnostic_count
        );
        let mut rendered = 0usize;
        for diagnostic in &self.diagnostics {
            let start = output.len();
            if diagnostic
                .write_line(path, &mut BoundedLine(&mut output))
                .is_err()
            {
                // Keep whole-line output without a second string or an
                // allocation for a code/source that cannot fit the budget.
                output.truncate(start);
                break;
            }
            rendered += 1;
        }
        let omitted = self.diagnostic_count.saturating_sub(rendered);
        if omitted > 0 {
            writeln!(
                output,
                "... {omitted} diagnostic(s) omitted by output bounds."
            )
            .expect("writing to a String");
        }
        output.truncate(output.trim_end().len());
        // Keep the reply compact while its structured metadata is built.
        output.shrink_to_fit();
        output
    }

    pub(crate) fn metadata(self, path: &Path, uri: &str) -> Value {
        let returned_diagnostics = self.diagnostics.len();
        let mut metadata = json!({
            "tool": "lsp_diagnostics",
            "language": "rust",
            "server": "rust-analyzer",
            "path": path,
            "uri": uri,
            "document_version": self.document_version,
            "published_version": self.published_version,
            "diagnostic_count": self.diagnostic_count,
            "returned_diagnostics": returned_diagnostics,
            "truncated": returned_diagnostics < self.diagnostic_count,
            "diagnostics": [],
        });
        metadata["diagnostics"] = Value::Array(
            self.diagnostics
                .into_iter()
                .map(RustDiagnostic::into_metadata)
                .collect(),
        );
        metadata
    }
}

pub(crate) struct PublishedDiagnostics {
    document_version: i64,
    published_version: Option<i64>,
    diagnostic_count: usize,
    values: Vec<Value>,
}

impl PublishedDiagnostics {
    pub(crate) fn into_report(self) -> Result<DiagnosticReport> {
        let diagnostics = self
            .values
            .into_iter()
            .map(parse_diagnostic)
            .collect::<Result<_>>()?;
        Ok(DiagnosticReport {
            document_version: self.document_version,
            published_version: self.published_version,
            diagnostic_count: self.diagnostic_count,
            diagnostics,
        })
    }
}

pub(crate) fn parse_publish_diagnostics(
    mut message: Value,
    expected_uri: &str,
    document_version: i64,
) -> Result<Option<PublishedDiagnostics>> {
    if message.get("method").and_then(Value::as_str) != Some("textDocument/publishDiagnostics") {
        return Ok(None);
    }
    let params = message
        .get_mut("params")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("publishDiagnostics notification is missing object params"))?;
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("publishDiagnostics notification is missing uri"))?;
    if uri != expected_uri {
        return Ok(None);
    }
    let published_version = match params.get("version") {
        Some(Value::Null) | None => None,
        Some(value) => Some(
            value
                .as_i64()
                .ok_or_else(|| anyhow!("publishDiagnostics version is not an integer"))?,
        ),
    };
    if published_version.is_some_and(|version| version < document_version) {
        return Ok(None);
    }
    let Some(Value::Array(mut values)) = params.remove("diagnostics") else {
        bail!("publishDiagnostics notification is missing diagnostics");
    };
    let diagnostic_count = values.len();
    // The skipped rows and the rest of this notification are disposable.
    // Release them before creating another display/metadata report.
    values.truncate(MAX_DIAGNOSTICS);
    Ok(Some(PublishedDiagnostics {
        document_version,
        published_version,
        diagnostic_count,
        values,
    }))
}

fn parse_diagnostic(value: Value) -> Result<RustDiagnostic> {
    let Value::Object(mut object) = value else {
        bail!("diagnostic is not an object");
    };
    let Some(Value::String(message)) = object.get_mut("message").map(Value::take) else {
        bail!("diagnostic is missing message");
    };
    let range = object
        .get("range")
        .ok_or_else(|| anyhow!("diagnostic is missing range"))?;
    let range = parse_range(range)?;
    let severity = severity_name(object.get("severity"));
    let code = object
        .get_mut("code")
        .map(Value::take)
        .and_then(render_code);
    let source = match object.get_mut("source").map(Value::take) {
        Some(Value::String(source)) => Some(source),
        _ => None,
    };
    drop(object);

    Ok(RustDiagnostic {
        severity,
        code,
        source,
        message: normalize_owned_message(message),
        range,
    })
}

fn parse_range(value: &Value) -> Result<DiagnosticRange> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("diagnostic range is not an object"))?;
    Ok(DiagnosticRange {
        start: parse_position(
            object
                .get("start")
                .ok_or_else(|| anyhow!("diagnostic range is missing start"))?,
        )?,
        end: parse_position(
            object
                .get("end")
                .ok_or_else(|| anyhow!("diagnostic range is missing end"))?,
        )?,
    })
}

fn parse_position(value: &Value) -> Result<DiagnosticPosition> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("diagnostic position is not an object"))?;
    let line = object
        .get("line")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("diagnostic position is missing line"))?;
    let character = object
        .get("character")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("diagnostic position is missing character"))?;
    if line > u32::MAX as u64 || character > u32::MAX as u64 {
        bail!("diagnostic position exceeds LSP u32 bounds");
    }
    Ok(DiagnosticPosition { line, character })
}

fn severity_name(value: Option<&Value>) -> &'static str {
    match value.and_then(Value::as_u64) {
        Some(1) => "error",
        Some(2) => "warning",
        Some(3) => "information",
        Some(4) => "hint",
        _ => "diagnostic",
    }
}

fn display_label(label: Option<&str>) -> Option<&str> {
    label.filter(|label| !label.trim().is_empty())
}

fn render_code(value: Value) -> Option<String> {
    match value {
        Value::String(code) => Some(code),
        Value::Number(code) => Some(code.to_string()),
        _ => None,
    }
}

fn normalize_owned_message(mut message: String) -> String {
    if message.len() > MAX_MESSAGE_BYTES {
        return normalize_message(&message);
    }
    if message.is_ascii() {
        // Most compiler output needs only a cheap ASCII check.
        let mut after_space = true;
        let dirty = message.bytes().position(|byte| match byte {
            b' ' if after_space => true,
            b' ' => {
                after_space = true;
                false
            }
            b'\t'..=b'\r' => true,
            _ => {
                after_space = false;
                false
            }
        });
        if let Some(dirty) = dirty {
            if message.len() < 96 {
                return normalize_message(&message);
            }
            message = compact_ascii_message(message, dirty);
        } else if after_space {
            // The only possible remaining whitespace is one trailing space.
            message.pop();
        }
    } else {
        // Preserve the exact Unicode word boundaries. After the first
        // dirty gap, keep the clean prefix and normalize the remaining
        // words without rescanning it or growing the output geometrically.
        let start = message.as_ptr() as usize;
        let mut end = 0;
        let mut words = message.split_whitespace();
        while let Some(word) = words.next() {
            let offset = word.as_ptr() as usize - start;
            if offset != end + usize::from(end != 0)
                || (end != 0 && message.as_bytes()[end] != b' ')
            {
                let mut output = String::with_capacity(message.len());
                output.push_str(&message[..end]);
                for word in std::iter::once(word).chain(words) {
                    if !output.is_empty() {
                        output.push(' ');
                    }
                    output.push_str(word);
                }
                return trim_diagnostic_slack(output);
            }
            end = offset + word.len();
        }
        message.truncate(end);
    }
    trim_diagnostic_slack(message)
}

fn compact_ascii_message(message: String, dirty: usize) -> String {
    let mut bytes = message.into_bytes();
    // The prefix is already canonical except for a pending final space.
    let mut written = dirty - usize::from(dirty > 0 && bytes[dirty - 1] == b' ');
    let mut pending_space = false;
    for read in dirty..bytes.len() {
        let byte = bytes[read];
        // Match char::is_whitespace on ASCII, including vertical tab.
        if matches!(byte, b' ' | b'\t'..=b'\r') {
            pending_space = written != 0;
            continue;
        }
        if pending_space {
            bytes[written] = b' ';
            written += 1;
            pending_space = false;
        }
        bytes[written] = byte;
        written += 1;
    }
    if written == 0 {
        return String::new();
    }
    bytes.truncate(written);
    String::from_utf8(bytes).expect("diagnostic whitespace compaction preserves ASCII")
}

fn trim_diagnostic_slack(mut message: String) -> String {
    if message.capacity() - message.len() > 64 {
        message.shrink_to_fit();
    }
    message
}

#[cfg(test)]
thread_local! {
    static LARGEST_NORMALIZATION_SCAN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn normalize_message(message: &str) -> String {
    let mut output = String::new();
    if message.len() <= MAX_MESSAGE_BYTES {
        // Joining words can only contract the source in this case.
        for word in message.split_whitespace() {
            if !output.is_empty() {
                output.push(' ');
            }
            output.push_str(word);
        }
        return output;
    }
    let mut rest = message.trim_start();
    if let Some(prefix) = overflowing_ascii_word_prefix(rest) {
        // The next byte is still in the same word. Do not scan its suffix
        // or double the output allocation just to append the marker.
        return [prefix, "..."].concat();
    }
    while !rest.is_empty() {
        if !output.is_empty() && output.len() < MAX_MESSAGE_BYTES {
            output.push(' ');
        }
        let available = MAX_MESSAGE_BYTES - output.len();
        let end = rest.floor_char_boundary(available.min(rest.len()));
        let (candidate, after) = rest.split_at(end);
        #[cfg(test)]
        LARGEST_NORMALIZATION_SCAN.with(|largest| largest.set(largest.get().max(candidate.len())));
        // Unlike split_whitespace().next(), this need not discover the end
        // of a diagnostic word that already extends beyond the returned text.
        if let Some(space) = candidate.find(char::is_whitespace) {
            output.push_str(&candidate[..space]);
            rest = rest[space..].trim_start();
        } else {
            output.push_str(candidate);
            if after.starts_with(char::is_whitespace) {
                rest = after.trim_start();
            } else {
                if !after.is_empty() {
                    output.push_str("...");
                }
                break;
            }
        }
    }
    output
}

// These bytes prove a single word through the very first omitted byte.
// Leave control bytes, separators and all Unicode to the existing renderer.
fn overflowing_ascii_word_prefix(rest: &str) -> Option<&str> {
    let prefix = rest.as_bytes().get(..=MAX_MESSAGE_BYTES)?;
    let (&next, prefix) = prefix.split_last()?;
    let nonspace_ascii = |b: u8| b > b' ' && b.is_ascii();
    if !nonspace_ascii(next) {
        return None;
    }
    let (words, tail) = prefix.as_chunks::<8>();
    const HIGH: u64 = 0x8080_8080_8080_8080;
    const BIAS: u64 = 0x5f5f_5f5f_5f5f_5f5f;
    if !words.iter().all(|&word| {
        let word = u64::from_ne_bytes(word);
        // Every ASCII byte lane adds at most 127 + 95, with no carry
        // between bytes. The top bit is set exactly for bytes above space.
        word & HIGH == 0 && (word + BIAS) & HIGH == HIGH
    }) || !tail.iter().copied().all(nonspace_ascii)
    {
        return None;
    }
    Some(&rest[..MAX_MESSAGE_BYTES])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_ascii_word_prefix_checks_boundaries_and_entire_visible_span() {
        for len in [
            MAX_MESSAGE_BYTES - 1,
            MAX_MESSAGE_BYTES,
            MAX_MESSAGE_BYTES + 1,
            16384,
        ] {
            let word = "x".repeat(len);
            assert_eq!(
                overflowing_ascii_word_prefix(&word),
                (len > MAX_MESSAGE_BYTES).then(|| &word[..MAX_MESSAGE_BYTES])
            );
            if len > MAX_MESSAGE_BYTES {
                let full = format!("  {word} полная заметка");
                let normalized = normalize_message(&full);
                assert_eq!(normalized, format!("{}...", &word[..MAX_MESSAGE_BYTES]));
                assert_eq!(normalized.capacity(), normalized.len());
            }
        }
        for control in [
            ' ', '\t', '\r', '\n', '\u{000b}', '\0', '\u{2003}', 'П', '🐚',
        ] {
            for position in [0, 3, 7, 8, 9, 175, MAX_MESSAGE_BYTES - 1, MAX_MESSAGE_BYTES] {
                let mut word = "x".repeat(MAX_MESSAGE_BYTES * 2);
                word.replace_range(position..position + 1, &control.to_string());
                assert!(overflowing_ascii_word_prefix(&word).is_none());
            }
        }
        let exact = format!("{}  \n", "i".repeat(MAX_MESSAGE_BYTES));
        assert_eq!(normalize_message(&exact), "i".repeat(MAX_MESSAGE_BYTES));
        let more = format!("{} q", "i".repeat(MAX_MESSAGE_BYTES));
        assert_eq!(
            normalize_message(&more),
            format!("{}...", "i".repeat(MAX_MESSAGE_BYTES))
        );
    }

    fn parse_report(message: Value, uri: &str, version: i64) -> Result<Option<DiagnosticReport>> {
        super::parse_publish_diagnostics(message, uri, version)?
            .map(PublishedDiagnostics::into_report)
            .transpose()
    }

    #[test]
    fn parses_and_renders_matching_diagnostics() {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///workspace/src/lib.rs",
                "version": 2,
                "diagnostics": [{
                    "range": {
                        "start": { "line": 1, "character": 2 },
                        "end": { "line": 1, "character": 5 }
                    },
                    "severity": 1,
                    "code": "E0308",
                    "source": "rustc",
                    "message": "mismatched\n types"
                }]
            }
        });

        let report = parse_report(notification, "file:///workspace/src/lib.rs", 2)
            .expect("valid notification")
            .expect("matching uri");

        assert_eq!(report.document_version, 2);
        assert!(
            report
                .render(Path::new("src/lib.rs"))
                .contains("error[E0308] src/lib.rs:2:3-2:6 (rustc): mismatched types")
        );
    }

    #[test]
    fn blank_diagnostic_labels_are_hidden_only_in_text() {
        for text in ["", " \t", "\u{00a0}\u{2003}"] {
            let notification = json!({
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///fixture/core.rs",
                    "diagnostics": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 1 }
                        },
                        "severity": 1,
                        "code": text,
                        "source": text,
                        "message": "detail"
                    }]
                }
            });
            let uri = "file:///fixture/core.rs";
            let path = Path::new("core.rs");
            let report = parse_report(notification, uri, 1).unwrap().unwrap();
            assert_eq!(
                report.render(path),
                "Rust diagnostics for core.rs (1):\nerror core.rs:1:1-1:2: detail"
            );
            let metadata = report.metadata(path, uri);
            assert_eq!(metadata["diagnostics"][0]["code"], text);
            assert_eq!(metadata["diagnostics"][0]["source"], text);
        }
    }

    #[test]
    fn rendered_line_is_kept_only_when_the_whole_utf8_row_fits() {
        let path = Path::new("src/界.rs");
        let header = "Rust diagnostics for src/界.rs (1):";
        let base = "error[E0001] src/界.rs:1:1-1:2 (é): detail";
        let padding = "x".repeat(MAX_OUTPUT_BYTES - header.len() - base.len() - 2);
        let mut diagnostic = json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "severity": 1, "code": "E0001", "source": format!("é{padding}"),
            "message": "detail",
        });
        let parsed = |diagnostic: &Value| {
            parse_report(
                json!({
                    "method": "textDocument/publishDiagnostics",
                    "params": { "uri": "doc", "diagnostics": [diagnostic] },
                }),
                "doc",
                1,
            )
            .unwrap()
            .unwrap()
            .render(path)
        };
        let exact = parsed(&diagnostic);
        assert_eq!(exact.len(), MAX_OUTPUT_BYTES - 1);
        assert_eq!(
            exact,
            format!("{header}\nerror[E0001] src/界.rs:1:1-1:2 (é{padding}): detail")
        );
        diagnostic["source"] = json!(format!("é{padding}x"));
        assert_eq!(
            parsed(&diagnostic),
            format!("{header}\n... 1 diagnostic(s) omitted by output bounds.")
        );
    }

    #[test]
    fn oversized_diagnostic_does_not_publish_a_partial_line_or_drop_metadata() {
        let position = json!({"line": 0, "character": 0});
        let ordinary = json!({
            "severity": 2,
            "range": {"start": position, "end": position},
            "message": "detail",
        });
        let source = "rust analyzer source λ ".repeat(32_768);
        let mut huge = ordinary.clone();
        huge["source"] = json!(source);
        let notification = json!({
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": "doc", "diagnostics": [ordinary, huge, ordinary]},
        });
        let report = parse_report(notification, "doc", 1).unwrap().unwrap();
        let path = Path::new("lib.rs");
        assert_eq!(
            report.render(path),
            "Rust diagnostics for lib.rs (3):\nwarning lib.rs:1:1-1:1: detail\n... 2 diagnostic(s) omitted by output bounds."
        );
        assert!(report.metadata(path, "doc")["diagnostics"][1]["source"] == source);
    }

    #[test]
    fn diagnostic_message_preserves_normalized_utf8_prefix() {
        let full = "a".repeat(MAX_MESSAGE_BYTES);
        let near = &full[..MAX_MESSAGE_BYTES - 1];
        let short = &full[..MAX_MESSAGE_BYTES - 3];
        let cases = [
            ("\t\u{00a0}\n".to_owned(), String::new()),
            ("  a\t b\u{2003}界 \n".to_owned(), "a b 界".to_owned()),
            (format!("{full}\n "), full.clone()),
            (format!("{full} \tb"), format!("{full}...")),
            (format!("{near}\u{2003}🦀"), format!("{near} ...")),
            (format!("{near}é"), format!("{near}...")),
            (format!("{near}\u{2003}   "), near.to_owned()),
            (format!("{near}\u{2003}   x"), format!("{near} ...")),
            (format!("{full}\u{2003}   x"), format!("{full}...")),
            (
                format!("{}short", "\u{2003}".repeat(MAX_MESSAGE_BYTES)),
                "short".to_owned(),
            ),
            (format!("{short}界"), format!("{short}界")),
            (format!("{short}界!"), format!("{short}界...")),
            (format!("{short}🦀"), format!("{short}...")),
        ];
        let position = json!({ "line": 0, "character": 0 });
        for (input, expected) in cases {
            let diagnostic = json!({
                "range": { "start": position, "end": position },
                "message": input,
            });
            assert_eq!(parse_diagnostic(diagnostic).unwrap().message, expected);
        }
    }

    #[test]
    fn normalized_strings_move_from_the_lsp_frame() {
        let message = "Expected a mutable reference".to_owned();
        let code = "E0308".to_owned();
        let source = "rustc".to_owned();
        let pointers = [message.as_ptr(), code.as_ptr(), source.as_ptr()];
        let position = json!({ "line": 0, "character": 0 });
        let mut value = json!({
            "range": { "start": position, "end": position },
        });
        value["message"] = Value::String(message);
        value["code"] = Value::String(code);
        value["source"] = Value::String(source);
        let parsed = parse_diagnostic(value).unwrap();
        assert_eq!(
            [
                parsed.message.as_ptr(),
                parsed.code.as_ref().unwrap().as_ptr(),
                parsed.source.as_ref().unwrap().as_ptr(),
            ],
            pointers,
        );
    }

    #[test]
    fn owned_message_normalization_matches_the_borrowed_path() {
        let bits = [
            "",
            "abc def",
            "ёж",
            "a\0b",
            "é",
            "x\u{000b}y",
            "\t ",
            "\r\n",
            "\u{2003}",
        ];
        for a in bits {
            for b in bits {
                for c in bits {
                    let text = format!("{a}{b}{c}");
                    let expected = normalize_message(&text);
                    assert_eq!(normalize_owned_message(text), expected);
                }
            }
        }
    }

    #[test]
    fn long_diagnostic_word_is_not_scanned_past_the_renderable_prefix() {
        let path = Path::new("src/lib.rs");
        let id = "doc";
        let position = json!({"line": 0, "character": 0});
        let notification = json!({
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": id, "diagnostics": [{
                "range": {"start": position, "end": position},
                "message": format!("  note\u{2003}{} CONTEXT", "ж".repeat(800_000)),
            }]},
        });
        LARGEST_NORMALIZATION_SCAN.with(|largest| largest.set(0));
        let report = parse_report(notification, id, 1).unwrap().unwrap();
        let expected = format!(
            "note {}...",
            "ж".repeat((MAX_MESSAGE_BYTES - "note ".len()) / 2)
        );
        assert!(report.metadata(path, id)["diagnostics"][0]["message"] == expected);
        let visited = LARGEST_NORMALIZATION_SCAN.with(std::cell::Cell::get);
        println!("largest diagnostic word scan: {visited} bytes");
        assert!(visited <= MAX_MESSAGE_BYTES);
    }

    #[test]
    fn ignores_other_uris_and_stale_versions() {
        let other = json!({
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": "file:///other.rs", "diagnostics": [] }
        });
        assert!(
            parse_report(other, "file:///wanted.rs", 1)
                .expect("notification")
                .is_none()
        );

        let stale = json!({
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": "file:///wanted.rs", "version": 1, "diagnostics": [] }
        });
        assert!(
            parse_report(stale, "file:///wanted.rs", 2)
                .expect("notification")
                .is_none()
        );
    }
    #[test]
    fn bounded_ascii_messages_normalize_in_the_owned_buffer() {
        for gap in [
            " ", "  ", "\t", "\n", "\r\n", "\u{000b}", "\u{000c}", " \n\t ",
        ] {
            for prefix in ["", "first", "first ", "a\u{0000}b"] {
                let text = format!(
                    "{prefix}{gap}{}continued{gap}",
                    "ordinary detail ".repeat(72)
                );
                let expected = normalize_message(&text);
                assert_eq!(
                    normalize_owned_message(text),
                    expected,
                    "{gap:?} {prefix:?}"
                );
            }
        }
        let clean_with_tail = "normal compiler diagnostic ".repeat(25) + " ";
        let expected = normalize_message(&clean_with_tail);
        assert_eq!(normalize_owned_message(clean_with_tail), expected);
        let mut owned = "long".repeat(250);
        owned.push_str("\n last error");
        let expected = normalize_message(&owned);
        let owned = owned.into_boxed_str().into_string();
        let buffer = owned.as_ptr();
        assert_eq!(owned.capacity(), owned.len());
        let actual = normalize_owned_message(owned);
        assert_eq!(actual, expected);
        assert_eq!(actual.as_ptr(), buffer);
    }
    #[test]
    fn owned_ascii_normalization_matches_word_join_across_bounded_shapes() {
        let alphabet = b"012az- \t\n\x0b\x0c\r\0\x7f";
        let mut seed = 421u32;
        for len in [0, 8, 95, 96, 97, 255, 512, 2047, 2048, 2049, 2700] {
            for _ in 0..31 {
                let text = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        alphabet[(seed >> 9) as usize % alphabet.len()] as char
                    })
                    .collect::<String>();
                assert_eq!(
                    normalize_owned_message(text.clone()),
                    normalize_message(&text),
                    "len {len}"
                );
            }
        }
    }
}
