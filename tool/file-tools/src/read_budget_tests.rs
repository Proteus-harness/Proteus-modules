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

#[test]
fn ranged_read_does_not_retain_the_unreturnable_suffix_of_the_last_line() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("build.log");
    let row = format!("{}\r\n", "x".repeat(4094));
    let first = row.repeat(511);
    let last = format!("{}\r\n", "я".repeat(800_000));
    std::fs::write(&path, format!("{first}{last}")).unwrap();
    PEAK_SELECTED_PREFIX.with(|peak| peak.set(0));
    let (output, metadata) = render_read_output_streaming(
        &path,
        ReadOptions {
            start_line: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let expected = format!("{first}{}", "я".repeat(2048));
    assert!(output == expected);
    assert_eq!(metadata["truncation_reason"], "output_budget");
    assert_eq!(metadata["scanned_bytes"], first.len() + last.len());
    assert_eq!(metadata["returned_lines"], 512);
    let peak = PEAK_SELECTED_PREFIX.with(Cell::get);
    println!("largest selected prefix length = {peak}");
    assert!(peak <= 4098);
}

#[test]
fn deep_ranged_read_skips_short_prefix_rows_in_buffer_batches() {
    struct BufferProbe<R> {
        inner: R,
        fills: usize,
    }
    impl<R: BufRead> Read for BufferProbe<R> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(bytes)
        }
    }
    impl<R: BufRead> BufRead for BufferProbe<R> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            self.fills += 1;
            self.inner.fill_buf()
        }
        fn consume(&mut self, count: usize) {
            self.inner.consume(count);
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("build.log");
    let skipped_rows = 65_536;
    let prefix = "é\r\n".repeat(skipped_rows);
    std::fs::write(&path, format!("{prefix}первая\r\nsecond\nignored")).unwrap();
    let mut reader = BufferProbe {
        inner: BufReader::with_capacity(256, File::open(&path).unwrap()),
        fills: 0,
    };
    let (text, metadata) = render_range(
        &mut reader,
        &path,
        ReadOptions {
            start_line: Some(skipped_rows + 1),
            limit: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(text, "первая\r\nsecond");
    assert_eq!(metadata["returned_lines"], 2);
    assert_eq!(
        metadata["scanned_bytes"],
        prefix.len() + "первая\r\nsecond\n".len()
    );
    assert_eq!(metadata["truncation_reason"], "line_limit");
    println!("buffer requests for deep line range: {}", reader.fills);
    assert!(reader.fills < 1_100);
}

#[test]
fn read_file_stop_interrupts_a_deep_range_without_publishing_partial_text() {
    use proteus_contracts::{
        contracts::ExecutionAttribution,
        domain::new_execution_id,
        process_module::{ToolModuleHost, ToolModuleInvocationContext},
    };
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    struct Probe(AtomicUsize, usize);
    impl ToolModuleHost for Probe {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(self.0.fetch_add(1, Relaxed) + 1 >= self.1)
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("build.log");
    let lines = 120_000;
    let prefix = "build component compiling adequate rows for range test\r\n".repeat(lines);
    std::fs::write(&path, format!("{prefix}last line 🧭")).unwrap();
    let call = json!({"id":"read", "name":"read_file",
        "args":{"path":"build.log", "start_line":lines + 1}});
    let context = ToolModuleInvocationContext {
        cwd: directory.path().to_path_buf(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        config: json!({}),
        skills: Default::default(),
    };
    let run = |call: &serde_json::Value, stop_at| {
        let mut host = Probe(AtomicUsize::new(0), stop_at);
        let wire = ReadFileTool
            .invoke_json(
                call.to_string(),
                serde_json::to_string(&context).unwrap(),
                &mut host,
            )
            .unwrap();
        (
            serde_json::from_str::<serde_json::Value>(&wire).unwrap(),
            host.0.load(Relaxed),
        )
    };
    RANGE_READ_BYTES.set(0);
    let (stopped, polls) = run(&call, 2);
    println!(
        "cancel probes: {polls}; success: {}; range bytes: {}",
        stopped["ok"],
        RANGE_READ_BYTES.get()
    );
    assert_eq!(RANGE_READ_BYTES.get(), RANGE_CANCEL_INTERVAL);
    assert_eq!(stopped["ok"], false);
    assert_eq!(polls, 2);
    assert!(
        stopped["error"]
            .as_str()
            .unwrap()
            .contains("read_file canceled")
    );
    assert!(!stopped["output"].as_str().unwrap().contains("last line"));
    let (ordinary, polls) = run(&call, usize::MAX);
    assert_eq!(ordinary["ok"], true);
    assert!(polls > 32);
    assert_eq!(ordinary["output"], "last line 🧭");
    assert_eq!(
        ordinary["metadata"]["scanned_bytes"],
        prefix.len() + "last line 🧭".len()
    );

    // Stop in the very first selected row, after the partially assembled
    // output has already grown, rather than in a skipped prefix.
    std::fs::write(&path, format!("selected{}\r\n", "🦀".repeat(65_536))).unwrap();
    let mut call = call;
    call["args"]["start_line"] = json!(1);
    call["args"]["line_numbers"] = json!(true);
    RANGE_READ_BYTES.set(0);
    let (stopped, polls) = run(&call, 2);
    assert_eq!(RANGE_READ_BYTES.get(), RANGE_CANCEL_INTERVAL);
    assert_eq!(polls, 2);
    assert_eq!(stopped["ok"], false);
    assert!(
        stopped["error"]
            .as_str()
            .unwrap()
            .contains("read_file canceled")
    );
    assert!(!stopped["output"].as_str().unwrap().contains("selected"));
}

#[test]
fn almost_full_ranged_result_does_not_double_the_output_buffer_for_another_line() {
    let budget = MAX_READ_FILE_BYTES as usize;
    let first = "x".repeat(1_800_000);
    let remaining = budget - first.len() - 2; // first row's CRLF
    let second = "y".repeat(remaining - 1);
    let source = format!("{first}\r\n{second}🦀\n");
    for reader_capacity in [8192, source.len()] {
        let (output, metadata) = render_range(
            BufReader::with_capacity(reader_capacity, Cursor::new(&source)),
            Path::new("almost-full"),
            ReadOptions {
                start_line: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(output.len(), budget - 1); // a cut UTF-8 scalar is omitted
        assert!(source.starts_with(output.as_str()));
        assert_eq!(metadata["scanned_bytes"], source.len());
        assert_eq!(metadata["returned_lines"], 2);
        assert_eq!(metadata["truncation_reason"], "output_budget");
        assert!(
            output.capacity() <= budget + 2,
            "capacity = {}",
            output.capacity()
        );
    }
}
