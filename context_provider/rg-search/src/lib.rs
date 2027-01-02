//! Ripgrep implementations of the tool and context-provider contracts.

use std::borrow::Cow;
use std::{
    io::{BufRead, BufReader},
    path::{Component, Path, PathBuf},
    process::{ChildStdout, Command, Stdio},
    time::Duration,
};

use proteus_contracts::{
    domain::{ConfigField, ConfigValueSchema, ContextChunk, ModuleConfigSchema, SearchQuery},
    process_module::{ModuleRegistry, ProcessModuleError},
};
#[cfg(test)]
use serde_json::Value;
use serde_json::json;

#[cfg(target_os = "linux")]
mod archive;
mod match_wire;
mod provider;
mod tool;
const MATCH_LINE_MAX_CHARS: usize = 2_000;
const OMITTED_MATCH_LINE: &str = "[Omitted long matching line]";
const RG_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(test)]
fn run_rg(query: SearchQuery) -> Result<Vec<ContextChunk>, String> {
    run_rg_cancellable(query, || Ok(false))
}

fn run_rg_cancellable(
    query: SearchQuery,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> Result<Vec<ContextChunk>, String> {
    run_rg_cancellable_into(query, cancelled, read_rg_matches)
}

fn run_rg_cancellable_into<T: Default + Send + 'static>(
    mut query: SearchQuery,
    cancelled: impl Fn() -> std::io::Result<bool>,
    read: impl FnOnce(BufReader<ChildStdout>, &SearchQuery) -> std::io::Result<(T, bool)>
        + Send
        + 'static,
) -> Result<T, String> {
    if query.text.trim().is_empty() || query.max_results == 0 {
        return Ok(T::default());
    }

    let command = prepare_rg_command(&mut query);
    match run_rg_limited_into(command, query, RG_TIMEOUT, cancelled, read) {
        Ok(chunks) => Ok(chunks),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err("ripgrep executable 'rg' was not found in PATH".to_owned())
        }
        Err(error) => Err(format!("failed to run ripgrep: {error}")),
    }
}

fn prepare_rg_command(query: &mut SearchQuery) -> Command {
    let (command, universal_prefix) = build_rg_command(query);
    if universal_prefix {
        // The root walk actually reached a literal prefix that normalizes
        // to empty, so the admitted OR predicate matches every path.
        // Keep the list length (and allocation) to preserve the existing
        // per-path verdict cache policy. Only the first predicate need run.
        query.starts_with[0].clear();
    }
    command
}

fn build_rg_command(query: &SearchQuery) -> (Command, bool) {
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
    let (roots, universal_prefix) = search_roots(query);
    for root in roots {
        command.arg(root);
    }
    command.current_dir(&query.cwd).stdin(Stdio::null());
    (command, universal_prefix)
}

#[cfg(test)]
std::thread_local! {
    static ROOT_DIR_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn existing_search_directory(cwd: &Path, root: &Path) -> bool {
    #[cfg(test)]
    ROOT_DIR_PROBES.update(|probes| probes + 1);
    cwd.join(root).is_dir()
}

#[cfg(test)]
#[test]
fn workspace_root_makes_later_candidate_directory_probes_unnecessary() {
    let cwd = std::env::current_dir().unwrap();
    let mut prefixes = vec!["./".to_owned()];
    prefixes.extend((0..4096).map(|i| format!("src/file-{i}.rs")));
    let query = SearchQuery::new("needle", cwd, 10).with_path_filters(prefixes, [".rs"]);
    ROOT_DIR_PROBES.set(0);
    let (command, _) = build_rg_command(&query);
    assert_eq!(command.get_args().last(), Some(std::ffi::OsStr::new(".")));
    assert!(query.matches_path("tests/shared.rs"));
    assert!(!query.matches_path("tests/shared.md"));
    eprintln!("redundant root directory probes: {}", ROOT_DIR_PROBES.get());
    assert_eq!(ROOT_DIR_PROBES.get(), 0);
}

fn search_roots(query: &SearchQuery) -> (Vec<PathBuf>, bool) {
    let candidates = query.starts_with.iter().filter_map(|prefix| {
        let (path, universal_prefix) = safe_relative_root(prefix)?;
        // A prefix is a predicate, not necessarily an existing path.
        // Only a trailing slash permits narrowing to that directory;
        // otherwise siblings with the same filename prefix also match.
        let mut root = if prefix.ends_with('/') {
            path.as_path()
        } else {
            path.parent()?
        };
        while !root.as_os_str().is_empty()
            && root != Path::new(".")
            && !existing_search_directory(&query.cwd, root)
        {
            root = root.parent()?;
        }
        let root = if root.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            root.to_path_buf()
        };
        Some((root, universal_prefix))
    });
    let mut roots = std::collections::BTreeSet::new();
    for (root, universal_prefix) in candidates {
        // All subsequent advisory roots are already covered. Only an
        // actual empty-normalizing prefix certifies the literal OR filter,
        // not an ordinary prefix whose advisory parent is the workspace.
        if root == Path::new(".") {
            return (vec![root], universal_prefix);
        }
        roots.insert(root);
    }
    if roots.is_empty() {
        return (vec![PathBuf::from(".")], false);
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
    (selected, false)
}

fn safe_relative_root(prefix: &str) -> Option<(PathBuf, bool)> {
    let prefix = prefix.trim_start_matches("./");
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Some((PathBuf::from("."), prefix.is_empty()));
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
    Some((path.to_path_buf(), false))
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

#[cfg(test)]
fn run_rg_limited(
    command: Command,
    query: SearchQuery,
    timeout: Duration,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> std::io::Result<Vec<ContextChunk>> {
    run_rg_limited_into(command, query, timeout, cancelled, read_rg_matches)
}

fn run_rg_limited_into<T: Default + Send + 'static>(
    command: Command,
    query: SearchQuery,
    timeout: Duration,
    cancelled: impl Fn() -> std::io::Result<bool>,
    read: impl FnOnce(BufReader<ChildStdout>, &SearchQuery) -> std::io::Result<(T, bool)>
        + Send
        + 'static,
) -> std::io::Result<T> {
    if query.max_results == 0 {
        return Ok(T::default());
    }
    rg_capture::capture_cancellable(command, timeout, "rg", cancelled, move |reader| {
        read(reader, &query)
    })
}

#[cfg(test)]
std::thread_local! {
    static PATH_FILTER_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn search_path_matches(query: &SearchQuery, path: &str) -> bool {
    #[cfg(test)]
    PATH_FILTER_CHECKS.with(|checks| checks.set(checks.get() + 1));
    query.matches_path(path)
}

fn read_rg_matches(
    reader: impl BufRead,
    query: &SearchQuery,
) -> std::io::Result<(Vec<ContextChunk>, bool)> {
    read_rg_matches_into(reader, query, Vec::new(), |chunks, matched| {
        chunks.push(matched.into_chunk());
    })
}

fn read_rg_matches_into<T>(
    reader: impl BufRead,
    query: &SearchQuery,
    mut rows: T,
    mut push: impl for<'a> FnMut(&mut T, AdmittedMatch<'a>),
) -> std::io::Result<(T, bool)> {
    // rg commonly emits a run of matches for the same file. For a large
    // filter list, remember one verdict per search rather than re-evaluating
    // every predicate in that run. Short lists need no cache allocation.
    let cache_paths = query
        .starts_with
        .len()
        .saturating_add(query.ends_with.len())
        >= 8;
    let mut previous_path: Option<(String, bool)> = None;
    // Limit scratch retained between reads, not the line being read.
    let count = rg_capture::visit_bounded_lines(reader, query.max_results, 8 * 1024, |line| {
        let Some(matched) = parse_admitted_match(line, |path| {
            if cache_paths && path.len() <= 4096 {
                if let Some((previous, matched)) = &previous_path
                    && previous == path
                {
                    return *matched;
                }
                let matched = search_path_matches(query, path);
                let slot = previous_path.get_or_insert_with(|| (String::new(), false));
                slot.0.clear();
                slot.0.push_str(path);
                slot.1 = matched;
                return matched;
            }
            search_path_matches(query, path)
        }) else {
            return false;
        };
        push(&mut rows, matched);
        true
    })?;
    Ok((rows, count != 0 && count == query.max_results))
}

#[cfg(test)]
fn parse_rg_match(line: &str, matches_path: impl FnOnce(&str) -> bool) -> Option<ContextChunk> {
    parse_admitted_match(line, matches_path).map(AdmittedMatch::into_chunk)
}

fn parse_admitted_match(
    line: &str,
    matches_path: impl FnOnce(&str) -> bool,
) -> Option<AdmittedMatch<'_>> {
    let matched = match_wire::project(line).ok()??;
    admit_rg_match(
        matched.path,
        matched.line_number,
        matched.text,
        matches_path,
    )
}

// Full JSON reference, used only by parity tests.
#[cfg(test)]
fn project_rg_match(
    mut event: Value,
    matches_path: impl FnOnce(&str) -> bool,
) -> Option<ContextChunk> {
    if event.get("type")?.as_str()? != "match" {
        return None;
    }
    let data = event.get_mut("data")?;
    let Value::String(path) = data.get_mut("path")?.get_mut("text")?.take() else {
        return None;
    };
    let line_number = data.get("line_number")?.as_u64()?;
    let Value::String(content) = data.get_mut("lines")?.get_mut("text")?.take() else {
        return None;
    };
    build_rg_match(path.into(), line_number, content.into(), matches_path)
}

#[cfg(test)]
fn build_rg_match(
    path: Cow<'_, str>,
    line_number: u64,
    content: Cow<'_, str>,
    matches_path: impl FnOnce(&str) -> bool,
) -> Option<ContextChunk> {
    admit_rg_match(path, line_number, content, matches_path).map(AdmittedMatch::into_chunk)
}

// Keep the accepted path and text in their original decoder ownership until
// the consumer decides whether it needs a new path owner.
struct AdmittedMatch<'a> {
    path: Cow<'a, str>,
    prefix: usize,
    line_number: u64,
    text: Cow<'a, str>,
}

impl AdmittedMatch<'_> {
    fn into_chunk(self) -> ContextChunk {
        let content = own_rg_content(self.text);
        let path = own_rg_path(self.path, self.prefix);
        ContextChunk::new("rg", content)
            .with_path(path.into())
            .with_metadata(json!({ "line": self.line_number }))
    }
}

fn admit_rg_match<'a>(
    path: Cow<'a, str>,
    line_number: u64,
    content: Cow<'a, str>,
    matches_path: impl FnOnce(&str) -> bool,
) -> Option<AdmittedMatch<'a>> {
    let normalized = normalize_rg_path(&path);
    if !matches_path(normalized) {
        return None;
    }
    let prefix = path.len() - normalized.len();
    Some(AdmittedMatch {
        path,
        prefix,
        line_number,
        text: content,
    })
}

fn own_rg_content(content: Cow<'_, str>) -> String {
    let trimmed = content.trim_end_matches(['\n', '\r']);
    // A UTF-8 string cannot have more scalars than bytes. Only long byte
    // strings need the full character-boundary check.
    if trimmed.len() > MATCH_LINE_MAX_CHARS
        && trimmed.chars().nth(MATCH_LINE_MAX_CHARS).is_some()
    {
        drop(content);
        OMITTED_MATCH_LINE.to_owned()
    } else {
        let trimmed_len = trimmed.len();
        match content {
            Cow::Borrowed(_) => trimmed.to_owned(),
            Cow::Owned(mut text) => {
                text.truncate(trimmed_len);
                // Reuse a decoded string after stripping a normal LF/CRLF.
                if text.capacity() - text.len() > 2 {
                    text.into_boxed_str().into_string()
                } else {
                    text
                }
            }
        }
    }
}

fn own_rg_path(path: Cow<'_, str>, prefix: usize) -> String {
    match path {
        Cow::Borrowed(path) => path[prefix..].to_owned(),
        Cow::Owned(mut path) => {
            if prefix != 0 {
                drop(path.drain(..prefix));
            }
            path
        }
    }
}

#[test]
fn rg_match_limit_still_counts_scalars_after_trimming_line_endings() {
    for unit in ["a", "é", "я", "漢", "🦀"] {
        for count in [
            MATCH_LINE_MAX_CHARS - 1,
            MATCH_LINE_MAX_CHARS,
            MATCH_LINE_MAX_CHARS + 1,
        ] {
            let body = unit.repeat(count);
            let expected = if count <= MATCH_LINE_MAX_CHARS {
                body.as_str()
            } else {
                OMITTED_MATCH_LINE
            };
            let line = json!({
                "type": "match",
                "data": {
                    "path": {"text": "./src/пример.rs"},
                    "line_number": 11,
                    "lines": {"text": format!("{body}\r\n")}
                }
            })
            .to_string();
            let chunk = parse_rg_match(&line, |_| true).unwrap();
            assert_eq!(chunk.content, expected, "{unit:?} × {count}");
        }
    }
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
