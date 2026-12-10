//! Canonical aggregate/v1 accepted payload and decisions for a verified prefix.
//! Backend code owns prefix verification, locking and durable publication.
use anyhow::{Result, ensure};
use proteus_contracts::record_store::{
    AcceptedRead, AggregateCandidate, AppendAccepted, RecordStoreReceipt,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(super) const MAX_ROWS: u64 = 4096;
const MAX_ROW_BYTES: usize = 1024;

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredAccepted {
    expected_sequence: u64,
    accepted: AggregateCandidate,
}

impl StoredAccepted {
    pub(super) fn decode(bytes: &[u8], previous_sequence: u64) -> Result<Self> {
        ensure!(bytes.len() <= MAX_ROW_BYTES, "RecordStore row too large");
        let record: Self = serde_json::from_slice(bytes)?;
        record.accepted.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            record.expected_sequence == previous_sequence && serde_json::to_vec(&record)? == bytes,
            "invalid RecordStore receipt sequence or encoding"
        );
        Ok(record)
    }

    fn receipt(self, operation_id: Uuid, sequence: u64) -> RecordStoreReceipt {
        RecordStoreReceipt {
            operation_id,
            sequence,
            accepted: self.accepted,
        }
    }
}

pub(super) type AcceptedMatch = Option<(u64, StoredAccepted)>;

pub(super) fn read_status(operation_id: Uuid, found: AcceptedMatch) -> AcceptedRead {
    match found {
        Some((sequence, stored)) => AcceptedRead::VerifiedAccepted {
            receipt: stored.receipt(operation_id, sequence),
        },
        None => AcceptedRead::VerifiedAbsent {},
    }
}

pub(super) enum Append {
    Retry(RecordStoreReceipt),
    /// Return the receipt only after the backend has durably committed the payload.
    Write {
        bytes: Vec<u8>,
        receipt: RecordStoreReceipt,
    },
}

/// `request` has passed admission; `existing` and `head` are from the same
/// complete prefix observed under the writer lock.
pub(super) fn decide_append(
    request: AppendAccepted,
    head: u64,
    existing: AcceptedMatch,
) -> Result<Append> {
    let requested = StoredAccepted {
        expected_sequence: request.expected_sequence,
        accepted: request.accepted,
    };
    // A decoded stored row already passed the size and canonical-encoding checks.
    // An equal retry has exactly that encoding and needs no temporary bytes.
    let is_retry = existing.is_some();
    if let Some((sequence, stored)) = existing
        && stored == requested
    {
        return Ok(Append::Retry(
            stored.receipt(request.operation_id, sequence),
        ));
    }
    let bytes = serde_json::to_vec(&requested)?;
    ensure!(bytes.len() <= MAX_ROW_BYTES, "RecordStore row too large");
    ensure!(
        !is_retry,
        "RecordStore retry conflicts with the original accepted result"
    );
    ensure!(
        requested.expected_sequence == head && head < MAX_ROWS,
        "RecordStore expected sequence conflict or log limit"
    );
    Ok(Append::Write {
        bytes,
        receipt: requested.receipt(request.operation_id, head + 1),
    })
}
