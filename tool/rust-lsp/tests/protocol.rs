use std::{
    env, fs,
    io::{self, BufReader, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use proteus_contracts::{
    contracts::ExecutionAttribution,
    domain::{ToolResult, new_execution_id},
    process_module::{ProcessModuleError, ToolModule, ToolModuleHost, ToolModuleInvocationContext},
};
use proteus_process_host::{ContentLengthFraming, Framing};
use rust_lsp::RustLspDiagnosticsTool;
use serde_json::{Value, json};

const TEST_TIMEOUT: Duration = Duration::from_secs(2);

fn main() {
    let result = match env::args().nth(1).as_deref() {
        Some("__mock_lsp") => run_mock_lsp(),
        Some("__mock_working_set") => run_mock_working_set(),
        _ => run_tests(),
    };
    if let Err(error) = result {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

fn bounded_document_working_set() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let log_path = workspace.path().join("lsp-open-documents.log");
    let tool = RustLspDiagnosticsTool::with_process(
        env::current_exe()?.to_string_lossy(),
        ["__mock_working_set"],
        TEST_TIMEOUT,
        TEST_TIMEOUT,
    );
    // A routine sweep of neighboring Rust files in a single workspace.
    for number in 0..17 {
        let name = format!("file_{number}.rs");
        fs::write(
            workspace.path().join(&name),
            format!("fn value() -> u32 {{ {number} }}"),
        )?;
        let result = invoke(&tool, workspace.path(), &name)?;
        anyhow::ensure!(result.ok, "diagnostics for {name} failed: {result:?}");
        // Poke file 0 once; file 1, not file 0, is now the least recent.
        if number == 15 {
            let newest = invoke(&tool, workspace.path(), "file_0.rs")?;
            anyhow::ensure!(newest.ok, "existing document failed: {newest:?}");
        }
    }
    let reopened = invoke(&tool, workspace.path(), "file_1.rs")?;
    anyhow::ensure!(reopened.ok, "evicted document did not reopen: {reopened:?}");
    anyhow::ensure!(
        reopened.output == "No Rust diagnostics for file_1.rs.",
        "late diagnostics from an earlier open replaced the current report: {reopened:?}",
    );
    let log = fs::read_to_string(log_path)?;
    let peak = log
        .lines()
        .map(|line| line.split_ascii_whitespace().count())
        .max()
        .unwrap_or(0);
    println!(" peak simultaneously open documents: {peak}");
    anyhow::ensure!(
        peak == 16,
        "expected 16 open analyzer documents, got {peak}"
    );
    let rows = log.lines().collect::<Vec<_>>();
    anyhow::ensure!(
        rows.len() == 19
            && rows[17]
                .split_ascii_whitespace()
                .all(|uri| !uri.ends_with("/file_1.rs"))
            && rows[18]
                .split_ascii_whitespace()
                .any(|uri| uri.ends_with("/file_1.rs")),
        "expected LRU eviction followed by a new didOpen for file_1.rs",
    );
    Ok(())
}

fn run_mock_working_set() -> Result<()> {
    use std::collections::BTreeMap;
    let framing = ContentLengthFraming::default();
    let mut reader = BufReader::new(io::stdin().lock());
    let mut writer = io::stdout().lock();
    let mut documents = BTreeMap::new();
    let mut closed = BTreeMap::new();
    let mut trace = fs::File::create("lsp-open-documents.log")?;
    loop {
        let frame = framing.read_frame(&mut reader)?;
        match frame.get("method").and_then(Value::as_str) {
            Some("initialize") => framing.write_frame(&mut writer, &json!({
                "jsonrpc": "2.0", "id": frame["id"],
                "result": {"capabilities": {"textDocumentSync": {"openClose": true, "change": 1}}},
            }))?,
            Some("initialized") => {}
            Some("textDocument/didClose") => {
                let uri = string_at(&frame, "/params/textDocument/uri")?;
                let version = documents.remove(&uri).ok_or_else(|| anyhow!("closing unopened document"))?;
                closed.insert(uri, version);
            }
            Some("textDocument/didOpen" | "textDocument/didChange") => {
                let uri = string_at(&frame, "/params/textDocument/uri")?;
                let version = integer_at(&frame, "/params/textDocument/version")?;
                let is_open = frame["method"] == "textDocument/didOpen";
                let old = documents.insert(uri.clone(), version);
                anyhow::ensure!(old.is_none() == is_open, "incorrect open/change lifecycle: {frame}");
                writeln!(trace, "{}", documents.keys().cloned().collect::<Vec<_>>().join(" "))?;
                let text = string_at(&frame, if is_open { "/params/textDocument/text" } else { "/params/contentChanges/0/text" })?;
                publish_after_configuration(&framing, &mut reader, &mut writer, &uri, version, &text)?;
                if is_open && let Some(stale) = closed.remove(&uri) {
                    // A delayed analyzer notification from the document's previous open.
                    publish_after_configuration(&framing, &mut reader, &mut writer, &uri, stale, "broken")?;
                }
            }
            method => bail!("unexpected mock working-set notification: {method:?}"),
        }
    }
}

type NamedTest = (&'static str, fn() -> Result<()>);

fn run_tests() -> Result<()> {
    let tests: &[NamedTest] = &[
        ("bounded_document_working_set", bounded_document_working_set),
        (
            "large_source_round_trips_in_open_and_change",
            large_source_round_trips_in_open_and_change,
        ),
        (
            "persistent_did_open_and_did_change_diagnostics",
            persistent_did_open_and_did_change_diagnostics,
        ),
        #[cfg(target_os = "linux")]
        (
            "idle_server_exit_reopens_documents_in_new_generation",
            idle_server_exit_reopens_documents_in_new_generation,
        ),
        (
            "queued_cancel_does_not_replace_a_warm_analyzer",
            queued_cancel_does_not_replace_a_warm_analyzer,
        ),
        (
            "missing_rust_analyzer_is_a_failed_tool_result",
            missing_rust_analyzer_is_a_failed_tool_result,
        ),
        (
            "latest_diagnostic_burst_keeps_bounds",
            latest_diagnostic_burst_keeps_bounds,
        ),
    ];
    let mut failed = 0usize;
    for (name, test) in tests {
        print!("test {name} ... ");
        io::stdout().flush()?;
        match test() {
            Ok(()) => println!("ok"),
            Err(error) => {
                failed += 1;
                println!("FAILED");
                eprintln!("{name}: {error:#}");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} rust-lsp protocol test(s) failed");
    }
    Ok(())
}

fn large_source_round_trips_in_open_and_change() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let path = workspace.path().join("краб crab.rs");
    let tool = RustLspDiagnosticsTool::with_process(
        env::current_exe()?.to_string_lossy(),
        ["__mock_lsp", "--verify-source"],
        TEST_TIMEOUT,
        TEST_TIMEOUT,
    );
    const FILE_BYTES: usize = 2 * 1024 * 1024;
    let prefix = "// quote \", backslash \\ and ç 🦀\r\n".repeat(55_000);
    for (version, code) in [
        (1, "fn value() -> u32 { broken }\r\n"),
        (2, "fn value() -> u32 { 42 }\r\n"),
    ] {
        let mut source = prefix.clone();
        source.push_str(code);
        anyhow::ensure!(source.len() <= FILE_BYTES);
        let mut source = source.into_bytes();
        source.resize(FILE_BYTES, b' ');
        fs::write(&path, source)?;
        let result = invoke(&tool, workspace.path(), "краб crab.rs")?;
        anyhow::ensure!(
            result.ok,
            "large file diagnostics failed: {}",
            result.output
        );
        anyhow::ensure!(result.metadata["document_version"] == version);
        anyhow::ensure!(result.output.contains("error[E0308]") == (version == 1));
    }
    Ok(())
}

fn persistent_did_open_and_did_change_diagnostics() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    fs::create_dir_all(workspace.path().join("src"))?;
    let source = workspace.path().join("src/lib.rs");
    fs::write(&source, "fn value() -> u32 { broken }\n")?;
    let command = env::current_exe()?;
    let tool = RustLspDiagnosticsTool::with_process(
        command.to_string_lossy(),
        ["__mock_lsp"],
        TEST_TIMEOUT,
        TEST_TIMEOUT,
    );

    let first = invoke(&tool, workspace.path(), "src/lib.rs")?;
    if !first.ok {
        bail!("first diagnostics failed: {first:?}");
    }
    if !first.output.contains("error[E0308]") {
        bail!("first diagnostics missing mock error: {}", first.output);
    }
    if first.metadata["document_version"] != 1 {
        bail!("first document version was not 1: {}", first.metadata);
    }

    fs::write(&source, "fn value() -> u32 { 42 }\n")?;
    let second = invoke(&tool, workspace.path(), "src/lib.rs")?;
    if !second.ok {
        bail!("second diagnostics failed: {second:?}");
    }
    if second.output != "No Rust diagnostics for src/lib.rs." {
        bail!("unexpected second diagnostics: {}", second.output);
    }
    if second.metadata["document_version"] != 2 {
        bail!(
            "persistent client did not advance to version 2: {}",
            second.metadata
        );
    }
    Ok(())
}

fn queued_cancel_does_not_replace_a_warm_analyzer() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let controls = tempfile::tempdir()?;
    let entered = controls.path().join("entered");
    let release = controls.path().join("release");
    fs::write(
        workspace.path().join("lib.rs"),
        "fn value() -> u32 { broken }\n",
    )?;
    fs::write(other.path().join("lib.rs"), "fn value() -> u32 { 42 }\n")?;
    let tool = RustLspDiagnosticsTool::with_process(
        env::current_exe()?.to_string_lossy(),
        [
            "__mock_lsp".to_owned(),
            "--hold-first".to_owned(),
            entered.display().to_string(),
            release.display().to_string(),
        ],
        TEST_TIMEOUT,
        TEST_TIMEOUT,
    );
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let (ready, done) = std::sync::mpsc::channel();
    let (cancelled, polls) = (AtomicBool::new(false), AtomicUsize::new(0));
    let completed_while_analyzer_busy = std::thread::scope(|scope| -> Result<bool> {
        let active = scope.spawn(|| invoke(&tool, workspace.path(), "lib.rs"));
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !entered.exists() {
            if Instant::now() >= deadline {
                bail!("fake analyzer did not enter first diagnostics request");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        struct WaitingHost<'a> {
            cancelled: &'a AtomicBool,
            polls: &'a AtomicUsize,
        }

        impl ToolModuleHost for WaitingHost<'_> {
            fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
                self.polls.fetch_add(1, Ordering::Relaxed);
                Ok(self.cancelled.load(Ordering::Acquire))
            }
        }

        let mut host = WaitingHost {
            cancelled: &cancelled,
            polls: &polls,
        };
        let tool = &tool;
        let other = &other;
        let queued = scope.spawn(move || {
            ready
                .send(invoke_with_host(tool, other.path(), "lib.rs", &mut host))
                .unwrap();
        });
        // Give the queued peer time to enter the lock wait while it is live.
        // Stock never asks its host about cancellation while blocked there.
        let probe_until = Instant::now() + Duration::from_millis(150);
        while polls.load(Ordering::Relaxed) == 0 && Instant::now() < probe_until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let polls_while_live = polls.load(Ordering::Relaxed);
        cancelled.store(true, Ordering::Release);
        println!(" cancellation status polls before release: {polls_while_live}");
        let before_release = done.recv_timeout(Duration::from_millis(400));
        let completed_early = before_release.is_ok();
        fs::write(&release, "release")?;
        let current = active.join().unwrap()?;
        queued.join().unwrap();
        let cancelled = match before_release {
            Ok(result) => result?,
            Err(_) => done.recv_timeout(TEST_TIMEOUT)??,
        };
        if !current.ok || current.metadata["document_version"] != 1 {
            bail!("first diagnostics did not complete: {current:?}");
        }
        if cancelled.ok
            || !cancelled
                .error
                .as_deref()
                .is_some_and(|error| error.contains("invocation was canceled"))
        {
            bail!("expected ordinary pending diagnostic to be canceled: {cancelled:?}");
        }
        Ok(completed_early)
    })?;
    fs::write(
        workspace.path().join("lib.rs"),
        "fn value() -> u32 { 42 }\n",
    )?;
    let resumed = invoke(&tool, workspace.path(), "lib.rs")?;
    println!(
        " queued cancellation before release={completed_while_analyzer_busy}; next original workspace version={}",
        resumed.metadata["document_version"]
    );
    if !completed_while_analyzer_busy
        || !resumed.ok
        || resumed.metadata["document_version"] != 2
        || resumed.output != "No Rust diagnostics for lib.rs."
    {
        bail!("cancelled request displaced or blocked on the active analyzer: {resumed:?}");
    }
    Ok(())
}

fn missing_rust_analyzer_is_a_failed_tool_result() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    fs::write(workspace.path().join("lib.rs"), "fn main() {}\n")?;
    let tool = RustLspDiagnosticsTool::with_process(
        "/definitely/missing/proteus-rust-analyzer",
        std::iter::empty::<String>(),
        Duration::from_millis(100),
        Duration::from_millis(100),
    );

    let result = invoke(&tool, workspace.path(), "lib.rs")?;

    if result.ok {
        bail!("missing rust-analyzer unexpectedly succeeded");
    }
    let error = result.error.unwrap_or_default();
    if !error.contains("rust-analyzer is unavailable") {
        bail!("missing binary error is not actionable: {error}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn idle_server_exit_reopens_documents_in_new_generation() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let controls = tempfile::tempdir()?;
    let trigger = controls.path().join("exit");
    let pid_file = controls.path().join("pid");
    fs::write(
        workspace.path().join("lib.rs"),
        "fn value() -> u32 { broken }\n",
    )?;
    let tool = RustLspDiagnosticsTool::with_process(
        env::current_exe()?.to_string_lossy(),
        [
            "__mock_lsp".to_owned(),
            trigger.display().to_string(),
            pid_file.display().to_string(),
        ],
        TEST_TIMEOUT,
        TEST_TIMEOUT,
    );
    let first = invoke(&tool, workspace.path(), "lib.rs")?;
    if !first.ok || first.metadata["document_version"] != 1 {
        bail!("initial diagnostics failed: {first:?}");
    }
    let pid: u32 = fs::read_to_string(&pid_file)?.parse()?;
    fs::write(&trigger, "exit while idle")?;
    let deadline = Instant::now() + TEST_TIMEOUT;
    while Path::new(&format!("/proc/{pid}")).exists() {
        if Instant::now() >= deadline {
            bail!("mock LSP did not exit and get reaped during idle");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::remove_file(trigger)?;
    fs::write(
        workspace.path().join("lib.rs"),
        "fn value() -> u32 { 42 }\n",
    )?;
    let replacement = invoke(&tool, workspace.path(), "lib.rs")?;
    if !replacement.ok || replacement.metadata["document_version"] != 1 {
        bail!("new generation did not reopen/reset document version: {replacement:?}");
    }
    if replacement.output != "No Rust diagnostics for lib.rs." {
        bail!("unexpected replacement diagnostics: {}", replacement.output);
    }
    Ok(())
}

struct TestToolHost;

impl ToolModuleHost for TestToolHost {
    fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
        Ok(false)
    }
}

fn invoke(tool: &RustLspDiagnosticsTool, cwd: &Path, path: &str) -> Result<ToolResult> {
    invoke_with_host(tool, cwd, path, &mut TestToolHost)
}

fn invoke_with_host(
    tool: &RustLspDiagnosticsTool,
    cwd: &Path,
    path: &str,
    host: &mut dyn ToolModuleHost,
) -> Result<ToolResult> {
    let call = json!({
        "id": format!("call-{path}"),
        "name": "lsp_diagnostics",
        "args": { "path": path }
    });
    let context = ToolModuleInvocationContext {
        skills: Default::default(),
        cwd: cwd.to_path_buf(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        config: json!({}),
    };
    match tool.invoke_json(call.to_string(), serde_json::to_string(&context)?, host) {
        Ok(result) => Ok(serde_json::from_str(result.as_str())?),
        Err(error) => Err(anyhow!("module error: {}", error.message)),
    }
}

fn run_mock_lsp() -> Result<()> {
    let hold_first = env::args().nth(2).as_deref() == Some("--hold-first");

    let verify_source = env::args().nth(2).as_deref() == Some("--verify-source");
    let verify = |uri: &str, text: &str| -> Result<()> {
        if verify_source {
            let file = url::Url::parse(uri)?
                .to_file_path()
                .map_err(|_| anyhow!("expected a file URI"))?;
            anyhow::ensure!(
                fs::read(file)? == text.as_bytes(),
                "LSP input body differed from the source"
            );
        }
        Ok(())
    };
    if let (false, Some(trigger), Some(pid_file)) =
        (hold_first, env::args().nth(2), env::args().nth(3))
    {
        fs::write(pid_file, std::process::id().to_string())?;
        std::thread::spawn(move || {
            while !Path::new(&trigger).exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::process::exit(0);
        });
    }
    let framing = ContentLengthFraming::default();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut initialized = false;
    let mut opened_uri = None::<String>;
    loop {
        let message = framing.read_frame(&mut reader)?;
        match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                let id = message
                    .get("id")
                    .cloned()
                    .ok_or_else(|| anyhow!("initialize request missing id"))?;
                framing.write_frame(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "capabilities": {
                                "textDocumentSync": { "openClose": true, "change": 1 }
                            },
                            "serverInfo": { "name": "mock-rust-analyzer", "version": "1" }
                        }
                    }),
                )?;
            }
            Some("initialized") => initialized = true,
            Some("textDocument/didOpen") => {
                if !initialized {
                    bail!("didOpen arrived before initialized");
                }
                let uri = string_at(&message, "/params/textDocument/uri")?;
                let version = integer_at(&message, "/params/textDocument/version")?;
                let text = string_at(&message, "/params/textDocument/text")?;
                verify(&uri, &text)?;
                opened_uri = Some(uri.clone());
                if hold_first && text.contains("broken") {
                    let entered = env::args()
                        .nth(3)
                        .ok_or_else(|| anyhow!("missing entry marker"))?;
                    let release = env::args()
                        .nth(4)
                        .ok_or_else(|| anyhow!("missing release marker"))?;
                    fs::write(entered, "waiting")?;
                    while !Path::new(&release).exists() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                publish_after_configuration(
                    &framing,
                    &mut reader,
                    &mut writer,
                    &uri,
                    version,
                    &text,
                )?;
            }
            Some("textDocument/didChange") => {
                let uri = string_at(&message, "/params/textDocument/uri")?;
                if opened_uri.as_deref() != Some(uri.as_str()) {
                    bail!("didChange arrived for a document that was not opened");
                }
                let version = integer_at(&message, "/params/textDocument/version")?;
                let text = string_at(&message, "/params/contentChanges/0/text")?;
                verify(&uri, &text)?;
                publish_after_configuration(
                    &framing,
                    &mut reader,
                    &mut writer,
                    &uri,
                    version,
                    &text,
                )?;
            }
            Some(method) => bail!("unexpected mock LSP method: {method}"),
            None => bail!("unexpected response received by mock LSP: {message}"),
        }
    }
}

fn publish_after_configuration(
    framing: &ContentLengthFraming,
    reader: &mut impl io::BufRead,
    writer: &mut impl Write,
    uri: &str,
    version: i64,
    text: &str,
) -> Result<()> {
    let request_id = 10_000 + version;
    framing.write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "workspace/configuration",
            "params": { "items": [{ "section": "rust-analyzer" }] }
        }),
    )?;
    let response = framing.read_frame(reader)?;
    if response.get("id") != Some(&json!(request_id))
        || response.get("result") != Some(&json!([null]))
    {
        bail!("client returned an invalid workspace/configuration response: {response}");
    }
    framing.write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///unrelated.rs",
                "version": version,
                "diagnostics": []
            }
        }),
    )?;
    if text.contains("wide_diagnostics_fixture") {
        let position = json!({"line":0,"character":0});
        let diagnostic = |message: String| {
            json!({
                "range":{"start":position,"end":position},
                "code":23,"source":"rustc","severity":2,"message":message,
            })
        };
        let mut latest: Vec<_> = (0..100)
            .map(|i| {
                diagnostic(if i == 0 {
                    "  Новый\u{2003}report  on the first row\n".to_owned()
                } else {
                    format!("current diagnostic {i}")
                })
            })
            .collect();
        // Oversized result list still reports its total count; unseen rows
        // need not be valid diagnostics. A stale version ignores its payload.
        latest.extend((0..26).map(|_| json!({"unread":"out of bound"})));
        for (report_version, payload) in [
            (version, json!([diagnostic("preliminary".to_owned())])),
            (version - 1, json!("ignored stale payload")),
            (version, Value::Array(latest)),
        ] {
            framing.write_frame(
                writer,
                &json!({
                    "jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
                    "params":{"uri":uri,"version":report_version,"diagnostics":payload},
                }),
            )?;
        }
        return Ok(());
    }
    let diagnostics = if text.contains("broken") {
        vec![json!({
            "range": {
                "start": { "line": 0, "character": 20 },
                "end": { "line": 0, "character": 26 }
            },
            "severity": 1,
            "code": "E0308",
            "source": "mock-rust-analyzer",
            "message": "mismatched types"
        })]
    } else {
        Vec::new()
    };
    framing.write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "version": version,
                "diagnostics": diagnostics
            }
        }),
    )?;
    Ok(())
}

fn string_at(message: &Value, pointer: &str) -> Result<String> {
    message
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("missing string at {pointer}: {message}"))
}

fn integer_at(message: &Value, pointer: &str) -> Result<i64> {
    message
        .pointer(pointer)
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("missing integer at {pointer}: {message}"))
}

fn latest_diagnostic_burst_keeps_bounds() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    fs::write(
        workspace.path().join("lib.rs"),
        "fn wide_diagnostics_fixture() {}",
    )?;
    let tool = RustLspDiagnosticsTool::with_process(
        env::current_exe()?.to_string_lossy(),
        ["__mock_lsp"],
        TEST_TIMEOUT,
        TEST_TIMEOUT,
    );
    let reply = invoke(&tool, workspace.path(), "lib.rs")?;
    anyhow::ensure!(reply.ok, "burst diagnostics failed: {reply:?}");
    anyhow::ensure!(
        reply.metadata["diagnostic_count"] == 126
            && reply.metadata["returned_diagnostics"] == 100
            && reply.metadata["truncated"] == true,
        "diagnostic bounds changed",
    );
    let rows = reply.metadata["diagnostics"].as_array().unwrap();
    anyhow::ensure!(
        rows[0]["message"] == "Новый report on the first row"
            && rows[99]["message"] == "current diagnostic 99"
            && rows[1]["code"] == "23",
        "no longer returning the latest normalized report",
    );
    Ok(())
}
