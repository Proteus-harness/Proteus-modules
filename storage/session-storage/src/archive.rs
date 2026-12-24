//! Lossless physical compaction of archived JSONL payloads under the writer lease.
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

use ::record_store::jsonl_frames::with_bounded_lf_frame;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    backend::{JSONL_JOURNAL_FILE, SQLITE_JOURNAL_FILE},
    blob_codec,
    io::{MAX_PAYLOAD_BYTES, atomic_write, bounded_read},
    lease::SessionWriteOwnership,
};

/// Counts only directly referenced payload files. Shared content is reported separately.
#[derive(Debug, Default, Serialize)]
pub struct ArchiveCompaction {
    pub payloads: usize,
    pub compacted: usize,
    pub original_bytes: u64,
    pub stored_bytes: u64,
    pub shared_bytes: u64,
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    payload: Payload<'a>,
}

#[derive(Deserialize)]
#[serde(tag = "storage", rename_all = "snake_case")]
enum Payload<'a> {
    Inline {},
    Blob {
        #[serde(borrow)]
        sha256: Cow<'a, str>,
        bytes: u64,
        #[serde(borrow)]
        relative_path: Cow<'a, str>,
    },
}

fn archive_reader<R: Read>(input: R, journal_bytes: u64) -> BufReader<R> {
    // Large archived histories can contain multi-block inline records.
    // Keep the small default for ordinary short journals.
    if journal_bytes >= 1024 * 1024 {
        BufReader::with_capacity(64 * 1024, input)
    } else {
        BufReader::new(input)
    }
}

fn read_envelope<T>(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    visit: impl FnOnce(Envelope<'_>) -> Result<T>,
) -> Result<Option<T>> {
    const MAX_LINE: usize = MAX_PAYLOAD_BYTES * 2;
    with_bounded_lf_frame(reader, line, MAX_LINE, |frame| {
        ensure!(
            frame.len() <= MAX_LINE && frame.ends_with(b"\n"),
            "archive contains an incomplete or oversized journal record"
        );
        visit(serde_json::from_slice(frame)?)
    })
}

fn archive_payloads(reader: &mut impl BufRead) -> Result<BTreeMap<String, u64>> {
    let mut payloads = BTreeMap::new();
    let mut line = Vec::new();
    while read_envelope(reader, &mut line, |envelope| {
        if let Payload::Blob {
            sha256,
            bytes,
            relative_path,
        } = envelope.payload
        {
            ensure!(
                crate::io::is_sha256_hex(&sha256),
                "invalid archive payload hash"
            );
            ensure!(
                crate::io::journal_blob_stem(Path::new(relative_path.as_ref()))
                    == Some(sha256.as_bytes()),
                "archive payload path differs from its hash"
            );
            ensure!(
                bytes <= MAX_PAYLOAD_BYTES as u64,
                "archive payload exceeds maximum"
            );
            // Long archived journals can reference the same payload many times.
            // Own the plain decoded spelling only on the first observed reference.
            if let Some(previous) = payloads.get(sha256.as_ref()) {
                ensure!(*previous == bytes, "archive payload has conflicting sizes");
            } else {
                payloads.insert(sha256.into_owned(), bytes);
            }
        }
        Ok(())
    })?
    .is_some()
    {}
    Ok(payloads)
}

/// Rewrite each referenced blob atomically while preserving journal bytes and payload hashes.
/// An interrupted invocation can be repeated. Existing unpacked payloads remain readable.
pub fn compact_jsonl_archive(session: &Path) -> Result<ArchiveCompaction> {
    let session = std::fs::canonicalize(session)?;
    let _ownership = SessionWriteOwnership::acquire_slot(&session)?;
    crate::service::check_legacy_archive(&session)?;
    crate::identity::resolve_session_identity(&session)?;
    ensure!(
        !session.join(SQLITE_JOURNAL_FILE).try_exists()?,
        "archive compaction requires a JSONL session"
    );
    let journal = session.join(JSONL_JOURNAL_FILE);
    let input = File::open(&journal)?;
    let journal_bytes = input.metadata().map_or(0, |metadata| metadata.len());
    let mut reader = archive_reader(input, journal_bytes);
    let payloads = archive_payloads(&mut reader)?;
    // Do not retain the scan buffer while loading and repacking payload blobs.
    drop(reader);
    let mut report = ArchiveCompaction::default();
    for (hash, expected_bytes) in payloads {
        let path = session.join("blobs").join(format!("{hash}.json"));
        let stored = bounded_read(&path, MAX_PAYLOAD_BYTES)?;
        let packed = blob_codec::compact_archive_payload(&session, &stored, hash, expected_bytes)?;
        report.payloads += 1;
        report.original_bytes += expected_bytes;
        if let Some(packed) = packed {
            atomic_write(&path, &packed)
                .with_context(|| format!("replace archive payload {}", path.display()))?;
            report.compacted += 1;
            report.stored_bytes += packed.len() as u64;
        } else {
            report.stored_bytes += stored.len() as u64;
        }
    }
    let shared = session.join("blobs/shared");
    if shared.is_dir() {
        for entry in std::fs::read_dir(shared)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                report.shared_bytes += entry.metadata()?.len();
            }
        }
    }
    crate::StorageService::new(crate::BackendKind::Jsonl).prime_catalog(&session)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_archive_batches_physical_reads_without_changing_record_boundaries() {
        struct Counted<'a> {
            input: &'a [u8],
            reads: usize,
        }
        impl Read for Counted<'_> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                self.input.read(output)
            }
        }

        let padding = "x".repeat(1024 * 1024);
        let large = format!(r#"{{"payload":{{"storage":"inline","text":"{padding}"}}}}"#);
        let small = r#"{"payload":{"storage":"inline"}}"#;
        let bytes = format!("{large}\n{small}\n");
        let mut reader = archive_reader(
            Counted {
                input: bytes.as_bytes(),
                reads: 0,
            },
            bytes.len() as u64,
        );
        let mut spill = Vec::new();
        for _ in 0..2 {
            assert!(matches!(
                read_envelope(&mut reader, &mut spill, |envelope| Ok(matches!(
                    envelope.payload,
                    Payload::Inline {}
                )))
                .unwrap(),
                Some(true)
            ));
        }
        assert!(
            read_envelope(&mut reader, &mut spill, |_| Ok(()))
                .unwrap()
                .is_none()
        );
        let reads = reader.get_ref().reads;
        assert!(reads <= 18, "archive needed {reads} physical reads");
        let small = archive_reader(small.as_bytes(), small.len() as u64);
        assert_eq!(small.capacity(), BufReader::new(&b""[..]).capacity());
    }

    #[test]
    fn repeated_archive_references_borrow_plain_fields_and_keep_escaped_forms() {
        let hash = "a".repeat(64);
        let plain = format!(
            "{{\"payload\":{{\"storage\":\"blob\",\"sha256\":\"{hash}\",\"bytes\":123,\"relative_path\":\"blobs/{hash}.json\"}}}}\n"
        );
        let copies = plain.repeat(4096);
        let mut reader = BufReader::new(copies.as_bytes());
        let mut spill = Vec::new();
        let mut borrowed = 0;
        while let Some(pair) = read_envelope(&mut reader, &mut spill, |envelope| {
            let Payload::Blob {
                sha256,
                relative_path,
                ..
            } = envelope.payload
            else {
                panic!("expected blob");
            };
            Ok(usize::from(matches!(sha256, Cow::Borrowed(_)))
                + usize::from(matches!(relative_path, Cow::Borrowed(_))))
        })
        .unwrap()
        {
            borrowed += pair;
        }
        eprintln!("borrowed plain archive reference fields: {borrowed}");
        assert_eq!(borrowed, 8192);

        let escaped = plain.replace("blobs/", "blobs\\u002f");
        let mixed = format!("{copies}{escaped}");
        assert_eq!(
            archive_payloads(&mut BufReader::new(mixed.as_bytes())).unwrap(),
            BTreeMap::from([(hash, 123)])
        );
        let conflict = format!("{plain}{}", escaped.replace(":123", ":124"));
        assert!(
            archive_payloads(&mut BufReader::new(conflict.as_bytes()))
                .unwrap_err()
                .to_string()
                .contains("conflicting sizes")
        );
    }

    use crate::{BackendKind, StorageService};
    use proteus_contracts::{
        contracts::{
            SessionStorageRequest, SessionStorageResponse, StorageCommit, StorageRecordAttribution,
        },
        domain::{new_record_id, new_session_id, new_thread_id},
        model_standard::{CanonicalMessage, MessageRole},
        storage::journal::{HistoryMutated, HistoryMutationKind, JournalEntry},
    };

    #[test]
    fn compaction_preserves_journal_snapshot_and_is_repeatable() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let service = StorageService::new(BackendKind::Jsonl);
        let SessionStorageResponse::Session { descriptor } = service
            .execute(SessionStorageRequest::Create {
                config_root: root.path().into(),
                workspace_path: workspace.path().into(),
                session_id: new_session_id(),
                parent_session_id: None,
            })
            .unwrap()
        else {
            panic!()
        };
        let SessionStorageResponse::Writer { lease, revision } = service
            .execute(SessionStorageRequest::AcquireWriter {
                session: descriptor.session.clone(),
            })
            .unwrap()
        else {
            panic!()
        };
        let message =
            CanonicalMessage::text(MessageRole::User, "shared history payload ".repeat(30_000));
        service
            .execute(SessionStorageRequest::Commit {
                commit: StorageCommit {
                    lease: lease.clone(),
                    operation_id: new_record_id(),
                    expected: revision,
                    timestamp_ms: 1,
                    attribution: StorageRecordAttribution {
                        execution_id: None,
                        thread_id: Some(new_thread_id()),
                        turn_id: None,
                    },
                    entry: JournalEntry::HistoryMutated(HistoryMutated {
                        previous_revision: 0,
                        new_revision: 1,
                        mutation: HistoryMutationKind::Append,
                        messages: vec![message.clone()],
                        compaction: None,
                        tool_results: vec![],
                    }),
                },
            })
            .unwrap();
        let dir = descriptor.local_path.unwrap();
        // Build an existing unpacked archive through the normal writer first.
        for entry in std::fs::read_dir(dir.join("blobs")).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let stored = std::fs::read(&path).unwrap();
                let original = blob_codec::unpack(&dir, &stored).unwrap();
                std::fs::write(path, original).unwrap();
            }
        }
        let before = std::fs::read(dir.join("journal.jsonl")).unwrap();
        assert!(
            compact_jsonl_archive(&dir).is_err(),
            "active writer excludes archive mutation"
        );
        service
            .execute(SessionStorageRequest::ReleaseWriter { lease })
            .unwrap();
        let report = compact_jsonl_archive(&dir).unwrap();
        assert_eq!(report.payloads, 1);
        assert_eq!(report.compacted, 1);
        assert_eq!(std::fs::read(dir.join("journal.jsonl")).unwrap(), before);
        assert_eq!(compact_jsonl_archive(&dir).unwrap().compacted, 0);
        let reopened = StorageService::new(BackendKind::Jsonl);
        let SessionStorageResponse::Snapshot { snapshot } = reopened
            .execute(SessionStorageRequest::OpenSnapshot {
                session: descriptor.session,
            })
            .unwrap()
        else {
            panic!()
        };
        let SessionStorageResponse::Conversation { conversation } = reopened
            .execute(SessionStorageRequest::ReadConversation {
                snapshot,
                point: proteus_contracts::contracts::StorageHistoryPoint::Current,
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(conversation.messages, vec![message]);
    }
}
