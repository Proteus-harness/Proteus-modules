//! Direct `apply_patch` process tool.
//!
//! Applies the internal line-based
//! patch format inside the workspace passed by the host.

use std::path::{Path, PathBuf};

use proteus_contracts::process_module::{ModuleRegistry, ProcessModuleError};

mod tool;
mod transaction;

fn apply_patch(input: &str, workspace_root: &Path) -> Result<String, String> {
    let operations = parse_patch(input)?;
    if operations.is_empty() {
        return Err("patch must contain at least one operation".to_owned());
    }

    let summaries = transaction::apply_operations(operations, workspace_root)?;

    Ok(summaries.join("; "))
}

#[derive(Debug)]
enum PatchOperation<'a> {
    Add {
        path: PathBuf,
        content: AddedText<'a>,
    },
    Update {
        path: PathBuf,
        move_to: Option<PathBuf>,
        hunks: Vec<Hunk<'a>>,
        no_newline_at_eof: bool,
    },
    Delete {
        path: PathBuf,
    },
}

#[derive(Debug)]
struct Hunk<'a> {
    lines: Vec<HunkLine<'a>>,
}

/// A syntax-checked row borrowed from the request's patch text. The
/// synchronous planner retains the request until all hunks have been applied.
#[derive(Debug)]
enum HunkLine<'a> {
    Context(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

/// A fully validated run of '+' lines. Borrow the original patch bytes
/// through planning; materialize the LF file body only once when applying.
#[derive(Debug)]
struct AddedText<'a> {
    raw: &'a str,
    bytes: usize,
}

impl AddedText<'_> {
    fn render(&self) -> String {
        let mut text = String::with_capacity(self.bytes);
        for raw in self.raw.split_inclusive('\n') {
            let line = patch_line(raw);
            text.push_str(line.strip_prefix('+').expect("add line was validated"));
            text.push('\n');
        }
        text
    }
}

struct PatchParser<'a> {
    input: &'a str,
    lines: std::iter::Peekable<std::str::SplitInclusive<'a, char>>,
    offset: usize,
}

impl<'a> PatchParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            lines: input.split_inclusive('\n').peekable(),
            offset: 0,
        }
    }

    fn next(&mut self) -> Option<&'a str> {
        let raw = self.lines.next()?;
        self.offset += raw.len();
        Some(patch_line(raw))
    }

    fn peek(&mut self) -> Option<&'a str> {
        self.lines.peek().copied().map(patch_line)
    }
}

fn patch_line(raw: &str) -> &str {
    // str::lines strips a CRLF delimiter (not a lone CR) and the legacy
    // direct parser then strips one further trailing CR.
    let line = match raw.strip_suffix('\n') {
        Some(line) => line.strip_suffix('\r').unwrap_or(line),
        None => raw,
    };
    line.strip_suffix('\r').unwrap_or(line)
}

fn parse_patch(input: &str) -> Result<Vec<PatchOperation<'_>>, String> {
    let mut parser = PatchParser::new(input);
    match parser.next() {
        Some("*** Begin Patch") => {}
        Some(line) => {
            return Err(format!(
                "patch must start with '*** Begin Patch', got: {line}"
            ));
        }
        None => return Err("patch must not be empty".to_owned()),
    }

    let mut operations = Vec::new();
    loop {
        match parser.peek() {
            Some("*** End Patch") => {
                parser.next();
                break;
            }
            Some(line) if line.starts_with("*** Add File: ") => {
                let path = parser
                    .next()
                    .and_then(|line| line.strip_prefix("*** Add File: "))
                    .ok_or_else(|| "failed to parse add file header".to_owned())?;
                operations.push(parse_add_file(&mut parser, path)?);
            }
            Some(line) if line.starts_with("*** Update File: ") => {
                let path = parser
                    .next()
                    .and_then(|line| line.strip_prefix("*** Update File: "))
                    .ok_or_else(|| "failed to parse update file header".to_owned())?;
                operations.push(parse_update_file(&mut parser, path)?);
            }
            Some(line) if line.starts_with("*** Delete File: ") => {
                let path = parser
                    .next()
                    .and_then(|line| line.strip_prefix("*** Delete File: "))
                    .ok_or_else(|| "failed to parse delete file header".to_owned())?;
                operations.push(PatchOperation::Delete {
                    path: parse_patch_path(path)?,
                });
            }
            Some(line) => return Err(format!("unsupported patch header: {line}")),
            None => return Err("patch missing '*** End Patch'".to_owned()),
        }
    }

    while let Some(line) = parser.peek() {
        if !line.is_empty() {
            return Err(format!("unexpected content after '*** End Patch': {line}"));
        }
        parser.next();
    }

    Ok(operations)
}

fn parse_add_file<'a>(
    parser: &mut PatchParser<'a>,
    path: &str,
) -> Result<PatchOperation<'a>, String> {
    let start = parser.offset;
    let mut bytes = 0;
    while let Some(line) = parser.peek() {
        if line == "*** End Patch" || is_file_header(line) {
            break;
        }
        let Some(content) = line.strip_prefix('+') else {
            return Err("add file lines must start with '+'".to_owned());
        };
        // Each output LF replaces the '+' byte or a delimiter in the
        // validated span, so this can never exceed the input byte length.
        bytes += content.len() + 1;
        parser.next();
    }

    if bytes == 0 {
        return Err("add file requires at least one '+' line".to_owned());
    }

    Ok(PatchOperation::Add {
        path: parse_patch_path(path)?,
        content: AddedText {
            raw: &parser.input[start..parser.offset],
            bytes,
        },
    })
}

fn parse_update_file<'a>(
    parser: &mut PatchParser<'a>,
    path: &str,
) -> Result<PatchOperation<'a>, String> {
    let mut move_to = None;
    if let Some(line) = parser.peek()
        && let Some(target) = line.strip_prefix("*** Move to: ")
    {
        parser.next();
        move_to = Some(parse_patch_path(target)?);
    }

    let mut hunks = Vec::new();
    let mut no_newline_at_eof = false;
    while let Some(line) = parser.peek() {
        if line == "*** End Patch" || is_file_header(line) {
            break;
        }
        if line == "*** End of File" {
            no_newline_at_eof = true;
            parser.next();
            continue;
        }
        if line == "@@" {
            parser.next();
            hunks.push(parse_hunk(parser)?);
            continue;
        }
        if line.starts_with("@@") {
            return Err(format!(
                "non-bare update hunk headers are unsupported; use bare '@@', got: {line}"
            ));
        }
        return Err(format!("expected '@@' or next patch header, got: {line}"));
    }

    if hunks.is_empty() && move_to.is_none() {
        return Err("update file requires at least one hunk or a move target".to_owned());
    }

    Ok(PatchOperation::Update {
        path: parse_patch_path(path)?,
        move_to,
        hunks,
        no_newline_at_eof,
    })
}

fn parse_hunk<'a>(parser: &mut PatchParser<'a>) -> Result<Hunk<'a>, String> {
    let mut lines = Vec::new();
    while let Some(line) = parser.peek() {
        if line.starts_with("@@")
            || line == "*** End Patch"
            || line == "*** End of File"
            || is_file_header(line)
        {
            break;
        }

        parser.next();
        let mut chars = line.chars();
        let prefix = chars
            .next()
            .ok_or_else(|| "empty line inside update hunk".to_owned())?;
        let text = chars.as_str();
        match prefix {
            ' ' => lines.push(HunkLine::Context(text)),
            '-' => lines.push(HunkLine::Remove(text)),
            '+' => lines.push(HunkLine::Add(text)),
            _ => return Err(format!("unsupported update hunk line: {line}")),
        }
    }

    if lines.is_empty() {
        return Err("update hunk must not be empty".to_owned());
    }

    Ok(Hunk { lines })
}

fn is_file_header(line: &str) -> bool {
    line.starts_with("*** Add File: ")
        || line.starts_with("*** Update File: ")
        || line.starts_with("*** Delete File: ")
}

fn parse_patch_path(path: &str) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("patch path must not be empty".to_owned());
    }
    Ok(PathBuf::from(trimmed))
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    registry.register_tool(Box::new(tool::ApplyPatchTool))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod edit_allocations;
