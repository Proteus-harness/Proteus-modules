//! Literal, descriptor-relative search. The model supplies neither a root nor
//! file filters. In particular, never run rg over the session or its work dir.
use std::{
    fs::File,
    io::{self, Read},
    os::fd::{AsFd, OwnedFd},
    path::Path,
    time::{Duration, Instant},
};

use proteus_contracts::{
    domain::{ContextChunk, SessionId, ToolCall, ToolResult},
    process_module::{
        ProcessModuleError as Error, ProcessModuleResult, ToolModuleHost,
        ToolModuleInvocationContext,
    },
};
use rustix::fs::{self, CWD, Dir, FileType, Mode, OFlags, ResolveFlags};
use serde_json::{Value, json};

const MAX_ENTRIES: usize = 16_384;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const BLOCK_BYTES: u64 = 2 * 1024 * 1024;

fn parameters(args: &Value) -> ProcessModuleResult<(&str, usize)> {
    let args = args
        .as_object()
        .ok_or_else(|| Error::new("expected archive search parameters"))?;
    if args
        .keys()
        .any(|k| !matches!(k.as_str(), "scope" | "query" | "max_results"))
    {
        return Err(Error::new(
            "archive search accepts only scope, query and max_results",
        ));
    }
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .filter(|q| !q.trim().is_empty() && q.len() <= 256 && !q.contains(['\n', '\r', '\0']))
        .ok_or_else(|| {
            Error::new("archive query must be one nonblank line of at most 256 bytes")
        })?;
    let limit = match args.get("max_results") {
        None => 20,
        Some(value) => value
            .as_u64()
            .filter(|v| (1..=50).contains(v))
            .ok_or_else(|| Error::new("archive max_results must be an integer from 1 to 50"))?,
    };
    Ok((query, limit as usize))
}

pub(super) fn search(
    call: ToolCall,
    context: ToolModuleInvocationContext,
    host: &dyn ToolModuleHost,
) -> ProcessModuleResult<ToolResult> {
    let (query, limit) = parameters(&call.args)?;
    let agent = context
        .attribution
        .agent
        .ok_or_else(|| Error::new("archive search requires a chat session"))?;
    let current = proteus_working_context::session_dir(&context.cwd, &agent.session_id.to_string())
        .map_err(|_| Error::new("project archive is unavailable"))?;
    let project = current
        .parent()
        .ok_or_else(|| Error::new("missing project archive"))?;
    let (chunks, partial) = scan(project, query, limit, host)
        .map_err(|e| Error::new(format!("archive search failed: {e}")))?;
    let mut output = super::tool::format_search_output(&chunks);
    if partial {
        output.push_str("\n[Partial archive search: limit reached or a block was skipped.]");
    }
    Ok(ToolResult::new(
        call.id,
        true,
        output,
        vec![],
        None,
        json!({"scope":"archive", "results":chunks.len(), "partial":partial, "chunks":chunks}),
    ))
}

// Each lookup is relative to an already opened directory. A concurrent rename
// cannot redirect a later read through a symlink or a different filesystem.
fn directory(parent: impl AsFd, path: &Path) -> io::Result<OwnedFd> {
    let mut resolve = ResolveFlags::NO_SYMLINKS;
    if path.is_relative() {
        resolve |= ResolveFlags::BENEATH | ResolveFlags::NO_XDEV;
    }
    let fd = fs::openat2(
        parent,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        resolve,
    )?;
    let stat = fs::fstat(&fd)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(fd)
}

fn block(parent: &OwnedFd, name: &str) -> io::Result<File> {
    let fd = fs::openat2(
        parent,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    let stat = fs::fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_nlink != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(File::from(fd))
}

#[cfg(test)]
std::thread_local! {
    static LITERAL_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn find_literal(text: &str, query: &str) -> Option<usize> {
    #[cfg(test)]
    LITERAL_PROBES.with(|probes| probes.set(probes.get() + 1));
    text.find(query)
}

#[cfg(test)]
std::thread_local! {
    static ARCHIVE_BYTES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_block(
    input: impl Read,
    data: &mut Vec<u8>,
    host: &dyn ToolModuleHost,
) -> io::Result<usize> {
    const CHECK_INTERVAL: usize = 64 * 1024;
    let check = || {
        if host.is_cancelled().map_err(io::Error::other)? {
            Err(io::Error::other("search was canceled"))
        } else {
            Ok(())
        }
    };
    struct Reader<R, C> {
        input: R,
        check: C,
        remaining: usize,
    }
    impl<R: Read, C: Fn() -> io::Result<()>> Read for Reader<R, C> {
        fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                (self.check)()?;
                self.remaining = CHECK_INTERVAL;
            }
            let cap = data.len().min(self.remaining);
            let count = self.input.read(&mut data[..cap])?;
            self.remaining -= count;
            #[cfg(test)]
            ARCHIVE_BYTES_READ.update(|bytes| bytes + count);
            Ok(count)
        }
    }
    let count = Reader {
        input,
        check: &check,
        remaining: 0,
    }
    .read_to_end(data)?;
    check()?;
    Ok(count)
}

fn scan(
    project: &Path,
    query: &str,
    limit: usize,
    host: &dyn ToolModuleHost,
) -> io::Result<(Vec<ContextChunk>, bool)> {
    let root = directory(CWD, project)?;
    let end = Instant::now() + Duration::from_secs(10);
    let mut entries = 0;
    let mut remaining = MAX_BYTES;
    let mut chunks = Vec::new();
    let mut partial = false;
    let mut data = Vec::new();
    let mut exhausted = || -> io::Result<bool> {
        if host.is_cancelled().map_err(io::Error::other)? {
            return Err(io::Error::other("search was canceled"));
        }
        entries += 1;
        Ok(entries > MAX_ENTRIES || Instant::now() >= end)
    };
    for session in Dir::read_from(&root)? {
        if exhausted()? {
            return Ok((chunks, true));
        }
        let session = session?;
        let Ok(id) = session.file_name().to_str() else {
            continue;
        };
        if id.len() != 36 || id.parse::<SessionId>().is_err() {
            continue;
        }
        let path = format!("{id}/archive/blocks");
        let blocks = match directory(&root, Path::new(&path)) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        for item in Dir::read_from(&blocks)? {
            if exhausted()? || remaining == 0 {
                return Ok((chunks, true));
            }
            let item = item?;
            let Ok(name) = item.file_name().to_str() else {
                continue;
            };
            let Some(key) = name.strip_suffix(".txt") else {
                continue;
            };
            if key.len() != 24 || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                continue;
            }
            if item.file_type() != FileType::RegularFile {
                partial = true;
                continue;
            }
            let Ok(file) = block(&blocks, name) else {
                partial = true;
                continue;
            };
            data.clear();
            let cap = remaining.min(BLOCK_BYTES);
            let n = read_block(file.take(cap), &mut data, host)?;
            remaining -= n as u64;
            partial |= n as u64 == cap;
            // A byte cutoff may bisect the last character of an otherwise valid block.
            let text = match std::str::from_utf8(&data) {
                Ok(text) => text,
                Err(e) if n as u64 == cap && e.error_len().is_none() => {
                    std::str::from_utf8(&data[..e.valid_up_to()]).expect("valid prefix")
                }
                Err(_) => {
                    partial = true;
                    continue;
                }
            };
            let mut rest = text;
            let mut number = 1;
            while !rest.is_empty() {
                // Archive queries cannot contain line breaks. Search the
                // remaining block once instead of starting a finder per line.
                let Some(at) = find_literal(rest, query) else {
                    break;
                };
                let line_start = rest[..at].rfind('\n').map_or(0, |newline| newline + 1);
                number += rest[..line_start].split_terminator('\n').count();
                let (line, next) = match rest[at..].split_once('\n') {
                    Some((tail, next)) => {
                        let line = &rest[line_start..at + tail.len()];
                        // str::lines removes an adjacent CR only for a CRLF pair.
                        (line.strip_suffix('\r').unwrap_or(line), next)
                    }
                    None => (&rest[line_start..], ""),
                };
                let at = at - line_start;
                let start = line.floor_char_boundary(at.saturating_sub(160));
                let end = line.ceil_char_boundary((at + query.len() + 160).min(line.len()));
                let snippet = &line[start..end];
                chunks.push(
                    ContextChunk::new("project_archive", snippet)
                        .with_path(format!("{path}/{name}").into())
                        .with_metadata(
                            json!({"line": number, "excerpt": snippet.len() < line.len()}),
                        ),
                );
                if chunks.len() >= limit {
                    return Ok((chunks, true));
                }
                number += 1;
                rest = next;
            }
        }
    }
    Ok((chunks, partial))
}

#[cfg(test)]
mod tests;
