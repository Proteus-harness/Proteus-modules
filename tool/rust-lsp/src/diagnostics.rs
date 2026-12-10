use std::{fmt::Write as _, path::Path};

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
    returned_diagnostics: usize,
    truncated: bool,
    diagnostics: Vec<RustDiagnostic>,
}

impl RustDiagnostic {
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
        // One reusable candidate line keeps the whole-line output bound.
        let mut line = String::new();
        for diagnostic in &self.diagnostics {
            line.clear();
            line.push_str(diagnostic.severity);
            if let Some(code) = display_label(diagnostic.code.as_deref()) {
                write!(line, "[{code}]").expect("writing to a String");
            }
            write!(
                line,
                " {}:{}:{}-{}:{}",
                path.display(),
                diagnostic.range.start.line + 1,
                diagnostic.range.start.character + 1,
                diagnostic.range.end.line + 1,
                diagnostic.range.end.character + 1,
            )
            .expect("writing to a String");
            if let Some(source) = display_label(diagnostic.source.as_deref()) {
                write!(line, " ({source})").expect("writing to a String");
            }
            writeln!(line, ": {}", diagnostic.message).expect("writing to a String");
            if output.len().saturating_add(line.len()) > MAX_OUTPUT_BYTES {
                break;
            }
            output.push_str(&line);
            rendered += 1;
        }
        drop(line);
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
        let mut metadata = json!({
            "tool": "lsp_diagnostics",
            "language": "rust",
            "server": "rust-analyzer",
            "path": path,
            "uri": uri,
            "document_version": self.document_version,
            "published_version": self.published_version,
            "diagnostic_count": self.diagnostic_count,
            "returned_diagnostics": self.returned_diagnostics,
            "truncated": self.truncated,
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
    let returned_diagnostics = diagnostics.len();

    Ok(Some(DiagnosticReport {
        document_version,
        published_version,
        diagnostic_count,
        returned_diagnostics,
        truncated: returned_diagnostics < diagnostic_count,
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

fn normalize_message(message: &str) -> String {
    let mut output = String::new();
    for word in message.split_whitespace() {
        if !output.is_empty() && output.len() < MAX_MESSAGE_BYTES {
            output.push(' ');
        }
        let remaining = MAX_MESSAGE_BYTES - output.len();
        if word.len() > remaining {
            output.push_str(&word[..word.floor_char_boundary(remaining)]);
            output.push_str("...");
            break;
        }
        output.push_str(word);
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
