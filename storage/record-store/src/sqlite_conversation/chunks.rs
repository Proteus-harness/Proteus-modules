//! Large opaque records share content-defined blocks within one Conversation.
//! Index blocks are shared too, so growing prefixes don't write an ever longer
//! list of references. No row depends on replaying its predecessors.
use super::*;

pub(super) const SCHEMA: &str = "CREATE TABLE conversation_chunks (
    key BLOB PRIMARY KEY NOT NULL,
    body BLOB NOT NULL
) WITHOUT ROWID";

// Revisions are nonnegative SQLite i64s. The unused top bit of the previous
// revision distinguishes a root descriptor from any possible literal body.
pub(super) const PACKED: u64 = 1 << 63;
pub(super) const MIN_BODY: usize = 16 * 1024;
const MIN_BLOCK: usize = 2048;
const MAX_BLOCK: usize = 16384;
const KEY: usize = 32;
const FANOUT: usize = 32;
const MAX_DEPTH: u8 = 9;
const MAX_BODY_GROWTH_SLACK: usize = 4 * 1024 * 1024;
pub(super) const ROOT: usize = 4 + 1 + KEY;

const fn gear() -> [u64; 256] {
    let mut result = [0; 256];
    let mut x = 0x243f6a8885a308d3_u64;
    let mut i = 0;
    while i < 256 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        result[i] = x;
        i += 1;
    }
    result
}
const GEAR: [u64; 256] = gear();

// Unlike fixed offsets, boundaries realign after a changing record header.
pub(super) fn boundary(input: &[u8]) -> usize {
    let end = input.len().min(MAX_BLOCK);
    let mut hash = 0u64;
    for (i, &byte) in input[..end].iter().enumerate().skip(MIN_BLOCK - 64) {
        hash = (hash << 1).wrapping_add(GEAR[byte as usize]);
        if i + 1 >= MIN_BLOCK && hash & 4095 == 0 {
            return i + 1;
        }
    }
    end
}

// Per active writer. A short prefix only locates a candidate. Reuse
// requires exact bytes through a previously observed natural boundary.
// Never reuse a last block, whose length can depend on end-of-record.
#[derive(Default)]
pub(super) struct WrittenBlocks {
    blocks: std::collections::HashMap<[u8; 64], (Box<[u8]>, [u8; KEY])>,
    bytes: usize,
}

impl WrittenBlocks {
    fn matched(&self, input: &[u8]) -> Option<(usize, [u8; KEY])> {
        let key: &[u8; 64] = input.get(..64)?.try_into().ok()?;
        let (block, digest) = self.blocks.get(key)?;
        input.starts_with(block).then_some((block.len(), *digest))
    }

    fn remember(&mut self, block: &[u8], digest: &[u8]) {
        if self.bytes + block.len() > 8 * 1024 * 1024 {
            return;
        }
        let prefix = block[..64].try_into().unwrap();
        if let std::collections::hash_map::Entry::Vacant(slot) = self.blocks.entry(prefix) {
            slot.insert((block.into(), digest.try_into().unwrap()));
            self.bytes += block.len();
        }
    }
}

pub(super) fn store(
    tx: &Transaction<'_>,
    mut body: &[u8],
    cache: &mut WrittenBlocks,
) -> Result<[u8; ROOT]> {
    if !tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='conversation_chunks')",
        )?
        .query_row([], |row| row.get::<_, bool>(0))?
    {
        tx.execute_batch(SCHEMA)?;
    }
    let mut find = tx.prepare_cached("SELECT body=?2 FROM conversation_chunks WHERE key=?1")?;
    let mut insert = tx.prepare_cached("INSERT INTO conversation_chunks VALUES(?1,?2)")?;
    let mut put = |data: &[u8], keys: &mut Vec<u8>| -> Result<()> {
        let hash = digest::digest(&SHA256, data);
        let args = params![hash.as_ref(), data];
        match find.query_row(args, |r| r.get::<_, bool>(0)) {
            Ok(equal) => ensure!(equal, "conflicting Conversation chunk"),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                insert.execute(args)?;
            }
            Err(e) => return Err(e.into()),
        }
        keys.extend_from_slice(hash.as_ref());
        Ok(())
    };
    let mut root = [0; ROOT];
    root[..4].copy_from_slice(&u32::try_from(body.len())?.to_be_bytes());
    let mut keys = Vec::new();
    while !body.is_empty() {
        if let Some((size, digest)) = cache.matched(body) {
            keys.extend_from_slice(&digest);
            body = &body[size..];
            continue;
        }
        let (block, rest) = body.split_at(boundary(body));
        put(block, &mut keys)?;
        if !rest.is_empty() {
            cache.remember(block, &keys[keys.len() - KEY..]);
        }
        body = rest;
    }
    while keys.len() > KEY {
        root[4] += 1;
        ensure!(root[4] <= MAX_DEPTH, "Conversation chunk tree too deep");
        let mut parents = Vec::new();
        let mut start = 0;
        for (i, key) in keys.chunks_exact(KEY).enumerate() {
            let end = (i + 1) * KEY;
            let count = (end - start) / KEY;
            if end == keys.len() || count == FANOUT || (count >= 4 && key[0] & 7 == 0) {
                put(&keys[start..end], &mut parents)?;
                start = end;
            }
        }
        keys = parents;
    }
    root[5..].copy_from_slice(&keys);
    Ok(root)
}

pub(super) fn length(root: &[u8]) -> Result<usize> {
    ensure!(
        root.len() == ROOT && root[4] <= MAX_DEPTH,
        "invalid Conversation chunk root"
    );
    let len = u32::from_be_bytes(root[..4].try_into()?) as usize;
    ensure!(
        (MIN_BODY..=MAX_BODY).contains(&len),
        "invalid Conversation chunk length"
    );
    Ok(len)
}

// Scoped to one pinned scan. Point reads never retain a cache. Every
// reconstructed record is still verified against its original receipt.
#[derive(Default)]
pub(super) struct Reader {
    body: Vec<u8>,
    // Depth and fanout admission already bound this traversal stack. Keep
    // its backing storage across rows of the same pinned replay.
    pending: Vec<(u8, [u8; KEY])>,
    blocks: hashlink::LinkedHashMap<[u8; KEY], Box<[u8]>>,
    used: usize,
    cache_budget: usize,
    retained_body_budget: Option<usize>,
}

impl Reader {
    pub(super) fn sequential() -> Self {
        Self {
            cache_budget: 12 * 1024 * 1024,
            ..Default::default()
        }
    }

    pub(super) fn owned_rows() -> Self {
        // This pass builds the complete typed answer as it reads. Retain
        // much less raw data than a scan which only validates row receipts.
        Self {
            cache_budget: 512 * 1024,
            retained_body_budget: Some(64 * 1024),
            ..Default::default()
        }
    }

    pub(super) fn finish_projection(&mut self) {
        if self
            .retained_body_budget
            .is_some_and(|limit| self.body.capacity() > limit)
        {
            self.body = Vec::new();
        }
    }

    pub(super) fn load(&mut self, db: &Connection, root: &[u8]) -> Result<&[u8]> {
        let out = &mut self.body;
        let len = length(root)?;
        out.clear();
        let capacity = out.capacity();
        if capacity < len {
            // Small rows still grow geometrically. Do not double a large
            // buffer just to admit a slightly larger Conversation row.
            let reusable = capacity
                .saturating_add(capacity.min(MAX_BODY_GROWTH_SLACK))
                .min(MAX_BODY);
            out.try_reserve_exact(len.max(reusable))?;
        }
        let pending = &mut self.pending;
        // A failed read may leave siblings queued. Never carry them into a
        // retry or another record.
        pending.clear();
        pending.push((root[4], <[u8; KEY]>::try_from(&root[5..])?));
        let mut read = db.prepare_cached(
            "SELECT body FROM conversation_chunks WHERE key=?1 AND length(body) BETWEEN 1 AND ?2",
        )?;
        while let Some((depth, key)) = pending.pop() {
            let mut rows;
            let block = if let Some(block) = self.blocks.to_back(&key) {
                &block[..]
            } else {
                rows = read.query(params![key.as_slice(), MAX_BLOCK as i64])?;
                let row = rows.next()?.context("missing Conversation chunk")?;
                let block = sqlite_rows::payload_bytes(row, 0)?;
                ensure!(
                    digest::digest(&SHA256, block).as_ref() == key,
                    "Conversation chunk digest mismatch"
                );
                if block.len() <= self.cache_budget {
                    // A checkpoint can exceed the budget by itself. Evict only
                    // the coldest blocks rather than flushing the shared prefix.
                    while self.used + block.len() > self.cache_budget || self.blocks.len() >= 8192 {
                        let (_, evicted) = self.blocks.pop_front().expect("nonempty block cache");
                        self.used -= evicted.len();
                    }
                    self.used += block.len();
                    self.blocks.insert(key, Box::from(block));
                }
                block
            };
            if depth == 0 {
                ensure!(
                    out.len() + block.len() <= len
                        && (pending.is_empty() || block.len() >= MIN_BLOCK),
                    "invalid Conversation data block"
                );
                out.extend_from_slice(block);
            } else {
                ensure!(
                    block.len().is_multiple_of(KEY)
                        && block.len() <= FANOUT * KEY
                        && (pending.is_empty() || block.len() >= 4 * KEY),
                    "invalid Conversation index block"
                );
                for child in block.chunks_exact(KEY).rev() {
                    pending.push((depth - 1, child.try_into()?));
                }
            }
        }
        ensure!(out.len() == len, "incomplete Conversation chunk tree");
        Ok(out)
    }
}
