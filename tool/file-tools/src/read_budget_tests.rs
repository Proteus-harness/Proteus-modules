use super::*;
use std::{cell::Cell, io::Cursor, rc::Rc};

struct Counted<R> {
    inner: R,
    consumed: Rc<Cell<usize>>,
}
impl<R: Read> Read for Counted<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(bytes)?;
        self.consumed.set(self.consumed.get() + read);
        Ok(read)
    }
}

#[test]
fn line_limit_stops_before_an_enormous_tail_and_does_not_claim_total_lines() {
    let consumed = Rc::new(Cell::new(0));
    let input = Cursor::new(b"one\n").chain(std::io::repeat(b'x').take(1 << 30));
    let reader = BufReader::new(Counted {
        inner: input,
        consumed: consumed.clone(),
    });
    let (output, metadata) = render_range(
        reader,
        Path::new("synthetic"),
        ReadOptions {
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(output, "one");
    assert!(metadata["total_lines"].is_null());
    assert_eq!(metadata["truncated"], true);
    assert_eq!(
        consumed.get(),
        4,
        "the tail must not be read just to count lines"
    );
}

#[test]
fn every_range_option_preserves_output_and_line_byte_budgets() {
    for options in [
        ReadOptions {
            start_line: Some(1),
            ..Default::default()
        },
        ReadOptions {
            line_numbers: true,
            ..Default::default()
        },
        ReadOptions {
            limit: Some(1),
            ..Default::default()
        },
    ] {
        let consumed = Rc::new(Cell::new(0));
        let reader = BufReader::new(Counted {
            inner: std::io::repeat(b'x'),
            consumed: consumed.clone(),
        });
        let (output, metadata) = render_range(reader, Path::new("infinite-line"), options).unwrap();
        assert!(output.len() as u64 <= MAX_READ_FILE_BYTES);
        assert_eq!(metadata["truncated"], true);
        assert!(metadata["total_lines"].is_null());
        assert!(consumed.get() as u64 <= MAX_READ_FILE_BYTES + 8192);
    }
}

#[test]
fn skipping_a_huge_prefix_is_bounded_and_utf8_truncation_is_valid() {
    // One complete extra line distinguishes hitting the scan budget from EOF.
    let mut reader = Cursor::new("x\n".repeat(MAX_RANGE_SCAN_BYTES as usize / 2 + 1));
    let (output, metadata) = render_range(
        &mut reader,
        Path::new("huge-prefix"),
        ReadOptions {
            start_line: Some(usize::MAX),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(output.is_empty());
    assert_eq!(metadata["scanned_bytes"], MAX_RANGE_SCAN_BYTES);
    assert_eq!(metadata["truncation_reason"], "scan_budget");
    assert_eq!(reader.position(), MAX_RANGE_SCAN_BYTES);
    drop(reader);
    let reader = Cursor::new("я".repeat(MAX_READ_FILE_BYTES as usize));
    let (output, metadata) = render_range(
        reader,
        Path::new("utf8-line"),
        ReadOptions {
            line_numbers: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(output.len() as u64 <= MAX_READ_FILE_BYTES);
    assert!(output.starts_with("1\tя"));
    assert_eq!(metadata["truncated"], true);
}

#[test]
fn full_read_rechecks_the_actual_bytes_instead_of_trusting_old_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("grown");
    std::fs::write(&path, vec![b'x'; MAX_READ_FILE_BYTES as usize + 1]).unwrap();
    assert!(read_full(&path, 1).unwrap_err().contains("budget"));
}

#[test]
fn numbered_ranges_count_wider_prefixes_before_appending() {
    let budget = MAX_READ_FILE_BYTES as usize;
    let head = (1..=8).map(|n| format!("{n}\tx\n")).collect::<String>();
    // At line 10, the separator and prefix cost four bytes, not three.
    for spare in [4, 5] {
        let filler = "a".repeat(budget - spare - head.len() - "9\t".len());
        let source = format!("{}{filler}\nyZ\n", "x\n".repeat(8));
        let (output, metadata) = render_range(
            Cursor::new(source),
            Path::new("number-width"),
            ReadOptions {
                line_numbers: true,
                ..Default::default()
            },
        )
        .unwrap();
        let suffix = if spare == 5 { "\n10\ty" } else { "" };
        assert_eq!(output, format!("{head}9\t{filler}{suffix}"));
        assert_eq!(metadata["returned_lines"], if spare == 5 { 10 } else { 9 });
        assert_eq!(metadata["truncation_reason"], "output_budget");
    }
}

#[test]
fn long_skipped_lines_do_not_size_the_selected_line_scratch() {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        io::Write,
    };

    struct ProbeAlloc;
    thread_local! {
        static LARGEST: Cell<Option<usize>> = const { Cell::new(None) };
    }
    #[global_allocator]
    static ALLOCATOR: ProbeAlloc = ProbeAlloc;
    fn record(size: usize) {
        let _ = LARGEST.try_with(|largest| {
            if let Some(previous) = largest.get() {
                largest.set(Some(previous.max(size)));
            }
        });
    }
    unsafe impl GlobalAlloc for ProbeAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record(size);
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("events.log");
    let mut file = File::create(&path).unwrap();
    let mut skipped_bytes = 0;
    let row = vec![b'x'; 1024 * 1024];
    for end in [b"\n" as &[u8], b"\r\n", b"\n"] {
        file.write_all(&row).unwrap();
        file.write_all(end).unwrap();
        skipped_bytes += row.len() + end.len();
    }
    let target = "выбранный сегмент 🦀\r\n";
    file.write_all(target.as_bytes()).unwrap();
    drop(file);

    LARGEST.set(Some(0));
    let result = render_read_output_streaming(
        &path,
        ReadOptions {
            start_line: Some(4),
            limit: Some(1),
            line_numbers: true,
        },
    );
    let peak_request = LARGEST.replace(None).unwrap();
    let (output, metadata) = result.unwrap();
    assert_eq!(output, "4\tвыбранный сегмент 🦀");
    assert_eq!(metadata["scanned_bytes"], skipped_bytes + target.len());
    assert_eq!(metadata["returned_lines"], 1);
    assert_eq!(metadata["truncation_reason"], "line_limit");
    println!(
        "largest temporary allocation request in ranged regular-file read: {peak_request} bytes"
    );
    assert!(
        peak_request <= 32 * 1024,
        "skipped log content required a large allocation"
    );
}
