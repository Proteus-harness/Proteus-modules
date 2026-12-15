//! Content-addressed conversation prefixes shared by JSONL records.
use crate::io::{
    MAX_PAYLOAD_BYTES, SharedObject::MessageNode as NodeFile, atomic_write, bounded_file_eq,
    bounded_read_with_size_hint, compact_json_len, digest_hex, sha256_matches, shared_object_dir,
};
use anyhow::{Context, Result, ensure};
use hashlink::LinkedHashMap;
use proteus_contracts::model_standard::CanonicalMessage;
use proteus_contracts::storage::journal::{
    JournalEntry, JournalKind, JournalReadRecord, JournalRecordHeader, SharedJournalBlock,
    SharedJournalSequence,
};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::Metadata,
    path::{Path, PathBuf},
};

const GROUP_SIZE: usize = 16;
const MIN_SEQUENCE_BYTES: usize = 4096;
// A group of 16 × 256 KiB plus JSON just crosses 4 MiB. Reserve its actual
// file size instead of growing to 8 MiB; keep larger reads incremental.
const MAX_NODE_READ_HINT: usize = 5 * 1024 * 1024;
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
pub(crate) struct VerifiedNodes(HashMap<[u8; 32], NodeStamp>);

struct CachedNode {
    stamp: NodeStamp,
    node: Node<SharedJournalBlock>,
    bytes: usize,
}

#[derive(PartialEq, Eq)]
struct NodeStamp(u64, u64, u64, i64, i64);

impl NodeStamp {
    fn of(metadata: &Metadata) -> Option<Self> {
        let identity = crate::io::file_identity(metadata)?;
        let (seconds, nanos) = identity.changed;
        Some(Self(
            identity.device,
            identity.inode,
            metadata.len(),
            seconds,
            nanos,
        ))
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
            // Only the journal and filename need the hexadecimal spelling.
            let digest = digest(&SHA256, &bytes);
            let hash = digest_hex(digest);
            let path = shared.get_or_insert_with(|| shared_object_dir(session));
            NodeFile.push_file(path, &hash)?;
            if verified.ensure_node(
                path,
                digest.as_ref().try_into().expect("SHA-256 length"),
                &bytes,
            )? {
                files.push(NodeFile.relative(&hash)?);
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
    fn ensure_node(&mut self, path: &Path, hash: &[u8; 32], bytes: &[u8]) -> Result<bool> {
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
                        self.0.insert(*hash, stamp);
                    }
                }
                false
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                atomic_write(path, bytes)?;
                if self.0.len() < MAX_VERIFIED_WRITE_NODES
                    && let Some(stamp) = NodeStamp::of(&std::fs::metadata(path)?)
                {
                    self.0.insert(*hash, stamp);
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
            visit_reverse(session, sequence, read_page, |block| {
                // On the last growth, avoid reserving beyond the declared total.
                // Never let an unverified count trigger or increase a reservation.
                let cap = messages.capacity();
                if cap - messages.len() < block.len() && count < cap.saturating_mul(2) {
                    messages.reserve_exact(count - messages.len());
                }
                messages.extend(block.into_iter().rev());
            })?;
            messages.reverse();
            plain_messages = Some(messages);
        } else {
            let mut groups = Vec::new();
            visit_reverse(
                session,
                sequence,
                |path, cursor| {
                    let (value, has_previous) = cache.read(path, cursor)?;
                    Ok(Group {
                        count: value.messages().len(),
                        json_bytes: value.json_bytes(),
                        value,
                        has_previous,
                    })
                },
                |block| groups.push(block),
            )?;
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

// Both readers authenticate the same linked nodes and use identical chain
// checks. Only replay and hook pools need immutable shared origins.
struct Group<T> {
    value: T,
    count: usize,
    json_bytes: usize,
    has_previous: bool,
}

fn visit_reverse<T>(
    session: &Path,
    sequence: Sequence,
    mut read: impl FnMut(&Path, &mut String) -> Result<Group<T>>,
    mut visit: impl FnMut(T),
) -> Result<()> {
    ensure!(
        sequence.count >= GROUP_SIZE && sequence.count <= sequence.json_bytes / 2,
        "shared journal message count is invalid"
    );
    let mut next = sequence.head;
    let mut remaining = sequence.count;
    let mut total_bytes: usize = 2;
    let mut path = shared_object_dir(session);
    loop {
        ensure!(
            remaining > 0,
            "shared journal message prefix has too many nodes"
        );
        NodeFile.push_file(&mut path, &next)?;
        let group = read(&path, &mut next)?;
        path.pop();
        let count = (remaining - 1) % GROUP_SIZE + 1;
        ensure!(
            group.count == count,
            "shared journal node has an invalid message count"
        );
        total_bytes = total_bytes
            .checked_add(group.json_bytes - 2 + usize::from(remaining != sequence.count))
            .context("shared journal message size overflow")?;
        ensure!(
            total_bytes <= sequence.json_bytes,
            "shared journal messages expanded beyond their size"
        );
        visit(group.value);
        remaining -= count;
        if !group.has_previous {
            break;
        }
    }
    ensure!(
        remaining == 0 && total_bytes == sequence.json_bytes,
        "shared journal message sequence is incomplete"
    );
    Ok(())
}

// Reuse the cursor for cached links and move the allocation for owned links.
fn follow_link<'a>(cursor: &mut String, previous: Option<impl Into<Cow<'a, str>>>) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    match previous.into() {
        Cow::Borrowed(previous) => {
            cursor.clear();
            cursor.push_str(previous);
        }
        Cow::Owned(previous) => *cursor = previous,
    }
    true
}

// The second stat is fallible even for one-shot reads that discard the stamp.
fn cache_stamp(
    path: &Path,
    before: Option<NodeStamp>,
    encoded_bytes: usize,
) -> Result<Option<NodeStamp>> {
    if encoded_bytes <= MAX_CACHED_BYTES
        && let Some(stamp) = before
        && NodeStamp::of(&std::fs::metadata(path)?).as_ref() == Some(&stamp)
    {
        return Ok(Some(stamp));
    }
    Ok(None)
}

fn read_node(path: &Path, hash: &str) -> Result<(Node<Vec<Value>>, usize)> {
    let bytes = bounded_read_with_size_hint(path, MAX_PAYLOAD_BYTES, MAX_NODE_READ_HINT)?;
    ensure!(
        sha256_matches(&bytes, hash),
        "shared journal message node hash mismatch"
    );
    let node: Node<Vec<Value>> = serde_json::from_slice(&bytes)?;
    let encoded_bytes = bytes.len();
    drop(bytes);
    Ok((node, encoded_bytes))
}

fn read_page(path: &Path, cursor: &mut String) -> Result<Group<Vec<CanonicalMessage>>> {
    let before = NodeStamp::of(&std::fs::metadata(path)?);
    let (node, encoded_bytes) = read_node(path, cursor)?;
    // Measure the original JSON shape before moving its strings into the page.
    // As with shared blocks, a message decode error takes precedence.
    let json_bytes = compact_json_len(&node.messages);
    // A fallible collect loses the exact length of the decoded array.
    // Never reserve more than one group before verifying the chain count.
    let mut value = Vec::with_capacity(node.messages.len().min(GROUP_SIZE));
    for message in node.messages {
        value.push(CanonicalMessage::deserialize(message)?);
    }
    let json_bytes = json_bytes?;
    cache_stamp(path, before, encoded_bytes)?;
    let has_previous = follow_link(cursor, node.previous);
    Ok(Group {
        count: value.len(),
        value,
        json_bytes,
        has_previous,
    })
}

impl NodeCache {
    fn read(&mut self, path: &Path, cursor: &mut String) -> Result<(SharedJournalBlock, bool)> {
        let hash = cursor.as_str();
        let before = NodeStamp::of(&std::fs::metadata(path)?);
        if let Some(cached) = self.nodes.to_back(hash)
            && before.as_ref() == Some(&cached.stamp)
        {
            return Ok((
                cached.node.messages.clone(),
                follow_link(cursor, cached.node.previous.as_deref()),
            ));
        }
        if let Some(stale) = self.nodes.remove(hash) {
            self.bytes -= stale.bytes;
        }
        let (node, encoded_bytes) = read_node(path, hash)?;
        let node = Node {
            previous: node.previous,
            messages: SharedJournalBlock::decode(node.messages)?,
        };
        if let Some(stamp) = cache_stamp(path, before, encoded_bytes)? {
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
            let has_previous = follow_link(cursor, node.previous.as_deref());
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
        let has_previous = follow_link(cursor, node.previous);
        Ok((node.messages, has_previous))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::io::sha256_hex;
    use proteus_contracts::model_standard::{CanonicalMessage, MessageRole};

    #[test]
    fn verified_writer_refreshes_an_occupied_slot_when_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node");
        let bytes = b"same node contents";
        let hash: [u8; 32] = digest(&SHA256, bytes).as_ref().try_into().unwrap();
        let mut verified = VerifiedNodes::default();
        assert!(verified.ensure_node(&path, &hash, bytes).unwrap());
        for i in 1..MAX_VERIFIED_WRITE_NODES {
            let key = digest(&SHA256, &i.to_le_bytes());
            verified
                .0
                .insert(key.as_ref().try_into().unwrap(), NodeStamp(0, 0, 0, 0, 0));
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
        let path = dir.path().join(NodeFile.relative(&hash).unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut cache = NodeCache::default();
        for _ in 0..3 {
            let next = dir.path().join("replacement");
            std::fs::write(&next, bytes).unwrap();
            std::fs::rename(&next, &path).unwrap();
            cache.read(&path, &mut hash.clone()).unwrap();
            assert_eq!(cache.nodes.len(), 1);
            assert_eq!(cache.bytes, bytes.len());
        }
    }

    #[test]
    fn replay_cache_reuses_recent_nodes_after_reaching_the_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = dir.path().join("blobs");
        std::fs::create_dir_all(blobs.join("shared")).unwrap();
        let file = |hash: &str| blobs.join(NodeFile.relative(hash).unwrap());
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
                std::fs::write(file(&hash), bytes).unwrap();
                hash
            })
            .collect();
        let mut cache = NodeCache::default();
        let read = |index: usize, cache: &mut NodeCache| {
            let hash = &nodes[index];
            cache.read(&file(hash), &mut hash.clone()).unwrap();
        };
        for index in [0, 1, 2, 0, 3] {
            read(index, &mut cache);
        }
        assert!(cache.nodes.contains_key(&nodes[0]));
        assert!(!cache.nodes.contains_key(&nodes[1]));
        assert!(cache.nodes.contains_key(&nodes[2]));
        assert!(cache.nodes.contains_key(&nodes[3]));
        assert!(cache.bytes <= MAX_CACHED_BYTES);

        std::fs::write(file(&nodes[0]), b"changed").unwrap();
        assert!(cache.read(&file(&nodes[0]), &mut nodes[0].clone()).is_err());
        assert!(!cache.nodes.contains_key(&nodes[0]));
        assert_eq!(
            cache.bytes,
            cache.nodes.values().map(|node| node.bytes).sum::<usize>()
        );
    }
}

#[cfg(test)]
#[test]
fn shared_node_names_and_legacy_digest_shapes_stay_distinct() {
    for byte in 0..=127_u8 {
        for position in 0..64 {
            let mut hash = [b'a'; 64];
            hash[position] = byte;
            let hash = std::str::from_utf8(&hash).unwrap();
            let lower = byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
            match NodeFile.relative(hash) {
                Ok(path) => {
                    assert!(lower);
                    assert_eq!(path, Path::new("shared").join(format!("{hash}.bin")));
                }
                Err(error) => {
                    assert!(!lower);
                    assert_eq!(error.to_string(), "invalid shared journal message hash");
                }
            }
            assert_eq!(crate::io::is_sha256_hex(hash), byte.is_ascii_hexdigit());
        }
    }
    for hash in ["a".repeat(63), "a".repeat(65), "é".repeat(32)] {
        assert!(NodeFile.relative(&hash).is_err());
        assert!(!crate::io::is_sha256_hex(&hash));
    }
}
