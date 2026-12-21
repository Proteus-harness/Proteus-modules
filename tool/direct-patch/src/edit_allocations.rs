use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    fs,
};

const ROWS: usize = 4096;
const ROW: &str =
    "const GENERATED_CONFIGURATION_OPTION: &str = \"generated UTF-8 configuration: пример\";\n";
const FILE_BYTES: usize = "old\n".len() + ROWS * ROW.len();

thread_local! {
    static FILE_SIZED_ALLOCS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == FILE_BYTES {
            let _ = FILE_SIZED_ALLOCS.try_with(|count| {
                if let Some(current) = count.get() {
                    count.set(Some(current + 1));
                }
            });
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[test]
fn direct_update_does_not_duplicate_file_sized_inputs() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("generated.rs");
    let tail = ROW.repeat(ROWS);
    fs::write(&file, format!("old\n{tail}")).unwrap();
    let patch = "*** Begin Patch\n*** Update File: generated.rs\n@@\n-old\n+new\n*** End Patch";

    FILE_SIZED_ALLOCS.set(Some(0));
    let result = super::apply_patch(patch, workspace.path());
    let count = FILE_SIZED_ALLOCS.replace(None).unwrap();

    assert_eq!(result.unwrap(), "updated generated.rs");
    assert_eq!(fs::read_to_string(file).unwrap(), format!("new\n{tail}"));
    eprintln!("file-sized allocations ({FILE_BYTES} bytes): {count}");
    // The original read and the independent commit revalidation are still
    // allowed; planning/staging should not create extra full-sized copies.
    assert!(count <= 3, "patch planning duplicated file bodies");
}
