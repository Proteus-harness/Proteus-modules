//! Ripgrep implementations of the tool and context-provider contracts.

use std::{
    io::BufRead,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use proteus_contracts::{
    domain::{ConfigField, ConfigValueSchema, ContextChunk, ModuleConfigSchema, SearchQuery},
    process_module::{ModuleRegistry, ProcessModuleError},
};
use serde_json::{Value, json};

#[cfg(target_os = "linux")]
mod archive;
mod provider;
mod tool;
const RG_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(test)]
fn run_rg(query: SearchQuery) -> Result<Vec<ContextChunk>, String> {
    run_rg_cancellable(query, || Ok(false))
}

fn run_rg_cancellable(
    query: SearchQuery,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> Result<Vec<ContextChunk>, String> {
    if query.text.trim().is_empty() || query.max_results == 0 {
        return Ok(Vec::new());
    }

    let command = build_rg_command(&query);
    match run_rg_limited(command, query, RG_TIMEOUT, cancelled) {
        Ok(chunks) => Ok(chunks),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err("ripgrep executable 'rg' was not found in PATH".to_owned())
        }
        Err(error) => Err(format!("failed to run ripgrep: {error}")),
    }
}

fn build_rg_command(query: &SearchQuery) -> Command {
    let mut command = Command::new("rg");
    command.arg("--json").arg("--max-filesize").arg("1M");
    // All suffixes form an OR predicate. If any literal cannot be narrowed
    // safely with a glob, scan all candidates and retain the exact postfilter.
    if let Some(globs) = query
        .ends_with
        .iter()
        .map(|suffix| suffix_glob(suffix))
        .collect::<Option<Vec<_>>>()
    {
        for glob in globs {
            command.arg("--glob").arg(glob);
        }
    }
    command.arg("--").arg(&query.text);
    for root in search_roots(query) {
        command.arg(root);
    }
    command.current_dir(&query.cwd).stdin(Stdio::null());
    command
}

fn search_roots(query: &SearchQuery) -> Vec<PathBuf> {
    let roots = query
        .starts_with
        .iter()
        .filter_map(|prefix| {
            let path = safe_relative_root(prefix)?;
            // A prefix is a predicate, not necessarily an existing path.
            // Only a trailing slash permits narrowing to that directory;
            // otherwise siblings with the same filename prefix also match.
            let mut root = if prefix.ends_with('/') {
                path.as_path()
            } else {
                path.parent()?
            };
            while !root.as_os_str().is_empty() && !query.cwd.join(root).is_dir() {
                root = root.parent()?;
            }
            Some(if root.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                root.to_path_buf()
            })
        })
        .collect::<std::collections::BTreeSet<_>>();
    if roots.is_empty() || roots.contains(Path::new(".")) {
        return vec![PathBuf::from(".")];
    }
    // Paths sort by component: all descendants of a retained root precede
    // the next sibling. Only the last retained root can cover this candidate.
    let mut selected = Vec::new();
    for root in roots {
        if selected
            .last()
            .is_none_or(|parent| !root.starts_with(parent))
        {
            selected.push(root);
        }
    }
    selected
}

fn safe_relative_root(prefix: &str) -> Option<PathBuf> {
    let trimmed = prefix.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Some(PathBuf::from("."));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return None;
    }
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return None;
    }
    Some(path.to_path_buf())
}

fn suffix_glob(suffix: &str) -> Option<String> {
    if suffix.is_empty()
        || suffix.contains("..")
        || suffix.contains('/')
        || suffix
            .chars()
            .any(|character| matches!(character, '*' | '?' | '[' | ']' | '{' | '}' | '\\'))
    {
        return None;
    }
    Some(format!("*{suffix}"))
}

fn run_rg_limited(
    command: Command,
    query: SearchQuery,
    timeout: Duration,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> std::io::Result<Vec<ContextChunk>> {
    if query.max_results == 0 {
        return Ok(Vec::new());
    }
    rg_capture::capture_cancellable(command, timeout, "rg", cancelled, move |reader| {
        read_rg_matches(reader, &query)
    })
}

fn read_rg_matches(
    mut reader: impl BufRead,
    query: &SearchQuery,
) -> std::io::Result<(Vec<ContextChunk>, bool)> {
    let mut chunks = Vec::new();
    if query.max_results == 0 {
        return Ok((chunks, false));
    }
    let mut line = String::new();
    loop {
        // Limit scratch retained between reads, not the line being read.
        if line.capacity() > 8 * 1024 {
            line = String::new();
        } else {
            line.clear();
        }
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        let Some(chunk) = parse_rg_match(&line, |path| query.matches_path(path)) else {
            continue;
        };
        chunks.push(chunk);
        if chunks.len() >= query.max_results {
            return Ok((chunks, true));
        }
    }
    Ok((chunks, false))
}

fn parse_rg_match(line: &str, matches_path: impl FnOnce(&str) -> bool) -> Option<ContextChunk> {
    let mut event: Value = serde_json::from_str(line).ok()?;
    if event.get("type")?.as_str()? != "match" {
        return None;
    }
    let data = event.get_mut("data")?;
    let Value::String(mut path) = data.get_mut("path")?.get_mut("text")?.take() else {
        return None;
    };
    let normalized = normalize_rg_path(&path);
    // Apply the same path filter before accessing the rest of the match.
    if !matches_path(normalized) {
        return None;
    }
    let prefix = path.len() - normalized.len();
    let line_number = data.get("line_number")?.as_u64()?;
    let Value::String(mut content) = data.get_mut("lines")?.get_mut("text")?.take() else {
        return None;
    };
    // The output no longer needs the other JSON fields, such as submatches.
    drop(event);
    let trimmed = content.trim_end_matches(['\n', '\r']);
    let content = if trimmed.chars().nth(2000).is_some() {
        drop(content);
        "[Omitted long matching line]".to_owned()
    } else {
        content.truncate(trimmed.len());
        // Reuse the allocation after stripping a normal LF/CRLF, but never
        // retain more than two unused bytes in the returned content.
        if content.capacity() - content.len() > 2 {
            content.into_boxed_str().into_string()
        } else {
            content
        }
    };
    if prefix != 0 {
        drop(path.drain(..prefix));
    }
    Some(
        ContextChunk::new("rg", content)
            .with_path(path.into())
            .with_metadata(json!({ "line": line_number })),
    )
}

fn normalize_rg_path(path: &str) -> &str {
    path.strip_prefix("./").unwrap_or(path)
}

pub fn config_schema() -> ModuleConfigSchema {
    ModuleConfigSchema {
        fields: vec![
            ConfigField::new(
                "project_archive",
                "Поиск по архиву проекта",
                "Разрешить поиск текста в блоках прошлых и текущих сессий этого проекта на Linux.",
                ConfigValueSchema::Boolean {},
            )
            .advanced()
            .with_default(false),
        ],
    }
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let search = tool::SearchTool::configured(registry.module_config())?;
    registry.register_tool(Box::new(search))?;
    registry.register_context_provider("rg_search".into(), Box::new(provider::SearchProvider))
}

#[cfg(test)]
mod tests;
