//! A disposable, session-local index of complete, archived or staged exchanges.
//! Row identity is a cache key, never permission to hide a row. The second
//! pass sees the actual neighbours, terminal hints, draft and new tool IDs.
//! It must prove the same exclusion again or request the canonical input.
mod prime;
mod restart;

use super::{Block, Store, advice, blocks, store};
use crate::remote_history::estimate_messages;
use proteus_contracts::{
    contracts::{ExecutionAttribution, HistorySelection, HistorySelectionQuery},
    domain::MessageId,
    model_standard::{CanonicalMessage, ContentPart, MessageRole, history_message_sha256},
};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

// Memory already bounds the number of exclusions. Bound large parallel groups
// and reasoning preludes independently; a partial cache is always sufficient.
const MAX_ROWS: usize = 32_768;
const MAX_CALLS: usize = 32_768;

#[derive(Default)]
pub(super) struct Cache {
    ready: Mutex<Option<(PathBuf, Arc<Index>)>>,
    building: Mutex<Option<prime::Builder>>,
}

#[derive(Default)]
struct Index {
    entries: HashMap<MessageId, Arc<Entry>>,
    primed: Option<(ExecutionAttribution, u64)>,
    // None until a committed restart file has been written or validated.
    lag: Option<restart::Lag>,
}

impl Index {
    fn reuses(&self, entries: &HashMap<MessageId, Arc<Entry>>) -> bool {
        self.primed.is_none()
            && self.entries.len() == entries.len()
            && entries.iter().all(|(id, entry)| {
                self.entries
                    .get(id)
                    .is_some_and(|prior| Arc::ptr_eq(prior, entry))
            })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Entry {
    block: Block,
    rows: Vec<Row>,
    calls: Vec<[u8; 32]>,
    tokens: u32,
    #[serde(skip)]
    staged: Mutex<Option<store::Staged>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Row {
    id: MessageId,
    digest: [u8; 32],
    role: MessageRole,
    probe: Option<advice::Probe>,
}

fn call_key(id: &str) -> [u8; 32] {
    ring::digest::digest(&ring::digest::SHA256, id.as_bytes())
        .as_ref()
        .try_into()
        .unwrap()
}

fn matches_digest(text: &str, digest: &[u8; 32]) -> bool {
    let mut bytes = [0; 32];
    !text.bytes().any(|b| b.is_ascii_uppercase())
        && hex::decode_to_slice(text, &mut bytes).is_ok()
        && bytes == *digest
}

impl Entry {
    fn new(block: &Block, group: &[CanonicalMessage], calls_left: usize) -> Option<Self> {
        if !block.independent(group) {
            return None;
        }
        let mut calls = Vec::new();
        for part in group.iter().flat_map(|m| &m.parts) {
            if let ContentPart::ToolCall { call } = &part.payload {
                if calls.len() == calls_left {
                    return None;
                }
                calls.push(call_key(&call.id));
            }
        }
        let mut rows = Vec::with_capacity(group.len());
        for (i, message) in group.iter().enumerate() {
            rows.push(Row {
                id: message.id,
                digest: history_message_sha256(message).ok()?,
                role: message.role.clone(),
                probe: i
                    .checked_sub(1)
                    .and_then(|j| advice::probe(&group[j], message)),
            });
        }
        // Eligible blocks contain no opaque parts. Provider sizing hints can
        // therefore never override the sum for these rows.
        Some(Self {
            block: block.clone(),
            rows,
            calls,
            tokens: estimate_messages(group),
            staged: Mutex::default(),
        })
    }

    fn prepared(&self) -> bool {
        self.staged
            .lock()
            .ok()
            .is_some_and(|p| p.as_ref().is_some_and(store::Staged::intact))
    }
}

impl Cache {
    fn get(&self, path: &Path) -> Option<Arc<Index>> {
        let locked = self.ready.lock().ok()?;
        let (owner, index) = locked.as_ref()?;
        (owner == path).then(|| Arc::clone(index))
    }

    pub(super) fn select(
        &self,
        path: &Path,
        session: &str,
        query: &HistorySelectionQuery,
    ) -> Option<HistorySelection> {
        // A canceled pass might never deliver its next page. Release the
        // unfinished tail and its unpublished files on the next query.
        drop(self.building.lock().ok()?.take());
        {
            let mut ready = self.ready.lock().ok()?;
            if ready.as_ref().is_some_and(|(_, index)| {
                index
                    .primed
                    .is_some_and(|key| key != (query.attribution, query.revision))
            }) {
                // A previous invocation stopped between priming and commit.
                // No unpublished archive may migrate into a different turn.
                *ready = None;
            }
        }
        let rows = &query.rows;
        if !(2..=MAX_ROWS).contains(&rows.len()) {
            return None;
        }
        let store::Candidates {
            excluded,
            accepted,
            needs_staging,
        } = Store::candidates(path, session)?;
        let index = if let Some(index) = self.get(path) {
            index
        } else if let Some(restored) = restart::load(path, session) {
            let index = Arc::new(restored);
            *self.ready.lock().ok()? = Some((path.to_owned(), Arc::clone(&index)));
            index
        } else {
            Arc::default()
        };
        let mut matched = HashSet::with_capacity(index.entries.len().min(rows.len()));
        let mut seen = HashSet::with_capacity(rows.len());
        let mut hidden: Vec<Range<usize>> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if !seen.insert(row.id)
                || row.sha256.len() != 64
                || !row
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return None;
            }
            let Some(entry) = index.entries.get(&row.id) else {
                continue;
            };
            let end = i.checked_add(entry.rows.len())?;
            if end >= rows.len()
                || !excluded.contains(&entry.block.id)
                || !(accepted.contains(&entry.block.id) || entry.prepared())
                || !rows[i..end]
                    .iter()
                    .zip(&entry.rows)
                    .all(|(r, saved)| r.id == saved.id && matches_digest(&r.sha256, &saved.digest))
            {
                continue;
            }
            if !matched.insert(&entry.block.id) || hidden.last().is_some_and(|prev| prev.end > i) {
                return None;
            }
            // Keep each group indivisible: Core can veto a single interruption
            // anchor without forcing all adjacent archived bodies back in.
            hidden.push(i..end);
        }
        // When all cached entries match, non-local receipts and a small
        // pending edit can travel as ordinary bodies. Only the verified,
        // accepted groups above become references. Scan::plan rechecks the
        // draft under lock and Store::commit archives additions from originals.
        let reusable_subset =
            !hidden.is_empty() && matched.len() == index.entries.len() && !needs_staging;
        if !reusable_subset
            && matched.len() != excluded.len()
            && index.primed != Some((query.attribution, query.revision))
        {
            // Keep large or unknown additions on the bounded page path.
            // Only a complete, verified stream may replace the active index.
            *self.building.lock().ok()? =
                Some(prime::Builder::new(path, query, excluded, accepted));
            hidden.clear();
        } else if hidden.is_empty() {
            return None;
        }
        // This is the first call after the last page and its JSON envelope
        // have gone away. Never trim during normal projection or per row.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if index.primed == Some((query.attribution, query.revision)) {
            // SAFETY: glibc's thread-safe hint takes no pointers and releases
            // only unused allocator pages, without moving live allocations.
            unsafe { libc::malloc_trim(0) };
        }
        Some(HistorySelection {
            revision: query.revision,
            hidden,
        })
    }

    /// Only actual bodies can create a new entry. Unchanged references reuse
    /// the already verified entry without hashing or copying any transcript.
    pub(super) fn remember(&self, store: &Store, messages: &[CanonicalMessage], scan: &Scan) {
        // plan + commit proved every omitted group remains excluded. If they
        // account for the entire draft, keep the verified index as-is.
        let previous = self.get(store.path());
        if scan.omitted.len() == store.memory.exclude.len()
            && previous
                .as_ref()
                .is_some_and(|old| old.reuses(&scan.omitted))
        {
            return;
        }
        let excluded: HashSet<_> = store.memory.exclude.iter().collect();
        let mut index = Index::default();
        let mut rows_left = MAX_ROWS;
        let mut calls_left = MAX_CALLS;
        for block in scan.blocks.iter().filter(|b| excluded.contains(&b.id)) {
            let group = &messages[block.range.clone()];
            if group.len() > rows_left {
                continue;
            }
            let first = group[0].id;
            let entry = if let Some(entry) = scan.omitted.get(&first) {
                Arc::clone(entry)
            } else if let Some(entry) = Entry::new(block, group, calls_left) {
                // Rows newly excluded during this turn still arrive as bodies.
                // Reuse only after rechecking eligibility, ID, order and digests.
                match previous.as_ref().and_then(|old| old.entries.get(&first)) {
                    Some(old)
                        if old.block.id == entry.block.id
                            && old.rows.len() == entry.rows.len()
                            && old
                                .rows
                                .iter()
                                .zip(&entry.rows)
                                .all(|(a, b)| a.id == b.id && a.digest == b.digest) =>
                    {
                        Arc::clone(old)
                    }
                    _ => Arc::new(entry),
                }
            } else {
                continue;
            };
            if entry.calls.len() > calls_left {
                continue;
            }
            rows_left -= group.len();
            calls_left -= entry.calls.len();
            index.entries.insert(first, entry);
        }
        // A normal step reuses the same immutable entries. Do not write a
        // multi-MiB file for every call or simply because notes changed.
        if let Some(old) = &previous {
            if old.reuses(&index.entries) {
                return;
            }
            index.lag = restart::Lag::extend(old, &index);
        }
        if index.lag.is_none() && (previous.is_some() || !index.entries.is_empty()) {
            // A read-only filesystem, a full disk or a cache miss is not a
            // failed turn. The next worker can always prime from history.
            index.lag = restart::save(store, &index)
                .ok()
                .map(|()| Default::default());
        }
        if let Ok(mut locked) = self.ready.lock() {
            *locked =
                (!index.entries.is_empty()).then(|| (store.path().to_owned(), Arc::new(index)));
        }
    }
}

pub(super) fn has_refs(messages: &[CanonicalMessage]) -> bool {
    messages.iter().any(|m| m.metadata.is_history_ref())
}

pub(super) struct Scan {
    pub blocks: Vec<Block>,
    omitted: HashMap<MessageId, Arc<Entry>>,
    probes: HashMap<usize, advice::Probe>,
    omitted_tokens: u32,
}

impl Scan {
    pub(super) fn read(
        cache: &Cache,
        store: &Store,
        messages: &[CanonicalMessage],
        unbound: &HashSet<String>,
        model: bool,
    ) -> Option<Self> {
        let blocks = if model {
            blocks::scan_request(messages, unbound)
        } else {
            blocks::settled(messages, unbound)
        };
        let mut scan = Self {
            blocks,
            omitted: HashMap::new(),
            probes: HashMap::new(),
            omitted_tokens: 0,
        };
        if !has_refs(messages) {
            return Some(scan);
        }
        let index = cache.get(store.path())?;
        let boundary = if model {
            blocks::request_boundary(messages)?
        } else {
            messages.len()
        };
        let mut calls = HashSet::new();
        let mut seen = HashSet::with_capacity(messages.len());
        let mut start = 0;
        while start < messages.len() {
            let message = &messages[start];
            if !message.metadata.is_history_ref() {
                if !seen.insert(message.id) {
                    return None;
                }
                start += 1;
                continue;
            }
            let entry = index.entries.get(&message.id)?;
            let end = start.checked_add(entry.rows.len())?;
            if end > boundary
                || !blocks::safe_join(messages, start)
                || !blocks::safe_join(messages, end)
            {
                return None;
            }
            for (offset, row) in entry.rows.iter().enumerate() {
                let stub = &messages[start + offset];
                if !seen.insert(stub.id)
                    || stub.id != row.id
                    || stub.role != row.role
                    || !stub.parts.is_empty()
                    || stub.metadata.history_ref_digest() != Some(&row.digest)
                {
                    return None;
                }
                if let Some(probe) = row.probe {
                    scan.probes.insert(start + offset, probe);
                }
            }
            for &call in &entry.calls {
                if !calls.insert(call) {
                    return None;
                }
            }
            let mut block = entry.block.clone();
            block.range = start..end;
            scan.blocks.push(block);
            scan.omitted.insert(message.id, Arc::clone(entry));
            // The normal estimator charges one token per empty placeholder.
            // Add only the difference, before saturation, for the full meter.
            scan.omitted_tokens = scan
                .omitted_tokens
                .saturating_add(entry.tokens.saturating_sub(entry.rows.len() as u32));
            start = end;
        }
        // The ordinary scan counts IDs over *all* parts (even protected or
        // request-only ones). An extra occurrence anywhere invalidates a pair.
        if !calls.is_empty() {
            for part in messages.iter().flat_map(|m| &m.parts) {
                let id = match &part.payload {
                    ContentPart::ToolCall { call } => &call.id,
                    ContentPart::ToolResult { result } => &result.call_id,
                    _ => continue,
                };
                if calls.contains(&call_key(id)) {
                    return None;
                }
            }
        }
        let mut occurrences = blocks::Occurrences::default();
        let mut end = 0;
        let mut ids = HashSet::with_capacity(scan.blocks.len());
        scan.blocks.sort_unstable_by_key(|b| b.range.start);
        for block in &mut scan.blocks {
            if block.range.start < end {
                return None;
            }
            end = block.range.end;
            let id = occurrences.replay(block);
            if !ids.insert(id.clone())
                || (scan.omitted.contains_key(&messages[block.range.start].id) && id != block.id)
            {
                return None;
            }
            block.id = id;
        }
        Some(scan)
    }

    pub(super) fn plan(
        &self,
        store: &Store,
        publish: bool,
    ) -> std::io::Result<Option<store::Edit>> {
        // Check the actual draft consumed under the store lock. Every stub
        // must stay hidden and have an accepted or staged archive.
        let edit = store.plan(&self.blocks, publish)?;
        if !self.omitted.is_empty() {
            let old = store.memory.exclude.iter().collect::<HashSet<_>>();
            let next = edit.memory.exclude.iter().collect::<HashSet<_>>();
            if !self
                .omitted
                .values()
                .all(|e| next.contains(&e.block.id) && (old.contains(&e.block.id) || e.prepared()))
            {
                return Ok(None);
            }
        }
        Ok(Some(edit))
    }

    pub(super) fn commit(
        &self,
        store: &mut Store,
        edit: store::Edit,
        messages: &[CanonicalMessage],
    ) -> std::io::Result<()> {
        store.commit(edit, &self.blocks, messages, |block| {
            let Some(entry) = self.omitted.get(&messages[block.range.start].id) else {
                return Ok(None);
            };
            entry
                .staged
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .map(Some)
                .ok_or_else(|| std::io::Error::other("missing staged block"))
        })
    }

    pub(super) fn repetition(&self, messages: &[CanonicalMessage]) -> Option<&'static str> {
        advice::repetition_with(messages, |at| self.probes.get(&at).copied())
    }

    pub(super) fn original_tokens(&self, materialized: u32) -> u32 {
        materialized.saturating_add(self.omitted_tokens)
    }
}
