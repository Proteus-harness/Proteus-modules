use super::*;
use std::{
    fs,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[test]
fn parse_rg_match_extracts_path_line_and_content() {
    let chunk = parse_rg_match(r#"{"type":"match","data":{"path":{"text":"src/main.rs"},"lines":{"text":"let value = 1;\n"},"line_number":42}}"#, |_| true).unwrap();

    assert_eq!(chunk.source, "rg");
    assert_eq!(chunk.path.unwrap().display().to_string(), "src/main.rs");
    assert_eq!(chunk.content, "let value = 1;");
    assert_eq!(chunk.metadata["line"], 42);
}

#[test]
fn parse_rg_match_normalizes_current_dir_prefix() {
    let chunk = parse_rg_match(r#"{"type":"match","data":{"path":{"text":"./src/main.rs"},"lines":{"text":"let value = 1;\n"},"line_number":42}}"#, |path| path == "src/main.rs").unwrap();

    assert_eq!(chunk.path.unwrap().display().to_string(), "src/main.rs");
}

#[test]
fn rg_command_searches_workspace_path_explicitly() {
    let query = SearchQuery::new("needle", std::path::PathBuf::from("/tmp/workspace"), 10);
    let command = build_rg_command(&query).0;
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    assert_eq!(args.last().map(String::as_str), Some("."));
    assert_eq!(
        command.get_current_dir(),
        Some(std::path::Path::new("/tmp/workspace"))
    );
}

#[test]
fn rg_command_uses_safe_path_filters_as_search_roots_and_globs() {
    let dir = temp_workspace();
    fs::create_dir(dir.join("src")).unwrap();
    let query = SearchQuery::new("needle", dir.clone(), 10)
        .with_path_filters(["src/", "../outside", "/tmp"], [".rs", "../secret"]);
    let command = build_rg_command(&query).0;
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    assert!(!args.iter().any(|arg| arg == "--glob"));
    assert_eq!(args.last().map(String::as_str), Some("src"));
    assert!(!args.iter().any(|arg| arg == "../outside"));
    assert!(!args.iter().any(|arg| arg == "/tmp"));
    assert!(!args.iter().any(|arg| arg.contains("secret")));
    let plain = build_rg_command(
        &SearchQuery::new("needle", dir.clone(), 10).with_path_filters(["src/"], [".rs"]),
    )
    .0;
    let plain_args = plain
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(plain_args.windows(2).any(|pair| pair == ["--glob", "*.rs"]));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn search_roots_keep_distinct_siblings_and_drop_all_covered_descendants() {
    let dir = temp_workspace();
    for path in ["a/b/c", "a/b/d", "a!/x", "ab/y", "z/k"] {
        fs::create_dir_all(dir.join(path)).unwrap();
    }
    let query = SearchQuery::new("needle", dir.clone(), 1).with_path_filters(
        [
            "z/k/",
            "./a/b/c/",
            "a!/",
            "a/b/d/",
            "ab/y/missing/",
            "a/",
            "a/b/c/",
            "a!/x/",
        ],
        [] as [&str; 0],
    );
    assert_eq!(
        search_roots(&query).0,
        ["a", "a!", "ab/y", "z/k"].map(PathBuf::from)
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn literal_path_filters_match_python_component() {
    use proteus_contracts::contracts::{
        ExecutionAttribution, PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
        PROCESS_CONTEXT_PROVIDER_METHOD, ProcessContextChunksResponse, ProcessContextProviderInput,
        ProcessContextProviderRequest,
    };
    use proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES;
    use proteus_module_protocol::{
        ProcessComponentBinding, ProcessExportBinding,
        v1::{ComponentBroker, ComponentBrokerOptions, InvocationTerminal},
    };
    use proteus_process_host::ProcessSpec;

    let dir = temp_workspace();
    for path in [
        "routes/[id].ts",
        "routes/id.ts",
        "nested/src/alpha.rs",
        "src/alpha.rs",
        "src/also.rs",
        "src-other/a.rs",
        "docs/question?.txt",
        "docs/questionx.txt",
        "docs/{one,two}.txt",
        "docs/one.txt",
    ] {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, "needle\n").unwrap();
    }
    let script = std::path::PathBuf::from(
        std::env::var_os("PROTEUS_TEST_HARNESS_ROOT").expect("run python3 scripts/test.py"),
    )
    .join("examples/modules/search-process/search.py");
    let binding = ProcessExportBinding::new(
        "context_provider",
        "python_rg",
        PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
        json!({}),
    )
    .unwrap();
    let target = binding.export_ref();
    let broker = ComponentBroker::connect(
        ProcessSpec::new("python3").args(["-B".to_owned(), script.display().to_string()]),
        ProcessComponentBinding::new(
            "python-search-swap",
            [binding],
            PROCESS_CONTRACT_AUTHORITIES,
        )
        .unwrap(),
        ComponentBrokerOptions {
            handshake_timeout: Duration::from_secs(2),
            ..ComponentBrokerOptions::default()
        },
    )
    .unwrap();
    for (prefixes, suffixes, expected) in [
        (vec![], vec!["[id].ts"], vec!["routes/[id].ts"]),
        (
            vec![],
            vec![".rs", "[id].ts"],
            vec![
                "nested/src/alpha.rs",
                "routes/[id].ts",
                "src-other/a.rs",
                "src/alpha.rs",
                "src/also.rs",
            ],
        ),
        (vec![], vec!["question?.txt"], vec!["docs/question?.txt"]),
        (
            vec![],
            vec!["src/alpha.rs"],
            vec!["nested/src/alpha.rs", "src/alpha.rs"],
        ),
        (vec![], vec!["{one,two}.txt"], vec!["docs/{one,two}.txt"]),
        (vec!["src/a"], vec![], vec!["src/alpha.rs", "src/also.rs"]),
        (vec!["./src/"], vec![], vec!["src/alpha.rs", "src/also.rs"]),
        (
            vec!["src"],
            vec![],
            vec!["src-other/a.rs", "src/alpha.rs", "src/also.rs"],
        ),
        (vec!["missing/"], vec![], vec![]),
    ] {
        let query =
            SearchQuery::new("needle", dir.clone(), 20).with_path_filters(prefixes, suffixes);
        let mut rust_paths = run_rg(query.clone())
            .unwrap()
            .into_iter()
            .map(|chunk| chunk.path.unwrap().display().to_string())
            .collect::<Vec<_>>();
        rust_paths.sort();
        assert_eq!(rust_paths, expected, "Rust query: {query:?}");
        let terminal = broker
            .invoke_blocking(
                &target,
                PROCESS_CONTEXT_PROVIDER_METHOD,
                serde_json::to_value(ProcessContextProviderRequest {
                    input: ProcessContextProviderInput {
                        provider_id: "python_rg".into(),
                        task: proteus_contracts::domain::AgentTask::new("search", dir.clone()),
                        metadata: serde_json::to_value(&query).unwrap(),
                    },
                    attribution: ExecutionAttribution::detached(
                        proteus_contracts::domain::new_execution_id(),
                    ),
                    skills: Default::default(),
                })
                .unwrap(),
                Duration::from_secs(2),
            )
            .unwrap();
        let InvocationTerminal::Success(value) = terminal else {
            panic!("Python search failed: {terminal:?}");
        };
        let response: ProcessContextChunksResponse = serde_json::from_value(value).unwrap();
        let mut python_paths = response
            .result
            .into_iter()
            .map(|chunk| chunk.path.unwrap().display().to_string())
            .collect::<Vec<_>>();
        python_paths.sort();
        assert_eq!(python_paths, rust_paths, "Python query: {query:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn run_rg_returns_matches_from_tiny_workspace() {
    let dir = temp_workspace();
    fs::write(dir.join("a.txt"), "hello needle\n").expect("write a.txt");
    fs::write(dir.join("b.txt"), "other\nneedle two\n").expect("write b.txt");

    let chunks = run_rg(SearchQuery::new("needle", dir.clone(), 10)).expect("rg search");
    let paths = chunks
        .iter()
        .map(|chunk| chunk.path.as_ref().unwrap().display().to_string())
        .collect::<Vec<_>>();

    assert_eq!(chunks.len(), 2);
    assert!(paths.contains(&"a.txt".to_owned()));
    assert!(paths.contains(&"b.txt".to_owned()));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn run_rg_honors_starts_with_without_scanning_other_roots() {
    let dir = temp_workspace();
    fs::create_dir_all(dir.join("src")).expect("create src");
    fs::create_dir_all(dir.join("docs")).expect("create docs");
    fs::write(dir.join("src/a.txt"), "hello needle\n").expect("write src/a.txt");
    fs::write(dir.join("docs/b.txt"), "needle in docs\n").expect("write docs/b.txt");

    let chunks = run_rg(
        SearchQuery::new("needle", dir.clone(), 10).with_path_filters(["src/"], [] as [&str; 0]),
    )
    .expect("rg search");
    let paths = chunks
        .iter()
        .map(|chunk| chunk.path.as_ref().unwrap().display().to_string())
        .collect::<Vec<_>>();

    assert_eq!(paths, ["src/a.txt"]);

    fs::write(dir.join("src/another.txt"), "needle\n").unwrap();
    for prefix in ["src/a", "./src/a"] {
        let chunks = run_rg(
            SearchQuery::new("needle", dir.clone(), 2).with_path_filters([prefix], [] as [&str; 0]),
        )
        .unwrap();
        assert_eq!(chunks.len(), 2, "{prefix}");
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.path.as_ref().unwrap().starts_with("src"))
        );
    }
    assert_eq!(
        run_rg(
            SearchQuery::new("needle", dir.clone(), 10)
                .with_path_filters(["src/", "src/a"], [] as [&str; 0])
        )
        .unwrap()
        .len(),
        2
    );
    // Existing directory name without '/' is still a prefix of siblings.
    fs::create_dir_all(dir.join("src-other")).unwrap();
    fs::write(dir.join("src-other/a.txt"), "needle\n").unwrap();
    assert_eq!(
        run_rg(
            SearchQuery::new("needle", dir.clone(), 10).with_path_filters(["src"], [] as [&str; 0])
        )
        .unwrap()
        .len(),
        3
    );
    assert!(
        run_rg(
            SearchQuery::new("needle", dir.clone(), 1)
                .with_path_filters(["missing/"], [] as [&str; 0])
        )
        .unwrap()
        .is_empty()
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn run_rg_preserves_single_file_and_colon_paths() {
    let dir = temp_workspace();
    fs::write(dir.join("part:one.txt"), "needle here\n").unwrap();
    let chunks = run_rg(
        SearchQuery::new("needle", dir.clone(), 10)
            .with_path_filters(["part:one.txt"], [] as [&str; 0]),
    )
    .unwrap();
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].path.as_ref().unwrap(), Path::new("part:one.txt"));
    assert_eq!(chunks[0].metadata["line"], 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn run_rg_reports_invalid_pattern_but_not_no_matches() {
    let dir = temp_workspace();
    fs::write(dir.join("a.txt"), "hello\n").unwrap();
    assert!(
        run_rg(SearchQuery::new("absent", dir.clone(), 10))
            .unwrap()
            .is_empty()
    );
    let error = run_rg(SearchQuery::new("[", dir.clone(), 10)).unwrap_err();
    assert!(error.contains("regex parse error"), "{error}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn run_rg_keeps_bounded_location_for_long_matching_line() {
    let dir = temp_workspace();
    fs::write(
        dir.join("long.txt"),
        format!("needle{}\n", "x".repeat(4000)),
    )
    .unwrap();
    let chunks = run_rg(SearchQuery::new("needle", dir.clone(), 10)).unwrap();
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].path.as_ref().unwrap(), Path::new("long.txt"));
    assert_eq!(chunks[0].metadata["line"], 1);
    assert_eq!(chunks[0].content, "[Omitted long matching line]");
    fs::remove_dir_all(dir).unwrap();
}

fn temp_workspace() -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "agent-rg-search-test-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

fn synthetic_match(path: &str, content: &str, line: u64) -> String {
    json!({
        "type": "match",
        "data": {"path": {"text": path}, "lines": {"text": content}, "line_number": line}
    })
    .to_string()
}

#[test]
fn reader_filters_before_limit_preserves_order_and_unicode_boundary() {
    let query =
        SearchQuery::new("needle", PathBuf::from("."), 3).with_path_filters(["src/"], [".rs"]);
    let exact = format!("{}\r\n", "界".repeat(2000));
    let longer = format!("{}\n", "界".repeat(2001));
    let mut input = [
        "malformed JSON".to_owned(),
        json!({"type": "begin"}).to_string(),
        synthetic_match("docs/a.rs", "rejected prefix\n", 1),
        synthetic_match("src/a.txt", "rejected suffix\n", 2),
        synthetic_match("./src/first.rs", &exact, 3),
        synthetic_match("src/second.rs", &longer, 4),
        synthetic_match("src/third.rs", "needle final\n", 5),
    ]
    .join("\n")
    .into_bytes();
    // A read after the accepted limit would fail UTF-8 decoding.
    input.extend_from_slice(&[b'\n', 0xff, b'\n']);
    let (chunks, limited) = read_rg_matches(std::io::Cursor::new(input), &query).unwrap();
    assert!(limited);
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].path.as_deref(), Some(Path::new("src/first.rs")));
    assert_eq!(chunks[0].content, "界".repeat(2000));
    assert_eq!(chunks[0].metadata["line"], 3);
    assert_eq!(chunks[1].content, "[Omitted long matching line]");
    assert_eq!(chunks[1].metadata["line"], 4);
    assert_eq!(chunks[2].content, "needle final");
    assert_eq!(chunks[2].metadata["line"], 5);

    let (chunks, limited) = read_rg_matches(
        std::io::Cursor::new(synthetic_match("src/only.rs", "unterminated line", 1)),
        &query,
    )
    .unwrap();
    assert!(!limited);
    assert_eq!(chunks[0].content, "unterminated line");
    assert!(read_rg_matches(std::io::Cursor::new([0xff, b'\n']), &query).is_err());
}

/// Previous reader/output phases kept accepted JSON and decoded it a second time.
fn double_parse_reference(input: &[u8], query: &SearchQuery) -> Vec<ContextChunk> {
    let mut accepted = Vec::new();
    for line in std::io::Cursor::new(input).lines() {
        let line = line.unwrap();
        if parse_rg_match(&line, |_| true).is_some_and(|chunk| {
            chunk
                .path
                .as_ref()
                .and_then(|path| path.to_str())
                .is_some_and(|path| query.matches_path(path))
        }) {
            accepted.push(line);
            if accepted.len() >= query.max_results {
                break;
            }
        }
    }
    accepted
        .iter()
        .filter_map(|line| parse_rg_match(line, |_| true))
        .collect()
}

#[test]
#[ignore = "synthetic JSON parse phase benchmark; run explicitly with --ignored --nocapture"]
fn benchmark_single_parse_matches_double_parse_reference() {
    use std::hint::black_box;
    let query =
        SearchQuery::new("needle", PathBuf::from("."), 4096).with_path_filters(["src/"], [".rs"]);
    let short = format!("needle{}\r\n", "界".repeat(1994));
    let long = format!("needle{}\n", "界🙂".repeat(4096));
    let mut input = Vec::new();
    for index in 0..8192 {
        let path = if index % 4 == 0 {
            "docs/foreign.rs"
        } else {
            "./src/matched.rs"
        };
        let line = synthetic_match(path, if index % 2 == 0 { &long } else { &short }, index);
        input.extend_from_slice(line.as_bytes());
        input.push(b'\n');
    }
    let rounds = 3;
    let started = Instant::now();
    let reference = (0..rounds)
        .map(|_| black_box(double_parse_reference(black_box(&input), &query)))
        .last()
        .unwrap();
    let reference_time = started.elapsed();
    let started = Instant::now();
    let single = (0..rounds)
        .map(|_| {
            black_box(
                read_rg_matches(std::io::Cursor::new(black_box(&input)), &query)
                    .unwrap()
                    .0,
            )
        })
        .last()
        .unwrap();
    let single_time = started.elapsed();
    assert_eq!(
        serde_json::to_value(&reference).unwrap(),
        serde_json::to_value(&single).unwrap()
    );
    eprintln!(
        "rg JSON phases: bytes={} matches={} rounds={rounds} double_parse_ms={} single_parse_ms={}",
        input.len(),
        single.len(),
        reference_time.as_millis(),
        single_time.as_millis()
    );
}

mod allocations {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };

    struct Measured;
    #[global_allocator]
    static ALLOCATOR: Measured = Measured;
    thread_local! {
        static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
    }
    fn count(amount: usize) {
        let _ = BYTES.try_with(|n| {
            if let Some(bytes) = n.get() {
                n.set(Some(bytes.saturating_add(amount)));
            }
        });
    }

    // SAFETY: all allocation requests and lifetimes are forwarded unchanged
    // to System. A test thread merely records requested allocation sizes.
    unsafe impl GlobalAlloc for Measured {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count(layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            count(size);
            unsafe { System.realloc(ptr, layout, size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    pub(super) fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
        BYTES.with(|n| n.set(Some(0)));
        let value = f();
        (value, BYTES.with(|n| n.take().unwrap()))
    }
}

#[test]
fn ordinary_rg_records_do_not_build_discarded_submatch_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = "generated-кириллица.txt";
    fs::write(
        dir.path().join(path),
        format!("{}\nshort needle 🦀\n", "needle ".repeat(8192)),
    )
    .unwrap();
    let query = SearchQuery::new("needle", dir.path().to_owned(), 2);
    let raw = build_rg_command(&query).0.output().unwrap();
    assert!(raw.status.success());
    let raw_text = std::str::from_utf8(&raw.stdout).unwrap();
    let (rows, allocated) = allocations::measure(|| {
        raw_text
            .lines()
            .filter_map(|line| parse_rg_match(line, |path| query.matches_path(path)))
            .collect::<Vec<_>>()
    });
    let (wire_rows, cap) = read_rg_matches(raw_text.as_bytes(), &query).unwrap();
    assert_eq!(rows, wire_rows);
    assert!(cap);
    let expected = [(1, "[Omitted long matching line]"), (2, "short needle 🦀")];
    assert_eq!(rows.len(), expected.len());
    for (row, (line, text)) in rows.iter().zip(expected) {
        assert_eq!(row.path.as_deref(), Some(Path::new(path)));
        assert_eq!(row.content, text);
        assert_eq!(row.metadata["line"], line);
    }
    eprintln!(
        "rg wire bytes: {}, parser cumulative requested allocation bytes: {allocated}",
        raw.stdout.len()
    );
    assert!(
        allocated < 400 * 1024,
        "allocations for discarded submatch records: {allocated}"
    );
}

#[test]
fn selective_rg_projection_agrees_with_the_full_json_wire_reader() {
    let cases = [
        r#"{"type":"match","data":{"path":{"text":"./src/зелёный.rs"},"lines":{"text":"🦀\r\n"},"line_number":24,"submatches":[{"start":0,"end":4,"match":{"text":"🦀"}}]}}"#,
        r#"{"data":[],"data":{"pa\u0074h":{"text":"source.txt","text":"src/lib.rs"},"lines":{"text":"test","text":"last\n"},"line_number":2,"line_number":3},"type":"begin","type":"match"}"#,
        r#"{"type":"match","data":{"path":{"text":"src/lib.rs"},"lines":{"bytes":"Zm9v"},"line_number":2}}"#,
        r#"{"type":"match","data":{"path":{"bytes":"Zm9v"},"lines":{"text":"test"},"line_number":2}}"#,
        r#"{"type":"match","data":{"path":{"text":"src/lib.rs"},"lines":{"text":"test"}}}"#,
        r#"{"type":"match","data":{"path":{"text":"source.txt"},"lines":{"text":"test"},"line_number":2}}"#,
        r#"{"type":"match","data":{"path":{"text":"src/lib.rs"},"lines":{"text":"test"},"line_number":2,"submatches":[1e9999]}}"#,
        r#"{"type":"match","data":{"path":{"text":"src/lib.rs"},"lines":{"text":"test"},"line_number":2,"submatches":{"k":[ ]]}}}"#,
        r#"{"type":"match","data":{"path":{"text":"src/lib.rs"},"lines":{"text":"test"},"line_number":2}} true"#,
        r#"{"type":"match","data":[]}"#,
        r#"{"type":"match","data":{"path":{"text":"src/lib.rs","text":{"wrong":"shape"}},"lines":{"text":"needle"},"line_number":2}}"#,
        r#"{"data":{"path":{"text":"src/lib.rs"},"lines":{"text":"one","ignored":[true, null],"text":"two\r\n"},"line_number":2},"type":"match"}"#,
        r#"{"data":{"path":{"text":"src/lib.rs"},"lines":{"text":"needle"},"line_number":2.0},"type":"match"}"#,
        r#"{"type":"summary","data":{"elapsed_total":{"human":"0.1s"}}}"#,
    ];
    for line in cases {
        let prior = serde_json::from_str(line)
            .ok()
            .and_then(|event| project_rg_match(event, |path| path.ends_with(".rs")));
        assert_eq!(
            parse_rg_match(line, |path| path.ends_with(".rs")),
            prior,
            "{line}"
        );
    }
}

#[test]
fn rg_overlong_text_is_omitted_without_an_owned_wire_line() {
    let body = "needle ".repeat(96 * 1024);
    let input = format!(
        r#"{{"type":"match","data":{{"path":{{"text":"./src/test.rs"}},"lines":{{"text":"{body}"}},"line_number":8}}}}
"#
    );
    let query = SearchQuery::new("needle", ".".into(), 2);
    let (result, allocated) = allocations::measure(|| read_rg_matches(input.as_bytes(), &query));
    let (rows, limited) = result.unwrap();
    assert!(!limited);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, "[Omitted long matching line]");
    assert_eq!(rows[0].path.as_deref(), Some(Path::new("src/test.rs")));
    assert_eq!(rows[0].metadata["line"], 8);
    assert!(
        allocated < 64 * 1024,
        "rg reader allocated {allocated} bytes for an omitted 672 KiB line"
    );
}

#[test]
fn consecutive_matches_do_not_repeat_a_large_path_filter() {
    const HITS: usize = 2000;
    let suffixes: Vec<_> = (0..512)
        .map(|index| format!(".unused{index}"))
        .chain([".rs".to_owned()])
        .collect();
    let query =
        SearchQuery::new("needle", ".".into(), HITS + 1).with_path_filters(["src/"], suffixes);
    let mut input = String::new();
    for (path, count) in [
        ("./outside/test.rs", 1),
        ("./src/test.rs", HITS / 2),
        ("src/test.rs", HITS / 2),
        ("./src/filtered.txt", 1),
        ("./src/test.rs", 1),
    ] {
        let row = format!(
            "{{\"type\":\"match\",\"data\":{{\"path\":{{\"text\":\"{path}\"}},\"lines\":{{\"text\":\"needle\"}},\"line_number\":8}}}}\n"
        );
        for _ in 0..count {
            input.push_str(&row);
        }
    }

    PATH_FILTER_CHECKS.with(|checks| checks.set(0));
    let (rows, limited) = read_rg_matches(input.as_bytes(), &query).unwrap();
    assert!(limited);
    assert_eq!(rows.len(), HITS + 1);
    assert!(rows.iter().all(|row| {
        row.path.as_deref() == Some(Path::new("src/test.rs"))
            && row.content == "needle"
            && row.metadata["line"] == 8
    }));
    assert_eq!(PATH_FILTER_CHECKS.with(std::cell::Cell::get), 4);
}

#[test]
fn plain_rg_hits_do_not_allocate_json_object_trees() {
    const COUNT: usize = 1000;
    let input = r#"{"type":"match","data":{"path":{"text":"src/café.rs"},"lines":{"text":"needle"},"line_number":123,"submatches":[{"match":{"text":"needle"},"start":0,"end":6}]}}"#;
    let (rows, allocated) = allocations::measure(|| {
        (0..COUNT)
            .filter_map(|_| parse_rg_match(input, |_| true))
            .collect::<Vec<_>>()
    });
    assert_eq!(rows.len(), COUNT);
    assert!(rows.iter().all(|row| {
        row.path.as_deref() == Some(Path::new("src/café.rs"))
            && row.content == "needle"
            && row.metadata["line"] == 123
    }));
    eprintln!("rg decoded {COUNT} hits, cumulative requested allocation bytes: {allocated}");
    assert!(
        allocated < 1_200_000,
        "allocated {allocated} bytes for {COUNT} ordinary hits"
    );
}

#[test]
fn wide_universal_prefix_keeps_real_rg_command_and_results() {
    use proteus_contracts::{
        contracts::{ExecutionAttribution, ProcessToolInvokeInput},
        domain::{ToolCall, ToolResult, ToolSpec, new_execution_id, validate_tool_call_args},
        process_module::{
            ProcessModuleError, ToolModule, ToolModuleHost, ToolModuleInvocationContext,
        },
    };

    struct Host;
    impl ToolModuleHost for Host {
        fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
            Ok(false)
        }
    }

    const COUNT: usize = 1000;
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::create_dir(dir.path().join("docs")).unwrap();
    for i in 0..COUNT {
        fs::write(dir.path().join(format!("docs/match-{i:04}.rs")), "needle\n").unwrap();
    }
    fs::write(dir.path().join("docs/filtered.txt"), "needle\n").unwrap();
    let mut prefixes: Vec<_> = (0..COUNT).map(|i| format!("src/indexed-{i:04}")).collect();
    prefixes.push("./".into());
    let query = SearchQuery::new("needle", dir.path().to_owned(), COUNT)
        .with_path_filters(prefixes.clone(), [".rs"]);

    ROOT_DIR_PROBES.set(0);
    let (mut before, witness) = build_rg_command(&query);
    assert!(witness);
    assert_eq!(ROOT_DIR_PROBES.get(), COUNT);
    let mut canonical = query.clone();
    let first_capacity = canonical.starts_with[0].capacity();
    ROOT_DIR_PROBES.set(0);
    let after = prepare_rg_command(&mut canonical);
    // The original root walk still probes all preceding candidate parents.
    assert_eq!(ROOT_DIR_PROBES.get(), COUNT);
    assert_eq!(canonical.starts_with.len(), query.starts_with.len());
    assert!(canonical.starts_with[0].is_empty());
    assert_eq!(canonical.starts_with[0].capacity(), first_capacity);
    assert_eq!(canonical.starts_with[1..], query.starts_with[1..]);
    assert_eq!(canonical.ends_with, query.ends_with);
    assert_eq!(before.get_program(), after.get_program());
    assert_eq!(
        before.get_args().collect::<Vec<_>>(),
        after.get_args().collect::<Vec<_>>()
    );
    assert_eq!(before.get_current_dir(), after.get_current_dir());

    // Feed the same real rg stdout to both parsers, so parallel rg enumeration
    // cannot confuse exact order/metadata parity across independent processes.
    let output = before.output().unwrap();
    assert!(output.status.success());
    PATH_FILTER_CHECKS.set(0);
    let old = read_rg_matches(output.stdout.as_slice(), &query).unwrap();
    assert_eq!(PATH_FILTER_CHECKS.get(), COUNT);
    PATH_FILTER_CHECKS.set(0);
    let new = read_rg_matches(output.stdout.as_slice(), &canonical).unwrap();
    assert_eq!(PATH_FILTER_CHECKS.get(), COUNT);
    assert_eq!(old, new);
    assert_eq!(old.0.len(), COUNT);
    assert!(old.1);
    for row in &old.0 {
        let path = row.path.as_deref().unwrap().to_str().unwrap();
        assert!(path.starts_with("docs/") && path.ends_with(".rs"));
        assert_eq!(row.content, "needle");
        assert_eq!(row.metadata["line"], 1);
        assert_eq!(
            query
                .starts_with
                .iter()
                .position(|prefix| { path.starts_with(prefix.trim_start_matches("./")) }),
            Some(COUNT)
        );
        assert_eq!(
            canonical
                .starts_with
                .iter()
                .position(|prefix| { path.starts_with(prefix.trim_start_matches("./")) }),
            Some(0)
        );
    }
    // Each distinct file needs all old predicates but one empty predicate
    // after the witness. These are source arithmetic, not new counters.
    assert_eq!(COUNT * query.starts_with.len(), 1_001_000);
    assert_eq!(old.0.len(), 1000);

    // Exercise the real legal model-call schema, typed request and ToolModule
    // route, not just a direct helper. The original arguments remain intact.
    let args = json!({
        "query": "needle",
        "max_results": COUNT,
        "starts_with": prefixes,
        "ends_with": [".rs"]
    });
    let raw_args = serde_json::to_string(&args).unwrap();
    assert_eq!(raw_args.len(), 19_078);
    let call = ToolCall::new("wide-search", "search", args).with_raw_arguments(raw_args);
    assert_eq!(serde_json::to_string(&call).unwrap().len(), 40_254);
    let tool = tool::SearchTool::configured(&json!({})).unwrap();
    let spec: ToolSpec = serde_json::from_str(&tool.spec_json()).unwrap();
    assert!(validate_tool_call_args(&call, &spec).is_none());
    let attribution = ExecutionAttribution::detached(new_execution_id());
    let context = ToolModuleInvocationContext {
        cwd: dir.path().to_owned(),
        attribution: attribution.clone(),
        skills: Default::default(),
        config: Value::Null,
    };
    let request = ProcessToolInvokeInput {
        call: call.clone(),
        cwd: context.cwd.clone(),
        attribution,
        skills: Default::default(),
    };
    assert!(serde_json::to_vec(&request).unwrap().len() < 64 * 1024);
    ROOT_DIR_PROBES.set(0);
    let result: ToolResult = serde_json::from_str(
        &tool
            .invoke_json(
                serde_json::to_string(&call).unwrap(),
                serde_json::to_string(&context).unwrap(),
                &mut Host,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ROOT_DIR_PROBES.get(), COUNT);
    assert!(result.ok);
    assert_eq!(result.metadata["results"], COUNT);
    assert!(result.error.is_none() && result.content.is_empty());
    assert!(result.output.len() < 200_000);
    let actual: Vec<ContextChunk> =
        serde_json::from_value(result.metadata["chunks"].clone()).unwrap();
    assert_eq!(result.output, tool::format_search_output(&actual));
    // Native rg itself may enumerate parallel files in a different order.
    // Each fixture file has exactly one match, so compare the complete rows
    // sorted only for this independent invocation.
    let sorted = |mut rows: Vec<ContextChunk>| {
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        rows
    };
    assert_eq!(sorted(actual), sorted(old.0));
}

#[test]
fn universal_prefix_normalization_keeps_small_and_wide_nonuniversal_controls() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    let wide: Vec<_> = (0..1000).map(|i| format!("src/indexed-{i:04}")).collect();

    // A reached universal prefix is valid regardless of the cache cutoff.
    let mut cases = vec![
        (vec![], false),
        (vec!["src/".into()], false),
        (vec!["./".into()], true),
        (wide.clone(), false),
    ];
    for count in [7, 8] {
        let mut paths = wide[..count - 1].to_vec();
        paths.push("./".into());
        cases.push((paths, true));
    }
    let mut early = vec!["src".to_owned()];
    early.extend(wide.clone());
    early.push("./".into());
    // An earlier advisory workspace root must not lead to a second scan,
    // even if an unvisited later prefix happens to be universal.
    cases.push((early, false));
    // Only empty-normalizing spellings can be certified, and only when
    // the ordinary root walk reaches their advisory workspace root.
    assert!(
        Path::new(".")
            .parent()
            .is_some_and(|root| root.as_os_str().is_empty())
    );
    for (alternative, collapses) in [
        ("", true),
        ("././", true),
        ("./././", true),
        (".", false),
        ("./.", false),
        ("src/", false),
        ("../", false),
        ("/tmp", false),
    ] {
        let mut paths = wide[..8].to_vec();
        paths.push(alternative.into());
        cases.push((paths, collapses));
    }
    for (prefixes, witness_expected) in cases {
        for suffixes in [vec![], vec![".rs"], vec![".rs", "../no-glob"]] {
            let query = SearchQuery::new("needle", dir.path().to_owned(), 12)
                .with_use_case("fixture")
                .with_path_filters(prefixes.clone(), suffixes);
            ROOT_DIR_PROBES.set(0);
            let (original, witness) = build_rg_command(&query);
            assert_eq!(witness, witness_expected);
            let original_probes = ROOT_DIR_PROBES.get();
            if prefixes.first().is_some_and(|prefix| prefix == "src") {
                assert_eq!(original_probes, 0);
            }
            let mut candidate = query.clone();
            let first_capacity = candidate.starts_with.first().map(String::capacity);
            ROOT_DIR_PROBES.set(0);
            let command = prepare_rg_command(&mut candidate);
            assert_eq!(ROOT_DIR_PROBES.get(), original_probes);
            assert_eq!(candidate.starts_with.len(), query.starts_with.len());
            assert_eq!(
                candidate.starts_with.first().map(String::capacity),
                first_capacity
            );
            if witness {
                assert!(candidate.starts_with[0].is_empty());
                assert_eq!(candidate.starts_with[1..], query.starts_with[1..]);
            } else {
                assert_eq!(candidate.starts_with, query.starts_with);
            }
            assert_eq!(candidate.text, query.text);
            assert_eq!(candidate.cwd, query.cwd);
            assert_eq!(candidate.max_results, query.max_results);
            assert_eq!(candidate.use_case, query.use_case);
            assert_eq!(candidate.ends_with, query.ends_with);
            assert_eq!(
                original.get_args().collect::<Vec<_>>(),
                command.get_args().collect::<Vec<_>>()
            );
            for path in [
                "",
                "src/indexed-0001.rs",
                "src-other/a.rs",
                "docs/a.rs",
                "./x.rs",
                "文.txt",
            ] {
                assert_eq!(query.matches_path(path), candidate.matches_path(path));
            }
        }
    }

    fs::write(dir.path().join("src/indexed-0001.rs"), "needle\n").unwrap();
    fs::create_dir(dir.path().join("docs")).unwrap();
    fs::write(dir.path().join("docs/other.rs"), "needle\n").unwrap();
    // Actual ordinary and wide non-universal controls retain their native
    // rg arguments and exact results from the same captured stdout.
    let mut bare = vec!["src".to_owned()];
    bare.extend(wide.clone());
    let mut hidden = bare.clone();
    hidden.push("./".into());
    for (prefixes, expected) in [
        (vec!["src/".to_owned()], 1),
        (vec!["./".to_owned()], 2),
        (bare, 1),
        (hidden, 2),
        (wide, 1),
    ] {
        let query = SearchQuery::new("needle", dir.path().to_owned(), 10)
            .with_path_filters(prefixes, [".rs"]);
        let mut candidate = query.clone();
        let mut command = build_rg_command(&query).0;
        let candidate_command = prepare_rg_command(&mut candidate);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            candidate_command.get_args().collect::<Vec<_>>(),
        );
        let raw = command.output().unwrap();
        assert!(raw.status.success());
        let old = read_rg_matches(raw.stdout.as_slice(), &query).unwrap();
        assert_eq!(old.0.len(), expected);
        assert_eq!(
            old,
            read_rg_matches(raw.stdout.as_slice(), &candidate).unwrap(),
        );
    }
}

#[cfg(unix)]
#[test]
fn universal_prefix_witness_stops_at_an_earlier_missing_directory() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    fs::create_dir(&target).unwrap();
    symlink(&target, dir.path().join("link")).unwrap();
    let mut prefixes: Vec<_> = (0..8).map(|i| format!("link/file-{i}")).collect();
    prefixes.push("./".into());
    let query =
        SearchQuery::new("needle", dir.path().to_owned(), 10).with_path_filters(prefixes, [".rs"]);
    let mut candidate = query.clone();
    assert_eq!(search_roots(&query), (vec![PathBuf::from(".")], true));
    let command = prepare_rg_command(&mut candidate);
    assert!(candidate.starts_with[0].is_empty());
    fs::remove_dir(&target).unwrap();
    // A missing first directory now yields the workspace root earlier,
    // so the later universal is not observed. Keep the entire predicate.
    assert_eq!(search_roots(&query), (vec![PathBuf::from(".")], false));
    let mut missing = query.clone();
    let missing_command = prepare_rg_command(&mut missing);
    assert_eq!(missing.starts_with, query.starts_with);
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        missing_command.get_args().collect::<Vec<_>>(),
    );
    for path in ["docs/file.rs", "link/file-0.rs", "docs/file.txt"] {
        assert_eq!(candidate.matches_path(path), missing.matches_path(path));
    }
}

#[test]
fn universal_prefix_normalization_keeps_blank_and_cancel_admission() {
    use std::cell::Cell;
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    let mut prefixes: Vec<_> = (0..8).map(|i| format!("src/file-{i}")).collect();
    prefixes.push("./".into());
    let checks = Cell::new(0);
    for (text, max_results) in [("", 10), ("needle", 0)] {
        let query = SearchQuery::new(text, dir.path().to_owned(), max_results)
            .with_path_filters(prefixes.clone(), [".rs"]);
        ROOT_DIR_PROBES.set(0);
        let result = run_rg_cancellable(query, || {
            checks.set(checks.get() + 1);
            Ok(true)
        })
        .unwrap();
        assert!(result.is_empty());
        assert_eq!(checks.get(), 0);
        assert_eq!(ROOT_DIR_PROBES.get(), 0);
    }
    let query =
        SearchQuery::new("needle", dir.path().to_owned(), 10).with_path_filters(prefixes, [".rs"]);
    let before = run_rg_limited(
        build_rg_command(&query).0,
        query.clone(),
        RG_TIMEOUT,
        || {
            checks.set(checks.get() + 1);
            Ok(true)
        },
    )
    .unwrap_err();
    assert_eq!(checks.get(), 1);
    checks.set(0);
    let after = run_rg_cancellable(query, || {
        checks.set(checks.get() + 1);
        Ok(true)
    })
    .unwrap_err();
    assert_eq!(after, format!("failed to run ripgrep: {before}"));
    assert_eq!(checks.get(), 1);

    // Both paths still ask rg to report the same malformed regexp.
    let mut prefixes: Vec<_> = (0..8).map(|i| format!("src/file-{i}")).collect();
    prefixes.push("./".into());
    let invalid =
        SearchQuery::new("[", dir.path().to_owned(), 10).with_path_filters(prefixes, [".rs"]);
    let before = run_rg_limited(
        build_rg_command(&invalid).0,
        invalid.clone(),
        RG_TIMEOUT,
        || Ok(false),
    )
    .unwrap_err();
    let after = run_rg_cancellable(invalid, || Ok(false)).unwrap_err();
    assert_eq!(after, format!("failed to run ripgrep: {before}"));
}

#[test]
fn universal_prefix_normalization_preserves_cached_suffix_verdicts() {
    // Native rg output with one or two files, many matching rows. A broad
    // prefix may be first or last; without it the original query is unchanged.
    // Keeping the admitted list length preserves the existing cache policy.
    for files in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        for i in 0..files {
            fs::write(
                dir.path().join(format!("src/repeated-{i}.rs")),
                "needle\n".repeat(512),
            )
            .unwrap();
        }
        let concrete: Vec<_> = (0..8).map(|i| format!("src/repeated-{i}")).collect();
        for suffix_count in [0usize, 1, 7, 8] {
            let mut suffixes: Vec<_> = (0..suffix_count.saturating_sub(1))
                .map(|i| format!(".unused{i}"))
                .collect();
            if suffix_count != 0 {
                suffixes.push(".rs".into());
            }
            for broad in [None, Some(0), Some(concrete.len())] {
                let mut prefixes = concrete.clone();
                if let Some(index) = broad {
                    prefixes.insert(index, "./".into());
                }
                let query = SearchQuery::new("needle", dir.path().to_owned(), 1025)
                    .with_path_filters(prefixes, suffixes.clone());
                let mut candidate = query.clone();
                let (mut before, witness) = build_rg_command(&query);
                assert_eq!(witness, broad.is_some());
                let after = prepare_rg_command(&mut candidate);
                assert_eq!(candidate.starts_with.len(), query.starts_with.len());
                assert_eq!(candidate.starts_with[0].is_empty(), broad.is_some());
                assert_eq!(
                    candidate.starts_with.len() + candidate.ends_with.len(),
                    query.starts_with.len() + query.ends_with.len()
                );
                assert_eq!(
                    before.get_args().collect::<Vec<_>>(),
                    after.get_args().collect::<Vec<_>>(),
                );
                let raw = before.output().unwrap();
                assert!(raw.status.success());
                PATH_FILTER_CHECKS.set(0);
                let old = read_rg_matches(raw.stdout.as_slice(), &query).unwrap();
                let checks = PATH_FILTER_CHECKS.get();
                assert_eq!(old.0.len(), files * 512);
                assert!(!old.1);
                if files == 1 {
                    assert_eq!(checks, 1);
                }
                PATH_FILTER_CHECKS.set(0);
                let new = read_rg_matches(raw.stdout.as_slice(), &candidate).unwrap();
                assert_eq!(PATH_FILTER_CHECKS.get(), checks);
                assert_eq!(old, new);
            }
        }
    }
}
