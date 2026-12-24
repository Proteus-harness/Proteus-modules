// Compile the exact preflight projection in an isolated allocator test target.
#[allow(dead_code)]
#[path = "../src/message_text.rs"]
mod message_text;

use proteus_contracts::{
    domain::{FileSearchResult, HostedToolActivity, HostedToolStatus},
    model_standard::{CanonicalMessage, ContentPart, MessageRole},
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    static LARGE_ALLOCATION_BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}

struct AllocationCounter;

impl AllocationCounter {
    fn observe(size: usize) {
        if size >= 512 * 1024 {
            let _ = LARGE_ALLOCATION_BYTES.try_with(|counter| {
                if let Some(bytes) = counter.get() {
                    counter.set(Some(bytes + size));
                }
            });
        }
    }
}

#[global_allocator]
static ALLOCATOR: AllocationCounter = AllocationCounter;

unsafe impl GlobalAlloc for AllocationCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::observe(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        Self::observe(size);
        unsafe { System.realloc(pointer, layout, size) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[test]
fn compaction_preflight_counts_hosted_file_search_without_retaining_rendered_json() {
    let activity = HostedToolActivity::FileSearch {
        id: "fixture".into(),
        status: HostedToolStatus::Completed,
        queries: vec!["ordinary reports".into()],
        results: vec![FileSearchResult::new(
            "report",
            Some("отчёт.md".into()),
            Some(0.95),
            Some("Read \"café\" and путь 🦀\n".repeat(40_000)),
            serde_json::json!({"kind": "report"}),
        )],
    };
    let message = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Text {
                text: "prefix".into(),
            },
            ContentPart::HostedToolActivity { activity },
            ContentPart::Text {
                text: "suffix".into(),
            },
        ],
    );
    let rendered = message_text::message_text(&message).unwrap();
    assert!(rendered.starts_with("prefix\nprovider-hosted tool file_search: "));
    assert!(rendered.ends_with("\nsuffix"));

    LARGE_ALLOCATION_BYTES.set(Some(0));
    let length = message_text::message_text_len(&message);
    let allocated = LARGE_ALLOCATION_BYTES.replace(None).unwrap();
    println!("large allocation requests: {allocated} bytes; exact display: {length:?}");
    assert_eq!(length, Some(rendered.len()));
    assert_eq!(allocated, 0, "sizing must not allocate a rendered body");
}
