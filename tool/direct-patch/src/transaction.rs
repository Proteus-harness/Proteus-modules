use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use super::{Hunk, HunkLine, PatchOperation};

mod commit;

pub(super) struct FileVersion {
    content: String,
    permissions: Option<fs::Permissions>,
}

pub(super) struct PlannedPath {
    original: Option<FileVersion>,
    current: CurrentVersion,
}

enum CurrentVersion {
    Original,
    Written(FileVersion),
    Removed,
}

impl PlannedPath {
    fn current(&self) -> Option<&FileVersion> {
        match &self.current {
            CurrentVersion::Original => self.original.as_ref(),
            CurrentVersion::Written(version) => Some(version),
            CurrentVersion::Removed => None,
        }
    }
}

struct PatchPlan {
    workspace: PathBuf,
    paths: BTreeMap<PathBuf, PlannedPath>,
    summaries: Vec<String>,
}

pub(super) fn apply_operations(
    operations: Vec<PatchOperation<'_>>,
    workspace_root: &Path,
) -> Result<Vec<String>, String> {
    let workspace = fs::canonicalize(workspace_root).map_err(|error| {
        format!(
            "failed to canonicalize cwd {}: {error}",
            workspace_root.display()
        )
    })?;
    let mut plan = PatchPlan {
        workspace,
        paths: BTreeMap::new(),
        summaries: Vec::with_capacity(operations.len()),
    };
    for operation in operations {
        plan.apply(operation)?;
    }
    plan.commit()?;
    Ok(plan.summaries)
}

impl PatchPlan {
    fn apply(&mut self, operation: PatchOperation<'_>) -> Result<(), String> {
        let summary = match operation {
            PatchOperation::Add { path, content } => {
                let target = self.resolve(&path)?;
                if self.current(&target)?.is_some() {
                    return Err(format!(
                        "cannot add file that already exists: {}",
                        path.display()
                    ));
                }
                self.set_current(
                    target,
                    Some(FileVersion {
                        content: content.render(),
                        permissions: None,
                    }),
                );
                format!("added {}", path.display())
            }
            PatchOperation::Update {
                path,
                move_to,
                hunks,
                no_newline_at_eof,
            } => {
                let source = self.resolve(&path)?;
                let current = self
                    .current(&source)?
                    .ok_or_else(|| format!("cannot update missing file: {}", path.display()))?;
                let updated = FileVersion {
                    content: apply_hunks(&current.content, &hunks, no_newline_at_eof)?,
                    permissions: current.permissions.clone(),
                };

                if let Some(move_to) = move_to {
                    let destination = self.resolve(&move_to)?;
                    if destination == source {
                        self.set_current(source, Some(updated));
                        format!("updated {}", path.display())
                    } else if self.current(&destination)?.is_some() {
                        return Err(format!("move target already exists: {}", move_to.display()));
                    } else {
                        self.set_current(source, None);
                        self.set_current(destination, Some(updated));
                        format!(
                            "updated {} and moved to {}",
                            path.display(),
                            move_to.display()
                        )
                    }
                } else {
                    self.set_current(source, Some(updated));
                    format!("updated {}", path.display())
                }
            }
            PatchOperation::Delete { path } => {
                let target = self.resolve(&path)?;
                if self.current(&target)?.is_none() {
                    return Err(format!("cannot delete missing file: {}", path.display()));
                }
                self.set_current(target, None);
                format!("deleted {}", path.display())
            }
        };
        self.summaries.push(summary);
        Ok(())
    }

    fn resolve(&mut self, relative: &Path) -> Result<PathBuf, String> {
        let target = checked_target_path(&self.workspace, relative)?;
        if !self.paths.contains_key(&target) {
            let original = read_file_version(&target)?;
            self.paths.insert(
                target.clone(),
                PlannedPath {
                    current: CurrentVersion::Original,
                    original,
                },
            );
        }
        Ok(target)
    }

    fn current(&self, target: &Path) -> Result<Option<&FileVersion>, String> {
        self.paths
            .get(target)
            .map(PlannedPath::current)
            .ok_or_else(|| format!("unresolved patch path: {}", target.display()))
    }

    fn set_current(&mut self, target: PathBuf, current: Option<FileVersion>) {
        let version = match current {
            Some(file) => CurrentVersion::Written(file),
            None => CurrentVersion::Removed,
        };
        self.paths
            .get_mut(&target)
            .expect("patch path is resolved before mutation")
            .current = version;
    }

    fn commit(&self) -> Result<(), String> {
        commit::commit(&self.workspace, &self.paths)
    }
}

pub(super) fn read_file_version(path: &Path) -> Result<Option<FileVersion>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("failed to inspect {}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing to operate on symlink path: {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!("patch target is not a file: {}", path.display()));
    }
    let content = fs::read_to_string(path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    Ok(Some(FileVersion {
        content,
        permissions: Some(metadata.permissions()),
    }))
}

pub(super) fn checked_target_path(workspace: &Path, path: &Path) -> Result<PathBuf, String> {
    let clean = clean_relative_path(path)?;
    let target = workspace.join(&clean);
    let mut current = workspace.to_path_buf();
    if let Some(parent) = clean.parent() {
        for component in parent.components() {
            let Component::Normal(part) = component else {
                return Err(format!("path escapes workspace: {}", path.display()));
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(format!(
                        "refusing to operate through symlink: {}",
                        current.display()
                    ));
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(format!(
                        "path parent is not a directory: {}",
                        current.display()
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("failed to inspect {}: {error}", current.display()));
                }
            }
        }
    }
    if let Ok(metadata) = fs::symlink_metadata(&target)
        && metadata.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to operate on symlink path: {}",
            path.display()
        ));
    }
    Ok(target)
}

fn clean_relative_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Err(format!(
            "absolute patch paths are not allowed: {}",
            path.display()
        ));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("path escapes workspace: {}", path.display()));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "absolute patch paths are not allowed: {}",
                    path.display()
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("patch path must not be empty".to_owned());
    }
    Ok(clean)
}

fn source_line_ending(source: &str) -> &'static str {
    // One bare LF already disproves uniform CRLF. Project files normally
    // have an early line boundary; don't search their entire body for a CR.
    // Keep the existing classifier for long first lines and CRLF candidates.
    let bytes = source.as_bytes();
    if bytes.len() >= 8 * 1024
        && let Some(first) = memchr::memchr(b'\n', &bytes[..256])
        && (first == 0 || bytes[first - 1] != b'\r')
    {
        return "\n";
    }
    if source.contains("\r\n")
        && source
            .split_inclusive('\n')
            .all(|line| !line.ends_with('\n') || line.ends_with("\r\n"))
    {
        "\r\n"
    } else {
        "\n"
    }
}

fn apply_hunks(
    original: &str,
    hunks: &[Hunk<'_>],
    no_newline_at_eof: bool,
) -> Result<String, String> {
    let line_ending = source_line_ending(original);
    let trailing_newline = original.ends_with(line_ending) && !no_newline_at_eof;
    let mut spans = Vec::new();
    let mut source = original;
    for hunk in hunks {
        // The previous cursor was after the inserted lines, so the only
        // eligible matches are in the as-yet untouched source suffix. Keep
        // one borrowed span for each untouched region, not every source line.
        let (start, end) = find_hunk(source, hunk, line_ending)?;
        if start != 0 {
            spans.push(&source[..start - line_ending.len()]);
        }
        spans.extend(hunk.lines.iter().filter_map(|line| match line {
            HunkLine::Context(text) | HunkLine::Add(text) => Some(*text),
            HunkLine::Remove(_) => None,
        }));
        source = &source[end..];
    }
    if !source.is_empty() {
        spans.push(source.strip_suffix(line_ending).unwrap_or(source));
    }
    Ok(render_text(&spans, trailing_newline, line_ending))
}

fn find_hunk(source: &str, hunk: &Hunk<'_>, ending: &str) -> Result<(usize, usize), String> {
    let mut old = hunk.lines.iter().filter_map(|line| match line {
        HunkLine::Context(text) | HunkLine::Remove(text) => Some(*text),
        HunkLine::Add(_) => None,
    });
    let Some(first) = old.next() else {
        return Err("update hunk must include at least one context or removed line".to_owned());
    };
    let missing = || "failed to match update hunk against current file content".to_owned();
    let mut start = 0;
    if source.len() >= 64 * 1024
        && (12..=MAX_WIDE_ANCHOR).contains(&first.len())
        && !source.starts_with(first)
        && !first.as_bytes().contains(&b'\n')
    {
        match probe_wide_hunk(source, first, ending, old.clone()) {
            AnchorProbe::Matched(range) => return Ok(range),
            AnchorProbe::Absent => return Err(missing()),
            AnchorProbe::Resume(offset) => start = offset,
        }
    }
    // CRLF is selected only for uniform files. In both modes the LF
    // byte is the line boundary and the chosen delimiter is stripped below.
    let mut lines = source[start..].split_inclusive('\n');
    while let Some(line) = lines.next() {
        let mut end = start + line.len();
        if line.strip_suffix(ending).unwrap_or(line) == first {
            let mut rest = lines.clone();
            if old.clone().all(|old| {
                rest.next().is_some_and(|line| {
                    end += line.len();
                    line.strip_suffix(ending).unwrap_or(line) == old
                })
            }) {
                return Ok((start, end));
            }
        }
        start += line.len();
    }
    Err(missing())
}

const MAX_WIDE_ANCHOR: usize = 4096;

enum AnchorProbe {
    Matched((usize, usize)),
    Absent,
    Resume(usize),
}

/// Jump over a long prefix with no candidate anchor, then verify exactly
/// the same lines as the ordinary scan. Common anchors fall back quickly.
#[cold]
fn probe_wide_hunk<'a>(
    source: &str,
    first: &str,
    ending: &str,
    old: impl Iterator<Item = &'a str> + Clone,
) -> AnchorProbe {
    let Some(at) = memchr::memmem::find(source.as_bytes(), first.as_bytes()) else {
        return AnchorProbe::Absent;
    };
    let after = at + first.len();
    if (at == 0 || source.as_bytes()[at - 1] == b'\n')
        && let Some(rest) = if after == source.len() {
            Some("")
        } else {
            source[after..].strip_prefix(ending)
        }
    {
        let mut lines = rest.split_inclusive('\n');
        let mut end = source.len() - rest.len();
        if old.clone().all(|row| {
            lines.next().is_some_and(|line| {
                end += line.len();
                line.strip_suffix(ending).unwrap_or(line) == row
            })
        }) {
            return AnchorProbe::Matched((at, end));
        }
    }

    // Only use one byte probe: when a substring is not a valid anchor
    // (including a wrong following line), the regular scan handles the
    // remainder. No earlier line could begin with this needle, and any
    // other hits on this line cannot be line starts.
    let next = source[after..]
        .find('\n')
        .map_or(source.len(), |lf| after + lf + 1);
    AnchorProbe::Resume(next)
}

fn render_text(
    lines: &[impl std::borrow::Borrow<str>],
    trailing_newline: bool,
    line_ending: &str,
) -> String {
    let Some((first, rest)) = lines.split_first() else {
        return String::new();
    };
    let separators = rest.len() + usize::from(trailing_newline);
    let separator_bytes = separators.checked_mul(line_ending.len());
    let capacity = separator_bytes
        .and_then(|bytes| {
            lines
                .iter()
                .try_fold(bytes, |bytes, line| bytes.checked_add(line.borrow().len()))
        })
        .expect("patched text capacity overflow");
    let mut text = String::with_capacity(capacity);
    text.push_str(first.borrow());
    for line in rest {
        text.push_str(line_ending);
        text.push_str(line.borrow());
    }
    if trailing_newline {
        text.push_str(line_ending);
    }
    text
}

#[cfg(test)]
mod eol_tests;
