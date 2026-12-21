use super::*;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    static PAGE_GROWS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct PageAllocator;

#[global_allocator]
static GLOBAL: PageAllocator = PageAllocator;

unsafe impl GlobalAlloc for PageAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if size >= 4096 {
            let _ = PAGE_GROWS.try_with(|count| {
                if let Some(n) = count.get() {
                    count.set(Some(n + 1));
                }
            });
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[test]
fn mixed_utf8_page_is_copied_without_growing_its_text_buffer() {
    let input = "Welcome to the API reference: e\u{301}, параметры, 例, 🧭.\n".repeat(1200);
    let url = Url::parse("https://example.com/docs").unwrap();
    let request = Arguments {
        url: url.as_str().into(),
        format: Format::Text,
        timeout: 30,
        offset: 17,
        limit: MAX_LIMIT,
    };
    let expected = input
        .chars()
        .skip(request.offset)
        .take(request.limit)
        .collect::<String>();

    PAGE_GROWS.set(Some(0));
    let page = Page::render(url, "text/plain".into(), input.into_bytes(), &request);
    let grows = PAGE_GROWS.replace(None).unwrap();

    let page = page.unwrap();
    assert_eq!(page.text, expected);
    assert_eq!(page.next, Some(request.offset + request.limit));
    eprintln!("UTF-8 page buffer growths (≥4096 bytes): {grows}");
    assert_eq!(grows, 0);
}

#[test]
fn a_complete_plain_document_keeps_its_validated_input_buffer() {
    let input = String::from("API guide: параметры, 例, 🧭.\n");
    let original = input.as_ptr();
    let url = Url::parse("https://example.com/docs").unwrap();
    let request = Arguments {
        url: url.as_str().into(),
        format: Format::Text,
        timeout: 30,
        offset: 0,
        limit: MAX_LIMIT,
    };

    let page = Page::render(url, "text/plain".into(), input.into_bytes(), &request).unwrap();

    assert_eq!(page.text, "API guide: параметры, 例, 🧭.\n");
    assert_eq!(page.next, None);
    let reused = page.text.as_ptr() == original;
    eprintln!("complete document input buffer reused: {reused}");
    assert!(reused);
}
