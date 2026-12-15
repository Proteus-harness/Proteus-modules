//! Shared journal envelopes and byte-compatible schema-21 JSONL encoding.
use crate::io::{
    MAX_PAYLOAD_BYTES, atomic_write, bounded_read, bounded_read_with_size_hint, compact_json_len,
};
use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::domain::{ExecutionId, RecordId, SessionId, ThreadId, TurnId};
use proteus_contracts::storage::journal::{
    HistoryDecodeCache, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalKind, JournalReadRecord,
    JournalRecord, JournalRecordHeader,
};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

mod message_sequences;
mod payload;
pub(crate) use message_sequences::VerifiedNodes;

// The display stage and compact SQLite hooks retain the journal envelope.
// Each writer supplies only the payload it projects, never a second header.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record<P> {
    schema_version: u32,
    record_id: RecordId,
    session_seq: u64,
    timestamp_ms: i64,
    session_id: SessionId,
    execution_id: Option<ExecutionId>,
    thread_id: Option<ThreadId>,
    turn_id: Option<TurnId>,
    entry: Entry<P>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry<P> {
    kind: JournalKind,
    payload: P,
}

impl<P> Record<P> {
    pub(crate) fn with_payload(record: &JournalRecord, payload: P) -> Self {
        Self {
            schema_version: record.schema_version,
            record_id: record.record_id,
            session_seq: record.session_seq,
            timestamp_ms: record.timestamp_ms,
            session_id: record.session_id,
            execution_id: record.execution_id,
            thread_id: record.thread_id,
            turn_id: record.turn_id,
            entry: Entry {
                kind: record.entry.kind(),
                payload,
            },
        }
    }
}

pub(crate) fn decode_self_contained(bytes: &[u8]) -> serde_json::Result<JournalRecord> {
    let canonical_error = match serde_json::from_slice::<JournalRecord>(bytes) {
        Ok(record) => return Ok(record),
        Err(error) => error,
    };
    let record: Record<serde_json::Value> = serde_json::from_slice(bytes)?;
    if record.entry.kind != JournalKind::HookInvoked
        || record.entry.payload.get("encoding").is_none()
    {
        return Err(canonical_error);
    }
    Ok(JournalRecord {
        schema_version: record.schema_version,
        record_id: record.record_id,
        session_seq: record.session_seq,
        timestamp_ms: record.timestamp_ms,
        session_id: record.session_id,
        execution_id: record.execution_id,
        thread_id: record.thread_id,
        turn_id: record.turn_id,
        entry: JournalEntry::from_stored_kind_and_payload(record.entry.kind, record.entry.payload)?,
    })
}

#[derive(Default)]
pub(crate) struct ReplayReadCache {
    history: HistoryDecodeCache,
    messages: message_sequences::NodeCache,
}

pub(crate) const DEFAULT_BLOB_THRESHOLD: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRecord {
    schema_version: u32,
    record_id: RecordId,
    session_seq: u64,
    timestamp_ms: i64,
    session_id: SessionId,
    execution_id: Option<ExecutionId>,
    thread_id: Option<ThreadId>,
    turn_id: Option<TurnId>,
    kind: JournalKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_sequence_bytes: Option<usize>,
    #[serde(deserialize_with = "payload::read")]
    payload: StoredPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "storage", rename_all = "snake_case", deny_unknown_fields)]
enum StoredPayload {
    Inline {
        value: serde_json::Value,
    },
    Blob {
        sha256: String,
        bytes: u64,
        relative_path: PathBuf,
    },
}

#[cfg(test)]
pub(crate) fn encode(
    session: &Path,
    record: &JournalRecord,
    blob_threshold: usize,
) -> Result<(Vec<u8>, Vec<PathBuf>)> {
    encode_cached(
        session,
        record,
        blob_threshold,
        &mut VerifiedNodes::default(),
    )
}

pub(crate) fn encode_cached(
    session: &Path,
    record: &JournalRecord,
    blob_threshold: usize,
    verified: &mut VerifiedNodes,
) -> Result<(Vec<u8>, Vec<PathBuf>)> {
    let kind = record.entry.kind();
    let mut value = record.entry.stored_payload_value()?;
    let mut blobs = Vec::new();
    let expansion = message_sequences::pack(session, kind, &mut value, &mut blobs, verified)?;
    let bytes = serde_json::to_vec(&value)?;
    let expanded_bytes = bytes
        .len()
        .checked_add(expansion)
        .context("journal payload size overflow")?;
    ensure!(
        expanded_bytes <= MAX_PAYLOAD_BYTES,
        "journal payload exceeds maximum"
    );
    let (payload, inline_buffer) = if bytes.len() < blob_threshold {
        // Keep the allocation from measuring the payload; the serializer
        // still owns the complete line format.
        (StoredPayload::Inline { value }, Some(bytes))
    } else {
        // The serialized bytes now own the payload; never retain a second tree
        // while hashing and writing the external blob.
        drop(value);
        let identity = crate::blob_codec::BlobIdentity::new(&bytes)?;
        let name = PathBuf::from(format!("{}.json", identity.sha256()));
        let relative_path = Path::new("blobs").join(&name);
        let path = session.join(&relative_path);
        let packed_files = if path.try_exists()? {
            let stored = bounded_read(&path, MAX_PAYLOAD_BYTES)?;
            crate::blob_codec::verified_chunk_files(session, &stored, &identity)?
        } else {
            let packed = identity.pack(session)?;
            atomic_write(&path, packed.as_bytes())?;
            packed.chunk_files()?
        };
        blobs.extend(packed_files);
        blobs.push(name);
        let payload = StoredPayload::Blob {
            sha256: identity.into_sha256(),
            bytes: bytes.len() as u64,
            relative_path,
        };
        drop(bytes);
        (payload, None)
    };
    let stored = StoredRecord {
        schema_version: record.schema_version,
        record_id: record.record_id,
        session_seq: record.session_seq,
        timestamp_ms: record.timestamp_ms,
        session_id: record.session_id,
        execution_id: record.execution_id,
        thread_id: record.thread_id,
        turn_id: record.turn_id,
        kind,
        message_sequence_bytes: (expansion != 0).then_some(expanded_bytes),
        payload,
    };
    let mut line = if let Some(mut buffer) = inline_buffer {
        buffer.clear();
        serde_json::to_writer(&mut buffer, &stored)?;
        buffer
    } else {
        serde_json::to_vec(&stored)?
    };
    line.push(b'\n');
    Ok((line, blobs))
}

pub(crate) fn decode(
    session: &Path,
    session_id: SessionId,
    line: &[u8],
) -> Result<(JournalRecord, bool)> {
    decode_with_witness(session, session_id, line, None)
}

/// A small exact journal line and the descriptor from its successful decode.
/// Reuse still has to reopen and authenticate the external body.
pub(crate) struct ExternalWitness {
    line: Vec<u8>,
    sha256: String,
    bytes: u64,
    relative_path: PathBuf,
}

impl ExternalWitness {
    pub(crate) fn reauthenticate(&self, session: &Path, line: &[u8]) -> Result<bool> {
        if line != self.line {
            return Ok(false);
        }
        let stored = read_blob(session, &self.sha256, self.bytes, &self.relative_path)?;
        crate::blob_codec::verify_expected(session, &stored, &self.sha256, self.bytes)?;
        Ok(true)
    }
}

pub(crate) fn decode_with_witness(
    session: &Path,
    session_id: SessionId,
    line: &[u8],
    witness: Option<&mut Option<ExternalWitness>>,
) -> Result<(JournalRecord, bool)> {
    let (record, external) = decode_record(session, session_id, line, witness, None)?;
    Ok((record.into_record(), external))
}

pub(crate) fn decode_replaying(
    session: &Path,
    session_id: SessionId,
    line: &[u8],
    cache: &mut ReplayReadCache,
) -> Result<(JournalReadRecord, bool)> {
    decode_record(session, session_id, line, None, Some(cache))
}

fn decode_record(
    session: &Path,
    session_id: SessionId,
    line: &[u8],
    witness: Option<&mut Option<ExternalWitness>>,
    cache: Option<&mut ReplayReadCache>,
) -> Result<(JournalReadRecord, bool)> {
    crate::diagnostics::decoded();
    let stored: StoredRecord = serde_json::from_slice(line).context("invalid journal record")?;
    ensure!(
        stored.schema_version == JOURNAL_SCHEMA_VERSION,
        "unsupported journal schema_version {}; expected {}",
        stored.schema_version,
        JOURNAL_SCHEMA_VERSION
    );
    ensure!(
        stored.session_id == session_id,
        "journal record belongs to another session"
    );
    let header = JournalRecordHeader {
        schema_version: stored.schema_version,
        record_id: stored.record_id,
        session_seq: stored.session_seq,
        timestamp_ms: stored.timestamp_ms,
        session_id: stored.session_id,
        execution_id: stored.execution_id,
        thread_id: stored.thread_id,
        turn_id: stored.turn_id,
    };
    let value = match stored.payload {
        StoredPayload::Inline { value } => {
            // The compact Value cannot exceed 32 times its source JSON:
            // string escapes cost at most 6 bytes per decoded byte, numbers
            // need at most 24 bytes in the current serializer, and literals
            // and structural tokens cannot grow. The whole line also bounds
            // the payload source. Larger lines keep the exact size check.
            ensure!(
                line.len() <= MAX_PAYLOAD_BYTES / 32
                    || compact_json_len(&value)? <= MAX_PAYLOAD_BYTES,
                "inline payload exceeds maximum"
            );
            value
        }
        StoredPayload::Blob {
            sha256,
            bytes,
            relative_path,
        } => {
            let stored_content = read_blob(session, &sha256, bytes, &relative_path)?;
            let content =
                crate::blob_codec::unpack_expected(session, &stored_content, &sha256, bytes)?;
            if stored.message_sequence_bytes.is_none() {
                let entry = match (stored.kind, cache) {
                    (JournalKind::HistoryMutated, Some(cache)) => {
                        JournalEntry::HistoryMutated(cache.history.decode(&content)?)
                    }
                    _ => JournalEntry::from_stored_kind_and_bytes(stored.kind, &content)?,
                };
                if let Some(witness) = witness.filter(|_| line.len() <= 1024) {
                    *witness = Some(ExternalWitness {
                        line: line.to_vec(),
                        sha256,
                        bytes,
                        relative_path,
                    });
                }
                return Ok((header.with_entry(entry).into(), true));
            }
            // Only the decoded sequence references survive this arm. Release
            // both verified buffers before opening any shared nodes.
            serde_json::from_slice(&content)?
        }
    };
    if let Some(length) = stored.message_sequence_bytes {
        let record = message_sequences::unpack(
            session,
            header,
            stored.kind,
            value,
            length,
            cache.map(|cache| &mut cache.messages),
        )?;
        Ok((record, true))
    } else {
        let entry = JournalEntry::from_stored_kind_and_payload(stored.kind, value)?;
        Ok((header.with_entry(entry).into(), false))
    }
}

fn read_blob(session: &Path, sha256: &str, bytes: u64, path: &Path) -> Result<Vec<u8>> {
    validate_blob(sha256, path)?;
    ensure!(
        bytes <= MAX_PAYLOAD_BYTES as u64,
        "declared blob exceeds maximum"
    );
    bounded_read_with_size_hint(&session.join(path), MAX_PAYLOAD_BYTES, 256 * 1024)
}

fn validate_blob(hash: &str, path: &Path) -> Result<()> {
    ensure!(crate::io::is_sha256_hex(hash), "invalid blob sha256");
    let mut parts = path.components();
    if let (Some(Component::Normal(dir)), Some(Component::Normal(file)), None) =
        (parts.next(), parts.next(), parts.next())
        && dir == "blobs"
        && file
            .as_encoded_bytes()
            .strip_suffix(b".json")
            .is_some_and(|name| {
                name.iter()
                    .copied()
                    .eq(hash.bytes().map(|byte| byte.to_ascii_lowercase()))
            })
    {
        return Ok(());
    }
    bail!("journal blob path must be blobs/<sha256>.json")
}

#[cfg(test)]
#[test]
fn fresh_and_reused_canonical_blob_have_identical_journal_bytes_and_touched_paths() {
    use crate::tests::text;
    use proteus_contracts::{
        domain::{new_record_id, new_session_id, new_thread_id},
        storage::journal::{HistoryMutated, HistoryMutationKind},
    };

    let dir = tempfile::tempdir().unwrap();
    let record = JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record_id: new_record_id(),
        session_seq: 1,
        timestamp_ms: 1234,
        session_id: new_session_id(),
        execution_id: None,
        thread_id: Some(new_thread_id()),
        turn_id: None,
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Append,
            messages: vec![text(&"x".repeat(DEFAULT_BLOB_THRESHOLD))],
            compaction: None,
            tool_results: vec![],
        }),
    };
    let (line, files) = encode(dir.path(), &record, DEFAULT_BLOB_THRESHOLD).unwrap();
    let manifest_name = files.last().unwrap();
    let manifest_path = dir.path().join("blobs").join(manifest_name);
    let manifest_bytes = std::fs::read(&manifest_path).unwrap();
    let parsed_paths = crate::blob_codec::chunk_files(&manifest_bytes).unwrap();
    assert!(!parsed_paths.is_empty());
    assert_eq!(&files[..files.len() - 1], parsed_paths.as_slice());
    assert_eq!(
        encode(dir.path(), &record, DEFAULT_BLOB_THRESHOLD).unwrap(),
        (line.clone(), files)
    );
    assert_eq!(std::fs::read(manifest_path).unwrap(), manifest_bytes);
    assert_eq!(
        decode(dir.path(), record.session_id, &line).unwrap(),
        (record, true)
    );
}
