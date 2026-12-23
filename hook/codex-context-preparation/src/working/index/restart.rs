//! Disposable hints for a newly spawned worker. This file lives alongside
//! last-good.json, never in the editable work directory. Its checksum detects
//! torn or mixed files, not authority to exclude anything. The current draft,
//! accepted IDs, pinned row digests and both passes still decide eligibility.
use super::*;
use ring::digest::{Context, SHA256};
use std::io::{self, BufWriter, Read, Write};

// Change the domain when changing eligibility, grouping or probe semantics.
const DOMAIN: &[u8] = b"proteus/working-context/selection-v2\0";
const FILE: &str = "selection.cache";
const LIMIT: usize = 16 * 1024 * 1024;

// This is a hint, not the accepted edit or its archive. A restarted worker
// can project the verified subset from disk and scan the remaining bodies.
// Bound that gap across *all* additions since the last successful write.
#[derive(Clone, Copy, Default)]
pub(super) struct Lag {
    groups: usize,
    rows: usize,
    tokens: u32,
    bytes: usize,
}

impl Lag {
    pub(super) fn extend(old: &Index, next: &Index) -> Option<Self> {
        let mut lag = old.lag?;
        if old.entries.len() < 512 || next.entries.len() <= old.entries.len() {
            return None;
        }
        // A removal, replacement, re-keyed block or provisional index must
        // not extend the old hint, even when the total count increased.
        let mut reused = 0;
        for (key, entry) in &next.entries {
            if let Some(prior) = old.entries.get(key) {
                if !Arc::ptr_eq(prior, entry) {
                    return None;
                }
                reused += 1;
                continue;
            }
            lag.groups += 1;
            lag.rows += entry.rows.len();
            lag.tokens = lag.tokens.saturating_add(entry.tokens);
            lag.bytes = lag.bytes.saturating_add(entry.block.bytes);
            if lag.groups >= 32 || lag.rows > 128 || lag.tokens > 16_384 || lag.bytes > 64 * 1024 {
                return None;
            }
        }
        (reused == old.entries.len()).then_some(lag)
    }
}

fn checksum(session: &str) -> Context {
    let mut digest = Context::new(&SHA256);
    digest.update(DOMAIN);
    digest.update(session.as_bytes());
    digest.update(b"\0");
    digest
}

pub(super) fn load(path: &Path, session: &str) -> Option<Index> {
    let file = store::regular(&path.join(FILE), false).ok()?;
    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    if !(33..=LIMIT).contains(&len) {
        return None;
    }
    let mut data = vec![0; len];
    file.take(len as u64).read_exact(&mut data).ok()?;
    let (body, tag) = data.split_at(len - 32);
    let mut digest = checksum(session);
    digest.update(body);
    if digest.finish().as_ref() != tag {
        return None;
    }
    let mut index = Index::default();
    let mut rows = MAX_ROWS;
    let mut calls = MAX_CALLS;
    for line in body.strip_suffix(b"\n")?.split(|&c| c == b'\n') {
        let entry: Entry = serde_json::from_slice(line).ok()?;
        let first = entry.rows.first()?;
        rows = rows.checked_sub(entry.rows.len())?;
        calls = calls.checked_sub(entry.calls.len())?;
        if first.role != MessageRole::Assistant
            || !entry
                .rows
                .iter()
                .all(|row| matches!(row.role, MessageRole::Assistant | MessageRole::Tool))
            || !entry.block.is_local()
            || entry.block.label.len() > 64
            || entry.block.preview.len() > 120
            || entry.block.id.len() != 24
            || index.entries.insert(first.id, Arc::new(entry)).is_some()
        {
            return None;
        }
    }
    index.lag = Some(Lag::default());
    Some(index)
}

// Only called after a successful locked commit. Never serialize a provisional
// index or a staged file. Keep one encoded group in memory at a time.
pub(super) fn save(store: &Store, index: &Index) -> io::Result<()> {
    let path = store.path().join(FILE);
    if index.entries.is_empty() {
        return std::fs::remove_file(path);
    }
    store::replace_with(&path, |file| {
        let mut writer = BufWriter::new(file);
        let mut remaining = LIMIT - 32;
        let mut digest = checksum(store.session());
        let mut line = Vec::new();
        for entry in index.entries.values() {
            line.clear();
            serde_json::to_writer(&mut line, entry.as_ref())?;
            line.push(b'\n');
            remaining = remaining
                .checked_sub(line.len())
                .ok_or_else(|| io::Error::other("selection cache too large"))?;
            digest.update(&line);
            writer.write_all(&line)?;
        }
        writer.write_all(digest.finish().as_ref())?;
        writer.flush()
    })
}
