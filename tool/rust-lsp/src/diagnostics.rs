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

pub(crate) fn parse_publish_diagnostics(
    message: &Value,
    expected_uri: &str,
    document_version: i64,
) -> Result<Option<DiagnosticReport>> {
    if message.get("method").and_then(Value::as_str) != Some("textDocument/publishDiagnostics") {
        return Ok(None);
    }
    let params = message
        .get("params")
        .and_then(Value::as_object)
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
    let values = params
        .get("diagnostics")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("publishDiagnostics notification is missing diagnostics"))?;
    let diagnostic_count = values.len();
    let diagnostics = values
        .iter()
        .take(MAX_DIAGNOSTICS)
        .map(parse_diagnostic)
        .collect::<Result<Vec<_>>>()?;

    Ok(Some(DiagnosticReport {
        document_version,
        published_version,
        diagnostic_count,
        diagnostics,
    }))
}

fn parse_diagnostic(value: &Value) -> Result<RustDiagnostic> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("diagnostic is not an object"))?;
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("diagnostic is missing message"))?;
    let range = object
        .get("range")
        .ok_or_else(|| anyhow!("diagnostic is missing range"))?;
    let code = object.get("code").and_then(render_code);
    let source = object
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_owned);

    Ok(RustDiagnostic {
        severity: severity_name(object.get("severity")),
        code,
        source,
        message: normalize_message(message),
        range: parse_range(range)?,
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

fn render_code(value: &Value) -> Option<String> {
    match value {
        Value::String(code) => Some(code.clone()),
        Value::Number(code) => Some(code.to_string()),
        _ => None,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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

        let report = parse_publish_diagnostics(&notification, "file:///workspace/src/lib.rs", 2)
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
            let report = parse_publish_diagnostics(&notification, uri, 1)
                .unwrap()
                .unwrap();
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
            parse_publish_diagnostics(
                &json!({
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
        let report = parse_publish_diagnostics(&notification, "doc", 1)
            .unwrap()
            .unwrap();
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
            assert_eq!(parse_diagnostic(&diagnostic).unwrap().message, expected);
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
        let report = parse_publish_diagnostics(&notification, id, 1)
            .unwrap()
            .unwrap();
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
            parse_publish_diagnostics(&other, "file:///wanted.rs", 1)
                .expect("notification")
                .is_none()
        );

        let stale = json!({
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": "file:///wanted.rs", "version": 1, "diagnostics": [] }
        });
        assert!(
            parse_publish_diagnostics(&stale, "file:///wanted.rs", 2)
                .expect("notification")
                .is_none()
        );
    }
}
