//! Content-addressed conversation prefixes shared by JSONL records.
use crate::io::{
    MAX_PAYLOAD_BYTES, atomic_write, bounded_file_eq, bounded_read, compact_json_len, sha256_hex,
    sha256_matches,
};
use anyhow::{Context, Result, ensure};
use hashlink::LinkedHashMap;
use proteus_contracts::storage::journal::{
    JournalEntry, JournalKind, JournalReadRecord, JournalRecordHeader, SharedJournalBlock,
    SharedJournalSequence,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::Metadata,
    path::{Path, PathBuf},
};

const GROUP_SIZE: usize = 16;
const MIN_SEQUENCE_BYTES: usize = 4096;
const MAX_REUSABLE_NODE_CAPACITY: usize = 64 * 1024;
const MAX_CACHED_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHED_NODES: usize = 256;
const MAX_VERIFIED_WRITE_NODES: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sequence {
    head: String,
    count: usize,
    json_bytes: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Node<M> {
    previous: Option<String>,
    messages: M,
}

#[derive(Default)]
pub(super) struct NodeCache {
    nodes: LinkedHashMap<String, CachedNode>,
    bytes: usize,
}

#[derive(Default)]
pub(crate) struct VerifiedNodes(HashMap<String, NodeStamp>);

struct CachedNode {
    stamp: NodeStamp,
    node: Node<SharedJournalBlock>,
    bytes: usize,
}

#[derive(PartialEq, Eq)]
struct NodeStamp(u64, u64, u64, i64, i64);

impl NodeStamp {
    fn of(metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self(
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            None
        }
    }
}

pub(super) fn pack(
    session: &Path,
    kind: JournalKind,
    payload: &mut Value,
    files: &mut Vec<PathBuf>,
    verified: &mut VerifiedNodes,
) -> Result<usize> {
    let mut expanded_bytes = 0;
    for location in JournalEntry::stored_message_paths(kind, payload) {
        let Some(value) = payload.pointer_mut(&location) else {
            continue;
        };
        let Value::Array(messages) = value else {
            continue;
        };
        let count = messages.len();
        if count < GROUP_SIZE {
            continue;
        }
        let json_bytes = compact_json_len(messages)?;
        if !(MIN_SEQUENCE_BYTES..=MAX_PAYLOAD_BYTES - 1024).contains(&json_bytes) {
            continue;
        }
        let mut shared = None;
        let mut previous = None;
        // No caller observes the temporary encoding tree on failure. Consume
        // encoded groups before hashing/writing them, rather than retaining
        // the entire expanded array alongside each subsequent encoded node.
        let mut messages = std::mem::take(messages).into_iter();
        let mut spare = None;
        while !messages.as_slice().is_empty() {
            let n = messages.len().min(GROUP_SIZE);
            let group = &messages.as_slice()[..n];
            let mut bytes = spare.take().unwrap_or_else(|| Vec::with_capacity(128));
            serde_json::to_writer(
                &mut bytes,
                &Node {
                    previous,
                    messages: group,
                },
            )?;
            drop(messages.nth(n - 1));
            let hash = sha256_hex(&bytes);
            let path = shared.get_or_insert_with(|| session.join("blobs").join("shared"));
            push_node_file(path, &hash)?;
            if verified.ensure_node(path, &hash, &bytes)? {
                files.push(node_path(&hash)?);
            }
            path.pop();
            previous = Some(hash);
            // Reuse ordinary node storage within this sequence only. A large
            // outlier must not pin its allocation across subsequent writes.
            if bytes.capacity() <= MAX_REUSABLE_NODE_CAPACITY && !messages.as_slice().is_empty() {
                bytes.clear();
                spare = Some(bytes);
            }
        }
        let reference = serde_json::to_value(Sequence {
            count,
            head: previous.expect("nonempty sequence"),
            json_bytes,
        })?;
        expanded_bytes += json_bytes - compact_json_len(&reference)?;
        *value = reference;
    }
    Ok(expanded_bytes)
}

impl VerifiedNodes {
    /// Only a previously checked inode with unchanged metadata can skip the
    /// byte comparison. Files observed after a restart are checked as usual.
    fn ensure_node(&mut self, path: &Path, hash: &str, bytes: &[u8]) -> Result<bool> {
        let created = match std::fs::metadata(path) {
            Ok(metadata) => {
                let stamp = NodeStamp::of(&metadata);
                if stamp
                    .as_ref()
                    .is_some_and(|stamp| self.0.get(hash) == Some(stamp))
                {
                    return Ok(false);
                }
                ensure!(
                    bounded_file_eq(path, bytes, MAX_PAYLOAD_BYTES)?,
                    "shared journal message node has changed"
                );
                if let Some(stamp) = stamp {
                    let after = if self.0.len() < MAX_VERIFIED_WRITE_NODES {
                        Some(std::fs::metadata(path)?)
                    } else if self.0.contains_key(hash) {
                        // Refreshing an occupied slot needs no new space. At capacity
                        // this re-stat is optional: the bytes already matched.
                        std::fs::metadata(path).ok()
                    } else {
                        None
                    };
                    if after.as_ref().and_then(NodeStamp::of).as_ref() == Some(&stamp) {
                        self.0.insert(hash.to_owned(), stamp);
                    }
                }
                false
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                atomic_write(path, bytes)?;
                if self.0.len() < MAX_VERIFIED_WRITE_NODES
                    && let Some(stamp) = NodeStamp::of(&std::fs::metadata(path)?)
                {
                    self.0.insert(hash.to_owned(), stamp);
                }
                true
            }
            Err(error) => return Err(error.into()),
        };
        Ok(created)
    }
}

pub(super) fn unpack(
    session: &Path,
    header: JournalRecordHeader,
    kind: JournalKind,
    mut payload: Value,
    expected_bytes: usize,
    replay_cache: Option<&mut NodeCache>,
) -> Result<JournalReadRecord> {
    ensure!(
        expected_bytes <= MAX_PAYLOAD_BYTES,
        "shared journal payload exceeds maximum"
    );
    let locations = JournalEntry::stored_message_paths(kind, &payload);
    let mut projected_bytes = compact_json_len(&payload)?;
    let mut sequences = HashMap::new();
    // Only these two entries have a single independent message array.
    // Hook pools and replay readers still need their shared block origins.
    let canonical_messages = replay_cache.is_none()
        && match kind {
            JournalKind::HistoryMutated => locations.as_slice() == ["/messages"],
            JournalKind::ModelRequestRecorded => locations.as_slice() == ["/request/messages"],
            _ => false,
        };
    let mut scratch = NodeCache::default();
    let cache = replay_cache.unwrap_or(&mut scratch);
    let mut plain_messages = None;
    for location in locations {
        let Some(target) = payload
            .pointer_mut(&location)
            .filter(|value| value.is_object())
        else {
            continue;
        };
        let reference_bytes = compact_json_len(target)?;
        let sequence: Sequence = serde_json::from_value(target.take())?;
        projected_bytes = projected_bytes
            .checked_sub(reference_bytes)
            .and_then(|bytes| bytes.checked_add(sequence.json_bytes))
            .context("shared journal payload size overflow")?;
        ensure!(
            projected_bytes <= expected_bytes,
            "shared journal payload expanded beyond its size"
        );
        if canonical_messages {
            // The canonical page returns an owned JournalRecord, never block origins.
            // Accumulate its messages in reverse as the chain is authenticated;
            // no other record can reuse nodes from this one-shot chain walk.
            let count = sequence.count;
            let mut messages = Vec::new();
            visit_reverse::<false>(session, sequence, cache, |block| {
                // On the last growth, avoid reserving beyond the declared total.
                // Never let an unverified count trigger or increase a reservation.
                let cap = messages.capacity();
                if cap - messages.len() < block.messages().len() && count < cap.saturating_mul(2) {
                    messages.reserve_exact(count - messages.len());
                }
                messages.extend(block.messages().iter().rev().cloned());
            })?;
            messages.reverse();
            plain_messages = Some(messages);
        } else {
            let mut groups = Vec::new();
            visit_reverse::<true>(session, sequence, cache, |block| groups.push(block))?;
            groups.reverse();
            sequences.insert(location, SharedJournalSequence::new(groups));
        }
        *target = Value::Array(Vec::new());
    }
    ensure!(
        projected_bytes == expected_bytes,
        "shared journal payload size mismatch"
    );
    if let Some(messages) = plain_messages {
        let mut entry = JournalEntry::from_stored_kind_and_payload(kind, payload)?;
        match &mut entry {
            JournalEntry::HistoryMutated(mutation) => mutation.messages = messages,
            JournalEntry::ModelRequestRecorded(model) => model.request.messages = messages,
            _ => unreachable!("only single-array entries use the owned-page fast path"),
        }
        return Ok(header.with_entry(entry).into());
    }
    Ok(JournalReadRecord::decode_shared(
        header, kind, payload, sequences,
    )?)
}

fn visit_reverse<const KEEP_NODES: bool>(
    session: &Path,
    sequence: Sequence,
    cache: &mut NodeCache,
    mut visit: impl FnMut(SharedJournalBlock),
) -> Result<()> {
    ensure!(
        sequence.count >= GROUP_SIZE && sequence.count <= sequence.json_bytes / 2,
        "shared journal message count is invalid"
    );
    let mut next = sequence.head;
    let mut remaining = sequence.count;
    let mut total_bytes: usize = 2;
    let mut path = session.join("blobs").join("shared");
    loop {
        ensure!(
            remaining > 0,
            "shared journal message prefix has too many nodes"
        );
        push_node_file(&mut path, &next)?;
        let (messages, has_previous) = cache.read::<KEEP_NODES>(&path, &mut next)?;
        path.pop();
        let count = (remaining - 1) % GROUP_SIZE + 1;
        ensure!(
            messages.messages().len() == count,
            "shared journal node has an invalid message count"
        );
        total_bytes = total_bytes
            .checked_add(messages.json_bytes() - 2 + usize::from(remaining != sequence.count))
            .context("shared journal message size overflow")?;
        ensure!(
            total_bytes <= sequence.json_bytes,
            "shared journal messages expanded beyond their size"
        );
        visit(messages);
        remaining -= count;
        if !has_previous {
            break;
        }
    }
    ensure!(
        remaining == 0 && total_bytes == sequence.json_bytes,
        "shared journal message sequence is incomplete"
    );
    Ok(())
}

// Advance the current-hash buffer without owning another copy of a cached link.
fn follow_previous(cursor: &mut String, previous: Option<&str>) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    cursor.clear();
    cursor.push_str(previous);
    true
}

impl NodeCache {
    fn read<const KEEP_NODES: bool>(
        &mut self,
        path: &Path,
        cursor: &mut String,
    ) -> Result<(SharedJournalBlock, bool)> {
        let hash = cursor.as_str();
        let before = NodeStamp::of(&std::fs::metadata(path)?);
        if let Some(cached) = self.nodes.to_back(hash)
            && before.as_ref() == Some(&cached.stamp)
        {
            return Ok((
                cached.node.messages.clone(),
                follow_previous(cursor, cached.node.previous.as_deref()),
            ));
        }
        if let Some(stale) = self.nodes.remove(hash) {
            self.bytes -= stale.bytes;
        }
        let bytes = bounded_read(path, MAX_PAYLOAD_BYTES)?;
        ensure!(
            sha256_matches(&bytes, hash),
            "shared journal message node hash mismatch"
        );
        let node: Node<Vec<Value>> = serde_json::from_slice(&bytes)?;
        let encoded_bytes = bytes.len();
        drop(bytes);
        let node = Node {
            previous: node.previous,
            messages: SharedJournalBlock::decode(node.messages)?,
        };
        if encoded_bytes <= MAX_CACHED_BYTES
            && let Some(stamp) = before
            && NodeStamp::of(&std::fs::metadata(path)?).as_ref() == Some(&stamp)
            && KEEP_NODES
        {
            // Repeated snapshots keep reading the working prefix near the
            // current turn. Let it displace blocks from older turns.
            while self.nodes.len() >= MAX_CACHED_NODES
                || self.bytes > MAX_CACHED_BYTES - encoded_bytes
            {
                let (_, evicted) = self.nodes.pop_front().expect("cache has an entry");
                self.bytes -= evicted.bytes;
            }
            let key = hash.to_owned();
            let messages = node.messages.clone();
            let has_previous = follow_previous(cursor, node.previous.as_deref());
            self.nodes.insert(
                key,
                CachedNode {
                    stamp,
                    node,
                    bytes: encoded_bytes,
                },
            );
            self.bytes += encoded_bytes;
            return Ok((messages, has_previous));
        }
        let has_previous = if let Some(previous) = node.previous {
            *cursor = previous;
            true
        } else {
            false
        };
        Ok((node.messages, has_previous))
    }
}

fn node_path(hash: &str) -> Result<PathBuf> {
    let mut path = PathBuf::from("shared");
    push_node_file(&mut path, hash)?;
    Ok(path)
}

fn push_node_file(path: &mut PathBuf, hash: &str) -> Result<()> {
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "invalid shared journal message hash"
    );
    path.push(hash);
    path.set_extension("bin");
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use proteus_contracts::model_standard::{CanonicalMessage, MessageRole};

    #[test]
    fn verified_writer_refreshes_an_occupied_slot_when_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node");
        let bytes = b"same node contents";
        let hash = sha256_hex(bytes);
        let mut verified = VerifiedNodes::default();
        assert!(verified.ensure_node(&path, &hash, bytes).unwrap());
        for i in 1..MAX_VERIFIED_WRITE_NODES {
            verified.0.insert(i.to_string(), NodeStamp(0, 0, 0, 0, 0));
        }

        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, bytes).unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let current = NodeStamp::of(&path.metadata().unwrap());
        assert!(verified.0.get(&hash) != current.as_ref());
        assert!(!verified.ensure_node(&path, &hash, bytes).unwrap());
        assert!(verified.0.get(&hash) == current.as_ref());
        assert_eq!(verified.0.len(), MAX_VERIFIED_WRITE_NODES);
    }

    #[test]
    fn replacing_a_verified_node_charges_only_the_latest_entry() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = br#"{"previous":null,"messages":[]}"#;
        let hash = sha256_hex(bytes);
        let path = dir.path().join(node_path(&hash).unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut cache = NodeCache::default();
        for _ in 0..3 {
            let next = dir.path().join("replacement");
            std::fs::write(&next, bytes).unwrap();
            std::fs::rename(&next, &path).unwrap();
            cache.read::<true>(&path, &mut hash.clone()).unwrap();
            assert_eq!(cache.nodes.len(), 1);
            assert_eq!(cache.bytes, bytes.len());
        }
    }

    #[test]
    fn replay_cache_reuses_recent_nodes_after_reaching_the_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = dir.path().join("blobs");
        std::fs::create_dir_all(blobs.join("shared")).unwrap();
        let nodes: Vec<_> = (0..4)
            .map(|index| {
                let message = CanonicalMessage::text(
                    MessageRole::User,
                    format!("{index}{}", "x".repeat(1024 * 1024)),
                );
                let bytes = serde_json::to_vec(&Node {
                    previous: None,
                    messages: vec![message],
                })
                .unwrap();
                let hash = sha256_hex(&bytes);
                std::fs::write(blobs.join(node_path(&hash).unwrap()), bytes).unwrap();
                hash
            })
            .collect();
        let mut cache = NodeCache::default();
        let read = |index: usize, cache: &mut NodeCache| {
            let hash = &nodes[index];
            cache
                .read::<true>(&blobs.join(node_path(hash).unwrap()), &mut hash.clone())
                .unwrap();
        };
        for index in [0, 1, 2, 0, 3] {
            read(index, &mut cache);
        }
        assert!(cache.nodes.contains_key(&nodes[0]));
        assert!(!cache.nodes.contains_key(&nodes[1]));
        assert!(cache.nodes.contains_key(&nodes[2]));
        assert!(cache.nodes.contains_key(&nodes[3]));
        assert!(cache.bytes <= MAX_CACHED_BYTES);

        std::fs::write(blobs.join(node_path(&nodes[0]).unwrap()), b"changed").unwrap();
        assert!(
            cache
                .read::<true>(
                    &blobs.join(node_path(&nodes[0]).unwrap()),
                    &mut nodes[0].clone()
                )
                .is_err()
        );
        assert!(!cache.nodes.contains_key(&nodes[0]));
        assert_eq!(
            cache.bytes,
            cache.nodes.values().map(|node| node.bytes).sum::<usize>()
        );
    }
}
