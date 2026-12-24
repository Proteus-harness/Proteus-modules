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
    let command = build_rg_command(&query);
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
    let command = build_rg_command(&query);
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
    );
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
        search_roots(&query),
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
    let raw = build_rg_command(&query).output().unwrap();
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
