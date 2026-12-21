#![cfg(feature = "private-conversation")]

#[path = "../src/commit_reply.rs"]
#[allow(dead_code)]
mod commit_reply;

use proteus_contracts::{
    contracts::{
        SessionLocator, SessionStorageRequest, SessionStorageResponse, StorageCommit,
        StorageCommitAck, StorageRecordAttribution, StorageRevision, StorageWriterLease,
    },
    domain::{new_record_id, new_session_id},
    model_standard::{CanonicalMessage, MessageRole},
    storage::journal::{
        HistoryMutated, HistoryMutationKind, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalRecord,
    },
};
use record_store::object_io::sha256_hex;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    time::Instant,
};

struct AllocationProbe;
static MEASURE: AtomicBool = AtomicBool::new(false);
static MAX_REQUEST: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: AllocationProbe = AllocationProbe;

unsafe impl GlobalAlloc for AllocationProbe {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if MEASURE.load(Relaxed) {
            MAX_REQUEST.fetch_max(layout.size(), Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if MEASURE.load(Relaxed) {
            MAX_REQUEST.fetch_max(size, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn observe<T>(operation: impl FnOnce() -> T) -> (T, usize, u128) {
    assert!(!MEASURE.swap(true, Relaxed));
    MAX_REQUEST.store(0, Relaxed);
    let start = Instant::now();
    let value = operation();
    let elapsed = start.elapsed().as_micros();
    MEASURE.store(false, Relaxed);
    (value, MAX_REQUEST.load(Relaxed), elapsed)
}

fn request(text: String) -> SessionStorageRequest {
    let mut row = CanonicalMessage::text(MessageRole::User, text);
    row.metadata = serde_json::json!({"fixture": [null, 3.25, "é🦀", {"escaped": "\n"}]}).into();
    SessionStorageRequest::Commit {
        commit: StorageCommit {
            lease: StorageWriterLease {
                session: SessionLocator {
                    session_id: new_session_id(),
                    key: "fixture".into(),
                },
                token: new_record_id(),
                generation: new_record_id(),
            },
            operation_id: new_record_id(),
            expected: StorageRevision::default(),
            timestamp_ms: 42,
            attribution: StorageRecordAttribution {
                execution_id: None,
                thread_id: None,
                turn_id: None,
            },
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 0,
                new_revision: 1,
                mutation: HistoryMutationKind::Append,
                messages: vec![row],
                compaction: None,
                tool_results: vec![],
            }),
        },
    }
}

fn entry(request: &SessionStorageRequest) -> &JournalEntry {
    let SessionStorageRequest::Commit { commit } = request else {
        unreachable!()
    };
    &commit.entry
}

#[test]
fn compact_digest_keeps_exact_wire_and_avoids_a_full_temporary_buffer() {
    let fixed = serde_json::to_vec(entry(&request(String::new())))
        .unwrap()
        .len();
    for width in [65_535, 65_536, 65_537] {
        let r = request("a".repeat(width - fixed));
        let bytes = serde_json::to_vec(entry(&r)).unwrap();
        assert_eq!(bytes.len(), width);
        let expected = (width >= 65_536).then(|| sha256_hex(&bytes));
        assert_eq!(commit_reply::request_digest(&r), expected);
    }
    for width in [256, 4096] {
        let r = request("x".repeat(width));
        let (_, legacy_peak, _) = observe(|| serde_json::to_vec(entry(&r)).unwrap());
        let (digest, peak, _) = observe(|| commit_reply::request_digest(&r));
        assert!(digest.is_none());
        assert!(peak <= legacy_peak, "small commit used more scratch space");
    }
    for text in [
        "plain transcript ".repeat(480_000),
        "escaped \"tool\"\n🦀 ".repeat(385_000),
    ] {
        let r = request(text);
        let (expected, old_peak, old_us) =
            observe(|| sha256_hex(&serde_json::to_vec(entry(&r)).unwrap()));
        let (actual, peak, us) = observe(|| commit_reply::request_digest(&r));
        assert_eq!(actual.as_deref(), Some(expected.as_str()));
        eprintln!(
            "request allocation {old_peak} -> {peak} bytes; isolated elapsed {old_us} -> {us} us"
        );
        let SessionStorageRequest::Commit { commit } = r else {
            unreachable!()
        };
        let revision = StorageRevision {
            session_seq: 1,
            history_revision: 1,
        };
        let response = SessionStorageResponse::Committed {
            ack: StorageCommitAck {
                operation_id: commit.operation_id,
                revision,
                record: JournalRecord {
                    schema_version: JOURNAL_SCHEMA_VERSION,
                    record_id: commit.operation_id,
                    session_seq: 1,
                    timestamp_ms: commit.timestamp_ms,
                    session_id: commit.lease.session.session_id,
                    execution_id: None,
                    thread_id: None,
                    turn_id: None,
                    entry: commit.entry,
                },
            },
        };
        let (reply, fallback_peak, _) =
            observe(|| commit_reply::compact(&response, expected.clone(), false));
        assert_eq!(reply.unwrap()["entry_sha256"], expected);
        assert!(commit_reply::compact(&response, "different".into(), false).is_none());
        assert!(
            peak.max(fallback_peak) <= 64 * 1024,
            "whole JSON temporary backing allocation"
        );
    }
}
