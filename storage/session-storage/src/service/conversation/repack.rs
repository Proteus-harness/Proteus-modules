//! Offline rewrite of a Conversation tail. The source is never published over.
//! The caller keeps the original as the diagnostic archive.
use super::*;
use proteus_contracts::{
    contracts::{HookEvent, HookResponse, HookStepOutcome, HookTrace},
    storage::journal::{HistoryMutationKind, ModelRequestSummaryRecorded},
};
use record_store::sqlite_conversation::{
    SqliteConversationWriter, canonical_path, reserve_canonical_genesis,
};
use std::os::unix::fs::DirBuilderExt;

#[derive(Debug, Default)]
pub struct RepackReport {
    pub records: u64,
    pub suffixes: usize,
    pub requests: usize,
    pub hooks: usize,
    pub logical_bytes: u64,
    pub largest_record: usize,
}

// Only successfully projected model inputs are redundant. Policy decisions,
// failed steps, child identities and all tool/turn lifecycle records survive.
fn archive_model_input(trace: &mut HookTrace) -> bool {
    let HookEvent::BeforeModel { request: input, .. } = &mut trace.input.event else {
        return false;
    };
    let Some(HookEvent::BeforeModel {
        request: output, ..
    }) = &mut trace.output
    else {
        return false;
    };
    if !trace.steps.iter().all(|step| {
        matches!(
            step.outcome,
            HookStepOutcome::Accepted {
                response: HookResponse::ModelContext { .. }
                    | HookResponse::Continue
                    | HookResponse::ModelInstructions { .. }
            }
        )
    }) || input.messages.is_empty()
        || (!input.metadata.is_object() && !input.metadata.is_null())
        || input.tools != output.tools
        || input.metadata != output.metadata
        || input.metadata.get("proteus_archived_trace").is_some()
    {
        return false;
    }
    let marker = serde_json::json!({
        "input_messages": input.messages.len(),
        "output_messages": output.messages.len(),
        "tools": input.tools.len()
    });
    for request in [input, output] {
        request.messages = Vec::new();
        request.tools = Vec::new();
        request.metadata["proteus_archived_trace"] = marker.clone();
    }
    for step in &mut trace.steps {
        if let HookStepOutcome::Accepted {
            response: HookResponse::ModelContext { messages, .. },
        } = &mut step.outcome
        {
            *messages = Vec::new();
        }
    }
    trace.input.conversation = None;
    true
}

fn pack(entry: JournalEntry, prior: &Fold, stats: &mut RepackReport) -> Result<JournalEntry> {
    Ok(match entry {
        JournalEntry::HistoryMutated(mut change) => {
            let validation = &prior.validation;
            let prefix_len = validation.explicit_history_prefix_len();
            if change.mutation == HistoryMutationKind::Checkpoint
                && change.compaction.is_none()
                && prefix_len > 0
                && change.messages.starts_with(validation.history())
            {
                change.messages = change.messages.split_off(prefix_len);
                change.mutation = HistoryMutationKind::CheckpointSuffix { prefix_len };
                stats.suffixes += 1;
            }
            JournalEntry::HistoryMutated(change)
        }
        JournalEntry::ModelRequestRecorded(call) => {
            let request = call.request;
            let encoded_request_bytes = crate::io::compact_json_len(&request)?;
            stats.requests += 1;
            JournalEntry::ModelRequestSummaryRecorded(ModelRequestSummaryRecorded {
                exchange_id: call.exchange_id,
                owner: call.owner,
                origin: call.origin,
                model: request.model,
                operation: request.operation,
                limits: request.limits,
                reasoning: request.reasoning,
                message_count: request.messages.len(),
                tool_count: request.tools.len(),
                encoded_request_bytes,
            })
        }
        JournalEntry::HookInvoked(mut trace) => {
            if archive_model_input(&mut trace) {
                stats.hooks += 1;
            }
            JournalEntry::HookInvoked(trace)
        }
        other => other,
    })
}

#[derive(Default)]
struct RepackRecordBytes {
    bytes: Vec<u8>,
}

impl RepackRecordBytes {
    fn encode(&mut self, record: &impl serde::Serialize) -> serde_json::Result<&[u8]> {
        self.bytes.clear();
        serde_json::to_writer(&mut self.bytes, record)?;
        Ok(&self.bytes)
    }

    fn finish(&mut self) {
        // An occasional wide row must not pin its staging allocation
        // across the remainder of the offline export.
        const MAX_RETAINED_BYTES: usize = 128 * 1024;
        if self.bytes.capacity() > MAX_RETAINED_BYTES {
            self.bytes = Vec::new();
        }
    }
}

#[test]
fn offline_repack_reuses_small_record_bytes_and_releases_outliers() {
    use serde_json::json;

    let mut output = RepackRecordBytes::default();
    let small = json!({"record":"ordinary", "text":"escaped \" and UTF-8 🧭\n"});
    let expected = serde_json::to_vec(&small).unwrap();
    let first = output.encode(&small).unwrap();
    assert_eq!(first, expected);
    let pointer = first.as_ptr();
    output.finish();
    let retained = output.bytes.capacity();
    eprintln!("retained ordinary record scratch: {retained}");
    assert!(retained >= expected.len() && retained <= 128 * 1024);
    for _ in 0..1024 {
        let next = output.encode(&small).unwrap();
        assert_eq!(next, expected);
        assert_eq!(next.as_ptr(), pointer);
        output.finish();
    }

    let outlier = json!({"record":"wide", "text":"old checkpoint".repeat(50_000)});
    let expected = serde_json::to_vec(&outlier).unwrap();
    assert_eq!(output.encode(&outlier).unwrap(), expected);
    assert!(output.bytes.capacity() > 128 * 1024);
    output.finish();
    assert_eq!(output.bytes.capacity(), 0);
    assert_eq!(
        output.encode(&small).unwrap(),
        serde_json::to_vec(&small).unwrap()
    );
}

/// Build an independent, validated SQLite file. Never overwrite a source, a
/// lease inode, an active WAL, or an existing export. Use an offline copy.
pub fn export_repacked(source: &Path, destination: &Path) -> Result<RepackReport> {
    let source = source.canonicalize()?;
    let _lock = SessionWriteOwnership::acquire_slot(&source)?;
    let owner = owner(&source)?.context("missing active Conversation")?;
    let id = owner.launch.binding.session_id;
    ensure!(
        crate::identity::resolve_session_identity(&source)?.session_id == id,
        "different session identity"
    );
    let binding = prepared::carrier(&owner.launch);
    let base = owner.source_revision;
    let parent = destination
        .parent()
        .context("missing output directory")?
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&source),
        "choose a destination outside the session"
    );
    let temp = tempfile::tempdir_in(&parent)?;
    let root = temp.path().join("new");
    std::fs::DirBuilder::new().mode(0o700).create(&root)?;
    drop(SqliteConversationWriter::create(&root, &binding)?);
    let mut writer = reserve_canonical_genesis(&root, &binding, base.session_seq)?;
    let mut stats = RepackReport::default();
    let mut original = Fold::default();
    let mut packed = Fold::default();
    let mut expected = HashContext::new();
    let mut encoded = RepackRecordBytes::default();
    let (_, source_tail) = replay_rows(
        &owner,
        id,
        None,
        &|| false,
        |mut record, _| {
            let seq = record.session_seq;
            original
                .apply(id, &record)
                .with_context(|| format!("source record {seq}"))?;
            let previous = position(packed.revision());
            if seq > base.session_seq {
                record.entry = pack(record.entry, &packed, &mut stats)?;
                let bytes = encoded.encode(&record)?;
                let record_id = record.record_id;
                packed
                    .apply_replayed(id, record.into(), |_| {})
                    .with_context(|| format!("packed record {seq}"))?;
                ensure!(
                    packed.revision() == original.revision(),
                    "revision changed at {seq}"
                );
                ensure!(
                    packed.validation.explicit_history_prefix_len()
                        == original.validation.explicit_history_prefix_len(),
                    "capture boundary changed at {seq}"
                );
                writer.append(CanonicalAppend {
                    record_id,
                    previous,
                    current: position(packed.revision()),
                    body: bytes,
                })?;
                stats.records += 1;
                stats.logical_bytes += bytes.len() as u64;
                stats.largest_record = stats.largest_record.max(bytes.len());
                expected.update(bytes);
                encoded.finish();
            } else {
                packed.apply_replayed(id, record.into(), |_| {})?;
            }
            Ok(original.revision())
        },
        None,
    )?;
    ensure!(source_tail.head() == writer.head()?, "head changed");
    drop(writer);
    drop(source_tail);
    ensure!(
        original.into_resume(id) == packed.into_resume(id),
        "repacked conversation, interruptions, usage or model context differ"
    );
    let path = canonical_path(&root, &binding)?;
    let db = rusqlite::Connection::open(&path)?;
    let status: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    ensure!(status == 0, "destination busy");
    drop(db);
    let exported = CanonicalSnapshot::open(&root, &binding, base.session_seq)?;
    let mut actual = HashContext::new();
    exported.visit_after(base.session_seq, |row| {
        actual.update(row.body);
        Ok(())
    })?;
    ensure!(
        actual.finalize() == expected.finalize(),
        "export verification failed"
    );
    drop(exported);
    std::fs::File::open(&path)?.sync_all()?;
    std::fs::hard_link(path, destination)?;
    crate::io::sync_directory(&parent)?;
    Ok(stats)
}
