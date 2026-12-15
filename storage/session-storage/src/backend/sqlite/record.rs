//! Self-contained SQLite rows with the explicit durable payload representation.
use crate::codec::{Record, decode_self_contained};
use anyhow::{Result, ensure};
use proteus_contracts::domain::SessionId;
use proteus_contracts::storage::journal::{JOURNAL_SCHEMA_VERSION, JournalEntry, JournalRecord};

pub(super) fn encode(record: &JournalRecord) -> serde_json::Result<Vec<u8>> {
    if !matches!(&record.entry, JournalEntry::HookInvoked(_)) {
        return serde_json::to_vec(record);
    }
    serde_json::to_vec(&Record::with_payload(
        record,
        record.entry.stored_payload_value()?,
    ))
}

pub(super) fn decode_for_session(
    id: SessionId,
    sequence: u64,
    bytes: &[u8],
) -> Result<JournalRecord> {
    crate::diagnostics::decoded();
    ensure!(
        bytes.len() <= crate::io::MAX_PAYLOAD_BYTES * 2,
        "SQLite record exceeds maximum"
    );
    let record = decode_self_contained(bytes)?;
    ensure!(
        record.session_seq == sequence
            && record.session_id == id
            && record.schema_version == JOURNAL_SCHEMA_VERSION,
        "SQLite journal record identity mismatch"
    );
    Ok(record)
}
