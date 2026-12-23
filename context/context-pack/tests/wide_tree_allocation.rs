// The allocation probe lives in a separate binary from the context tests.
#[path = "../src/workspace_files.rs"]
mod workspace_files;
use workspace_files::render_workspace_tree;

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

struct Probe;
thread_local! {
    static MAX_ALLOC: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record(size: usize) {
    let _ = MAX_ALLOC.try_with(|cell| {
        if let Some(current) = cell.get() {
            cell.set(Some(current.max(size)));
        }
    });
}

#[global_allocator]
static ALLOCATOR: Probe = Probe;

unsafe impl GlobalAlloc for Probe {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { System.realloc(pointer, layout, new_size) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[test]
fn wide_tree_retains_only_lexical_prefix_needed_by_budget() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for index in (0..2_400).rev() {
        std::fs::write(root.join(format!("note{index:04}.rs")), []).unwrap();
    }
    std::fs::create_dir(root.join("group")).unwrap();
    std::fs::write(root.join("group/plan.txt"), []).unwrap();
    let skip = ["note0001.rs".into()];

    MAX_ALLOC.set(Some(0));
    let result = render_workspace_tree(root, 6, 1, &skip, &|| Ok(()));
    let peak = MAX_ALLOC.replace(None).unwrap();
    assert_eq!(
        result.unwrap(),
        "group/\ngroup/plan.txt\nnote0000.rs\nnote0002.rs\nnote0003.rs\nnote0004.rs"
    );
    println!("Wide tree largest allocation request: {peak} bytes");
    assert!(peak <= 16 * 1024, "small prefix staged the whole directory");
}
