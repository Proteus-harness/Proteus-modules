//! An unchanged large entry can be reconstructed from the initiating commit.
use proteus_module_sdk::contracts::{
    contracts::{SessionStorageRequest, SessionStorageResponse, StorageRecordAttribution},
    storage::journal::JournalEntry,
};
use record_store::object_io::sha256_written_if_at_least;
use serde_json::{Value, json};

pub(super) const FEATURE: &str = "compact_commit_ack";
const MIN_COMPACT_ENTRY_BYTES: usize = 64 * 1024;

pub(super) fn request_digest(request: &SessionStorageRequest) -> Option<String> {
    let SessionStorageRequest::Commit { commit } = request else {
        return None;
    };
    if !matches!(
        commit.entry,
        JournalEntry::HistoryMutated(_)
            | JournalEntry::ModelRequestRecorded(_)
            | JournalEntry::HookInvoked(_)
    ) {
        return None;
    }
    entry_digest(&commit.entry, MIN_COMPACT_ENTRY_BYTES)
}

pub(super) fn compact(
    response: &SessionStorageResponse,
    expected_digest: String,
    unchanged: bool,
) -> Option<Value> {
    let SessionStorageResponse::Committed { ack } = response else {
        return None;
    };
    let record = &ack.record;
    if !unchanged && entry_digest(&record.entry, 0)? != expected_digest {
        // Redaction and image-path rebinding must return the actual entry.
        return None;
    }
    Some(json!({
        "result": "committed_unchanged",
        "operation_id": ack.operation_id,
        "revision": ack.revision,
        "schema_version": record.schema_version,
        "record_id": record.record_id,
        "session_seq": record.session_seq,
        "timestamp_ms": record.timestamp_ms,
        "session_id": record.session_id,
        "attribution": StorageRecordAttribution {
            execution_id: record.execution_id,
            thread_id: record.thread_id,
            turn_id: record.turn_id,
        },
        "entry_sha256": expected_digest,
    }))
}

fn entry_digest(entry: &JournalEntry, minimum: usize) -> Option<String> {
    sha256_written_if_at_least(minimum, |out| {
        serde_json::to_writer(out, entry).map_err(std::io::Error::other)
    })
    .ok()
    .flatten()
}

pub(super) const PREFIX: &str = "commit_prefix_v1";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Prefix {
    references: Vec<(usize, uuid::Uuid)>,
    entry_sha256: String,
}

// A miss never executes a write. The normal complete request can then
// retry with the same operation ID, including after a worker restart.
pub(super) fn expand(
    service: &session_storage::StorageService,
    request: &mut SessionStorageRequest,
    prefix: Prefix,
) -> Option<String> {
    #[cfg(not(unix))]
    {
        let _ = (service, request, prefix);
        None
    }
    #[cfg(unix)]
    {
        let SessionStorageRequest::Commit { commit } = request else {
            return None;
        };
        let saved = service.commit_prefix(commit, &prefix.references)?;
        let suffix = match &mut commit.entry {
            JournalEntry::HistoryMutated(change)
                if change.mutation
                    == proteus_contracts::storage::journal::HistoryMutationKind::Checkpoint
                    && change.compaction.is_none() =>
            {
                &mut change.messages
            }
            JournalEntry::ModelRequestRecorded(model) => &mut model.request.messages,
            _ => return None,
        };
        let mut expanded = Vec::with_capacity(saved.len() + suffix.len());
        let mut inline = std::mem::take(suffix).into_iter();
        for ((index, _), message) in prefix.references.into_iter().zip(saved) {
            let skip = index.checked_sub(expanded.len())?;
            if skip > inline.len() {
                return None;
            }
            expanded.extend(inline.by_ref().take(skip));
            expanded.push(message);
        }
        expanded.extend(inline);
        *suffix = expanded;
        let digest = request_digest(request)?;
        (digest == prefix.entry_sha256).then_some(digest)
    }
}
