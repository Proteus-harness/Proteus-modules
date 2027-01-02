//! Git tools reference process module: read-only git_status and git_diff.
//!
//! These tools run fixed git subcommands in the current workspace. They are
//! process tools, not core runtime behavior, so coding profiles can opt into
//! them through `tools.enabled` and policy.

use std::{
    io::Read,
    path::{Component, Path},
    process::{Child, Command, ExitStatus, Stdio},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use proteus_contracts::process_module::{
    ModuleRegistry, ProcessModuleError, ToolModule, ToolModuleHostMut, ToolModuleInvocationContext,
};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json};

const TIMEOUT_MS: u64 = 60_000;
const CANCEL_POLL: Duration = Duration::from_millis(25);
const DEFAULT_MAX_BYTES: usize = 64 * 1024;
const MAX_MAX_BYTES: usize = 200 * 1024;

mod exit_wait;

#[derive(Debug, Clone, Copy)]
enum GitCommand {
    Status,
    Diff,
}

impl GitCommand {
    fn status_spec() -> Value {
        json!({
            "name": "git_status",
            "description": "Show the current git branch and working tree status in short format.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum output bytes to return. Defaults to 65536 and is capped at 204800."
                    }
                }
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "ReadOnly",
            "supports_parallel_tool_calls": true,
            "timeout_ms": TIMEOUT_MS,
            "metadata": {
                "hot": true,
                "category": "git",
                "tags": ["git", "status", "workspace"],
                "aliases": ["git status", "working tree", "changed files"]
            }
        })
    }

    fn diff_spec() -> Value {
        json!({
            "name": "git_diff",
            "description": "Show a bounded git diff for the workspace, optionally scoped to staged changes or a relative path.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "cached": {
                        "type": "boolean",
                        "description": "When true, show staged changes with git diff --cached."
                    },
                    "stat": {
                        "type": "boolean",
                        "description": "When true, show --stat instead of patch text."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional workspace-relative pathspec. Absolute paths and parent traversal are rejected."
                    },
                    "context_lines": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Unified diff context lines. Defaults to 3 and is capped at 20."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum output bytes to return. Defaults to 65536 and is capped at 204800."
                    }
                }
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "ReadOnly",
            "supports_parallel_tool_calls": true,
            "timeout_ms": TIMEOUT_MS,
            "metadata": {
                "hot": true,
                "category": "git",
                "tags": ["git", "diff", "patch", "changes"],
                "aliases": ["git diff", "show changes", "review diff"]
            }
        })
    }
}

impl ToolModule for GitCommand {
    fn spec_json(&self) -> String {
        match self {
            Self::Status => Self::status_spec(),
            Self::Diff => Self::diff_spec(),
        }
        .to_string()
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        invoke_tool(call_json, context_json, *self, || {
            host.is_cancelled().map_err(std::io::Error::other)
        })
    }
}

#[derive(Debug, Deserialize)]
struct ToolCallDto {
    id: String,
    name: String,
    #[serde(default)]
    args: Value,
}

fn invoke_tool(
    call_json: String,
    context_json: String,
    command_kind: GitCommand,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> Result<String, ProcessModuleError> {
    let mut call = match parse_call(&call_json) {
        Ok(call) => call,
        Err(error) => return Err(ProcessModuleError::new(error)),
    };
    drop(call_json);
    let cwd = match serde_json::from_str::<ToolModuleInvocationContext>(&context_json) {
        Ok(context) => context.cwd,
        Err(error) => {
            return Err(ProcessModuleError::new(format!(
                "failed to parse ToolModuleInvocationContext: {error}"
            )));
        }
    };
    drop(context_json);
    invoke_impl(&mut call, &cwd, command_kind, cancelled).or_else(|error| {
        Ok(tool_result(
            &call.id,
            &call.name,
            false,
            String::new(),
            Some(error),
            json!({}),
        )
        .to_string())
    })
}

fn parse_call(call_json: &str) -> Result<ToolCallDto, String> {
    serde_json::from_str(call_json).map_err(|e| format!("failed to parse ToolCall: {e}"))
}

fn invoke_impl(
    call: &mut ToolCallDto,
    cwd: &Path,
    command_kind: GitCommand,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> Result<String, String> {
    let max_bytes = optional_usize(&call.args, "max_bytes")?
        .unwrap_or(DEFAULT_MAX_BYTES)
        .min(MAX_MAX_BYTES);
    let cwd_path = cwd;
    if !cwd_path.exists() {
        return Err(format!("cwd does not exist: {}", cwd_path.display()));
    }

    check_cancelled(&cancelled).map_err(|error| error.to_string())?;
    let mut command = Command::new("git");
    command.current_dir(cwd_path);
    proteus_contracts::git_support::protect_readonly_git(&mut command)
        .map_err(|error| error.to_string())?;
    command
        .current_dir(cwd_path)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.external=",
            "-c",
            "diff.trustExitCode=false",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    match command_kind {
        GitCommand::Status => {
            command.args(["status", "--short", "--branch"]);
        }
        GitCommand::Diff => {
            command.arg("diff");
            command.args(["--no-ext-diff", "--no-textconv"]);
            if call
                .args
                .get("cached")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                command.arg("--cached");
            }
            if call
                .args
                .get("stat")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                command.arg("--stat");
            } else {
                let context_lines = optional_nonnegative_usize(&call.args, "context_lines")?
                    .unwrap_or(3)
                    .min(20);
                command.arg(format!("--unified={context_lines}"));
            }
            if let Some(path) = call.args.get("path").and_then(Value::as_str) {
                validate_relative_pathspec(path)?;
                command.arg("--").arg(path);
            }
        }
    }

    // The validated arguments now belong to Command. Keep only the reply identity.
    drop(std::mem::take(&mut call.args));
    check_cancelled(&cancelled).map_err(|error| error.to_string())?;
    let child = command
        .spawn()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    let (output, timed_out) = wait_with_timeout(
        child,
        Duration::from_millis(TIMEOUT_MS),
        max_bytes,
        cancelled,
    )
    .map_err(|e| format!("failed to wait for git: {e}"))?;

    Ok(finish_git_result(
        call,
        command_kind,
        output,
        timed_out,
        max_bytes,
    ))
}

fn check_cancelled(cancelled: impl Fn() -> std::io::Result<bool>) -> std::io::Result<()> {
    if cancelled()? {
        Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "git command canceled",
        ))
    } else {
        Ok(())
    }
}

fn finish_git_result(
    call: &ToolCallDto,
    command_kind: GitCommand,
    output: GitOutput,
    timed_out: bool,
    max_bytes: usize,
) -> String {
    let ok = output.status.success() && !timed_out;
    let (mut rendered, split) =
        if !output.stdout.bytes.is_empty() && !output.stderr.bytes.is_empty() {
            (
                String::new(),
                Some((output.stdout.bytes, output.stderr.bytes)),
            )
        } else {
            (
                render_single_git_output(output.stdout.bytes, output.stderr.bytes),
                None,
            )
        };
    if split.is_none() && rendered.is_empty() && ok {
        rendered = match command_kind {
            GitCommand::Status => "(clean working tree)".to_owned(),
            GitCommand::Diff => "(no diff)".to_owned(),
        };
    }

    let status = output.status.code();
    let error = if timed_out {
        Some(format!("git command timed out after {TIMEOUT_MS}ms"))
    } else if ok {
        None
    } else {
        Some(match status {
            Some(code) => format!("git exited with code {code}"),
            None => "git terminated by signal".to_owned(),
        })
    };
    let metadata = json!({
        "status": status,
        "stdout_bytes": output.stdout.original_len,
        "stderr_bytes": output.stderr.original_len,
        "stdout_truncated": output.stdout.truncated,
        "stderr_truncated": output.stderr.truncated,
        "timed_out": timed_out,
        "timeout_ms": TIMEOUT_MS,
        "max_bytes": max_bytes,
    });

    if let Some((stdout, stderr)) = split {
        return encode_split_git_result(&call.id, &call.name, ok, stdout, stderr, error, metadata);
    }

    let width = rendered.len();
    // Keep the shortcut around the usual 64 KiB line-oriented capture.
    // The formatter is already efficient for long literal spans, or
    // when a separate whole-wire UTF-8 check costs more than it saves.
    // Check the tail first, where a byte cut may have left a replacement.
    if !(48 * 1024..=96 * 1024).contains(&width)
        || !rendered.as_bytes()[..512].contains(&b'\n')
        || !rendered.as_bytes()[width - 64..].is_ascii()
        || !rendered.is_ascii()
    {
        return tool_result(&call.id, &call.name, ok, rendered, error, metadata).to_string();
    }
    let reply = tool_result(&call.id, &call.name, ok, rendered, error, metadata);
    // Most diff lines only add one escaped LF. Avoid the formatter's
    // growing buffer without a second escape scan; the standard writer
    // still handles denser escapes and arbitrarily sized metadata.
    let mut wire = Vec::with_capacity(width + width / 16 + 512);
    serde_json::to_writer(&mut wire, &reply).expect("writing Git result JSON to a Vec");
    drop(reply);
    wire.shrink_to_fit();
    String::from_utf8(wire).expect("Git result JSON is UTF-8")
}

fn owned_lossy_output(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let invalid = error.utf8_error();
            let mut bytes = error.into_bytes();
            if bytes.len() >= 8 * 1024 && invalid.error_len().is_none() {
                // A large byte-bounded diff often stops inside one scalar.
                // The entire prefix is already known to be valid: replace
                // only the unfinished tail in the owned capture rather than
                // allocating a second lossy copy of all the text.
                const REPLACEMENT: &[u8] = "�".as_bytes();
                bytes.truncate(invalid.valid_up_to());
                bytes.reserve_exact(REPLACEMENT.len());
                bytes.extend_from_slice(REPLACEMENT);
                let mut text = String::from_utf8(bytes)
                    .expect("valid UTF-8 prefix followed by a replacement character");
                // As in the lossy path, don't pin pipe growth slack.
                text.shrink_to_fit();
                return text;
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }
}

fn render_single_git_output(stdout: Vec<u8>, stderr: Vec<u8>) -> String {
    debug_assert!(stdout.is_empty() || stderr.is_empty());
    if stdout.is_empty() {
        owned_lossy_output(stderr)
    } else {
        owned_lossy_output(stdout)
    }
}

struct JoinedGitOutput<'a> {
    stdout: &'a str,
    stderr: &'a str,
}

impl std::fmt::Display for JoinedGitOutput<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.stdout)?;
        formatter.write_str("\n")?;
        formatter.write_str(self.stderr)
    }
}

impl Serialize for JoinedGitOutput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

// Stream the two captured channels into one JSON string. Keep the existing
// result's actual map order (including serde_json's preserve_order feature)
// instead of materializing another full joined output String.
struct SplitGitReply<'a> {
    shell: &'a serde_json::Map<String, Value>,
    output: JoinedGitOutput<'a>,
}

impl Serialize for SplitGitReply<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.shell.len()))?;
        for (key, value) in self.shell {
            if key == "output" {
                map.serialize_entry(key, &self.output)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn encode_split_git_result(
    call_id: &str,
    name: &str,
    ok: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    error: Option<String>,
    metadata: Value,
) -> String {
    let stdout = owned_lossy_output(stdout);
    let diagnostic = String::from_utf8_lossy(&stderr);
    let shell = tool_result(call_id, name, ok, String::new(), error, metadata);
    let reply = SplitGitReply {
        shell: shell.as_object().expect("Git result object"),
        output: JoinedGitOutput {
            stdout: &stdout,
            stderr: &diagnostic,
        },
    };
    // As for the single-channel writer, ordinary line-oriented output
    // usually needs only modest escape headroom. Stock serde handles more.
    let width = stdout.len() + diagnostic.len() + 1;
    let mut wire = Vec::with_capacity(width + width / 16 + 512);
    serde_json::to_writer(&mut wire, &reply).expect("writing Git result JSON to a Vec");
    drop(stdout);
    drop(diagnostic);
    drop(stderr);
    wire.shrink_to_fit();
    String::from_utf8(wire).expect("Git result JSON is UTF-8")
}

fn tool_result(
    call_id: &str,
    tool_name: &str,
    ok: bool,
    output: String,
    error: Option<String>,
    metadata: Value,
) -> Value {
    let mut metadata = metadata;
    if let Some(object) = metadata.as_object_mut() {
        object.insert("tool".to_owned(), json!(tool_name));
    }
    // Передаём владение готовой строкой вместо её копирования через json!.
    Value::Object(
        [
            ("call_id", Value::String(call_id.to_owned())),
            ("ok", Value::Bool(ok)),
            ("output", Value::String(output)),
            ("content", Value::Array(Vec::new())),
            ("error", error.map_or(Value::Null, Value::String)),
            ("metadata", metadata),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect(),
    )
}

fn optional_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let value = optional_nonnegative_usize(args, key)?;
    if value == Some(0) {
        return Err(format!("'{key}' must be greater than zero"));
    }
    Ok(value)
}

fn optional_nonnegative_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let Some(number) = value.as_u64() else {
        return Err(format!("'{key}' must be a non-negative integer"));
    };
    usize::try_from(number)
        .map(Some)
        .map_err(|_| format!("'{key}' exceeds the platform integer range"))
}

fn validate_relative_pathspec(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("path must not be empty".to_owned());
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return Err("path must be workspace-relative".to_owned());
    }
    for component in path.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err("path must not contain parent traversal".to_owned());
        }
    }
    Ok(())
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    original_len: usize,
    truncated: bool,
}

struct GitOutput {
    status: ExitStatus,
    stdout: BoundedBuffer,
    stderr: BoundedBuffer,
}

type CaptureReader = JoinHandle<std::io::Result<BoundedBuffer>>;

fn start_pipe_reader(
    mut pipe: impl Read + Send + 'static,
    max_bytes: usize,
) -> std::io::Result<CaptureReader> {
    std::thread::Builder::new().spawn(move || read_limited(&mut pipe, max_bytes))
}

fn start_pipe_readers(child: &mut Child, max_bytes: usize) -> std::io::Result<[CaptureReader; 2]> {
    let stdout = child.stdout.take().expect("stdout pipe");
    let stderr = child.stderr.take().expect("stderr pipe");
    let result = (|| {
        Ok([
            start_pipe_reader(stdout, max_bytes)?,
            start_pipe_reader(stderr, max_bytes)?,
        ])
    })();
    if result.is_err() {
        // The child already exists. Resource exhaustion must not panic past
        // its owner or leave a running Git command behind this failed request.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn wait_with_timeout(
    mut child: Child,
    timeout: Duration,
    max_bytes: usize,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> std::io::Result<(GitOutput, bool)> {
    let exit_wait = exit_wait::ChildExitWait::new(child.id());
    let [stdout_handle, stderr_handle] = start_pipe_readers(&mut child, max_bytes)?;
    let start = Instant::now();
    let mut timed_out = false;
    let mut cancellation = None;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        cancellation = check_cancelled(&cancelled).err();
        timed_out = start.elapsed() >= timeout;
        if cancellation.is_some() || timed_out {
            let _ = child.kill();
            break child.wait()?;
        }
        exit_wait.wait(timeout.saturating_sub(start.elapsed()).min(CANCEL_POLL));
    };
    let stdout = join_reader(stdout_handle)?;
    let stderr = join_reader(stderr_handle)?;
    if let Some(error) = cancellation {
        return Err(error);
    }
    // Exit readiness can win before the wait-loop probe, or Stop can
    // arrive while the captured pipes finish. Never publish that stale reply.
    check_cancelled(cancelled)?;
    Ok((
        GitOutput {
            status,
            stdout,
            stderr,
        },
        timed_out,
    ))
}

fn read_limited<R: Read>(reader: &mut R, max_bytes: usize) -> std::io::Result<BoundedBuffer> {
    let mut output = Vec::new();
    let mut original_len = 0usize;
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        original_len += read;
        if output.len() < max_bytes {
            let retained = read.min(max_bytes - output.len());
            let required = output.len() + retained;
            if required > output.capacity() {
                // Grow lazily and geometrically, but the last step must
                // not reserve more than this stream may retain.
                let capacity = output.capacity().saturating_mul(2).max(8);
                let target = capacity.max(required).min(max_bytes);
                output.reserve_exact(target - output.len());
            }
            output.extend_from_slice(&buffer[..retained]);
        }
    }
    Ok(BoundedBuffer {
        bytes: output,
        original_len,
        truncated: original_len > max_bytes,
    })
}

fn join_reader(
    handle: JoinHandle<std::io::Result<BoundedBuffer>>,
) -> std::io::Result<BoundedBuffer> {
    match handle.join() {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::other("reader thread panicked")),
    }
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    registry.register_tool(Box::new(GitCommand::Status))?;
    registry.register_tool(Box::new(GitCommand::Diff))
}

#[cfg(test)]
mod tests;
