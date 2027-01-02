//! Persistent terminal tools: pipes by default, PTY with explicit `tty=true`.
//! Launch, session ownership and output collection are separate local modules.

use crate::sandbox::{SandboxKind, SandboxPolicy, resolve_workdir};
use anyhow::{Context, Result, anyhow};
use proteus_contracts::process_module::{ToolModuleHostMut, ToolModuleInvocationContext};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_EXEC_YIELD_MS: u64 = 10_000;
const DEFAULT_WRITE_YIELD_MS: u64 = 250;
const MIN_YIELD_MS: u64 = 250;
/// Пустой `chars` — это poll; заставляем модель ждать заметное время вместо
/// busy-loop из коротких пустых вызовов (Codex-семантика).
const MIN_EMPTY_WRITE_YIELD_MS: u64 = 5_000;
const MAX_YIELD_MS: u64 = 30_000;
/// Спековый timeout: max yield + запас на spawn/drain.
const EXEC_SPEC_TIMEOUT_MS: u64 = 60_000;
const WRITE_SPEC_TIMEOUT_MS: u64 = 330_000;
const MAX_EMPTY_WRITE_YIELD_MS: u64 = 300_000;
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 10_000;
const APPROX_BYTES_PER_TOKEN: u64 = 4;
/// Непрочитанный вывод сессии между вызовами; сохраняются начало и конец.
const SESSION_BUFFER_LIMIT: usize = 1024 * 1024;
const MAX_SESSIONS: usize = 16;
const SESSION_MAX_IDLE: Duration = Duration::from_secs(30 * 60);
const SESSION_JANITOR_INTERVAL: Duration = Duration::from_secs(60);
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// После выхода процесса даём reader'у дочитать хвост из PTY.
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(50);

mod capture;
#[cfg(target_os = "linux")]
mod image;
mod output;
mod pipe_lifetime;
mod process;
mod pty_lifetime;
mod reader;
mod session;
mod spec;
mod terminal;

pub(crate) use capture::{CaptureStore, ReadCaptureTool};
use output::*;
use process::spawn_session;
use session::*;
pub(crate) use spec::{ExecCommandTool, WriteStdinTool};

#[cfg(test)]
fn exec_command_impl(
    call_json: &str,
    context_json: &str,
    capture: Option<&Arc<CaptureStore>>,
    host: &mut ToolModuleHostMut<'_>,
) -> Result<String> {
    exec_with_profile(false, call_json, context_json, capture, host)
}

fn exec_with_profile(
    managed_context: bool,
    call_json: &str,
    context_json: &str,
    capture: Option<&Arc<CaptureStore>>,
    host: &mut ToolModuleHostMut<'_>,
) -> Result<String> {
    ensure_not_cancelled(host)?;
    let call: Value =
        serde_json::from_str(call_json).with_context(|| "failed to parse ToolCall JSON")?;
    let context: ToolModuleInvocationContext = serde_json::from_str(context_json)
        .with_context(|| "failed to parse ToolModuleInvocationContext")?;
    let call_id = call
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let args = call.get("args");
    let cmd = args
        .and_then(|args| args.get("cmd"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("exec_command requires string arg 'cmd'"))?;
    let escalated = args
        .and_then(|args| args.get("with_escalated_permissions"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sandbox_policy = if escalated {
        SandboxPolicy::not_required()
    } else {
        SandboxPolicy::detect(context.cwd.to_string_lossy().as_ref())
    };
    execute_command(
        call_id,
        args,
        cmd,
        &context,
        escalated,
        sandbox_policy,
        managed_context,
        capture,
        host,
    )
}

fn execute_command(
    call_id: String,
    args: Option<&Value>,
    cmd: &str,
    context: &ToolModuleInvocationContext,
    escalated: bool,
    sandbox_policy: SandboxPolicy,
    managed_context: bool,
    capture: Option<&Arc<CaptureStore>>,
    host: &mut ToolModuleHostMut<'_>,
) -> Result<String> {
    ensure_not_cancelled(host)?;
    let cwd = context.cwd.to_string_lossy();
    let resolved = match resolve_workdir(
        cwd.as_ref(),
        args.and_then(|args| args.get("workdir")),
        escalated,
    ) {
        Ok(resolved) => resolved,
        Err(error) => return crate::result::workdir_error(call_id, error),
    };
    let yield_time_ms = resolve_yield_time_ms(args, DEFAULT_EXEC_YIELD_MS);
    let max_output_bytes = resolve_max_output_bytes(args);
    let tty = args
        .and_then(|args| args.get("tty"))
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| anyhow!("exec_command arg 'tty' must be a boolean"))
        })
        .transpose()?
        .unwrap_or(false);
    let sandbox = sandbox_policy.select(escalated, false)?;

    let shell =
        crate::managed_context::ExecShell::resolve(managed_context, context, &resolved.workspace)?;
    #[cfg(target_os = "linux")]
    if let Some(request) = image::request(cmd) {
        return image::view(
            call_id,
            request,
            args,
            &resolved,
            sandbox.as_ref(),
            tty,
            host,
        );
    }
    let owner = ExecSessionOwner::from_context(context, &resolved.workspace);
    // Capture admission must precede session pruning as well as OS spawn.
    let started = Instant::now();
    let (session_id, session) = capture::admit(capture, owner, tty, |owner, prepared| {
        if prepared.is_some() {
            ensure_not_cancelled(host)?;
        }
        spawn_session(
            shell,
            cmd,
            tty,
            &resolved.workspace,
            &resolved.workdir,
            sandbox,
            owner,
            prepared,
            host.supports_terminal_publish(),
        )
    })?;
    if let Some(terminal) = &session.terminal
        && let Err(error) = host.publish_terminal(terminal.descriptor())
    {
        terminate_session(session_id, &session);
        return Err(anyhow!("failed to publish terminal: {error}"));
    }
    let _interaction = match session.lock_interaction(host) {
        Ok(guard) => guard,
        Err(error) => {
            terminate_session(session_id, &session);
            return Err(error);
        }
    };
    recheck_owned_session(session_id, &session, context)?;
    let collected = match wait_and_collect(&session, Wait::Fixed(yield_time_ms), host) {
        Ok(collected) => collected,
        Err(error) => {
            terminate_session(session_id, &session);
            return Err(error);
        }
    };
    let wall_time = started.elapsed();
    if collected.exited {
        lock(sessions()).remove(&session_id);
    }

    let mut metadata = json!({
        "workdir": resolved.workdir,
        "sandbox": session.sandbox.as_ref().map(SandboxKind::label),
        "escalated": escalated,
        "tty": tty,
    });
    if !collected.exited {
        metadata["exec_generation"] = json!(session.generation);
    }
    if let Some(receipt) = capture.and_then(|store| store.metadata(session.capture.as_ref())) {
        metadata["source_capture"] = receipt;
    }
    Ok(render_result(
        &call_id,
        session_id,
        collected,
        wall_time,
        max_output_bytes,
        metadata,
    ))
}

fn write_stdin_impl(
    call_json: &str,
    context_json: &str,
    capture: Option<&Arc<CaptureStore>>,
    host: &mut ToolModuleHostMut<'_>,
) -> Result<String> {
    ensure_not_cancelled(host)?;
    let call: Value =
        serde_json::from_str(call_json).with_context(|| "failed to parse ToolCall JSON")?;
    let context: ToolModuleInvocationContext = serde_json::from_str(context_json)
        .with_context(|| "failed to parse ToolModuleInvocationContext")?;
    let call_id = call
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let args = call.get("args");
    let session_id = args
        .and_then(|args| args.get("session_id"))
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("write_stdin requires integer arg 'session_id'"))?;
    let chars = args
        .and_then(|args| args.get("chars"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let wait = resolve_write_wait(args, chars);
    let max_output_bytes = resolve_max_output_bytes(args);

    let session = owned_session(session_id, &context)?;
    let _interaction = session.lock_interaction(host)?;
    // A queued interaction may outlive the previous interaction's terminal
    // result. Never write to or drain its stale Arc after store removal.
    recheck_owned_session(session_id, &session, &context)?;

    if !chars.is_empty() {
        if !session.tty {
            if chars != "\u{3}" {
                anyhow::bail!(
                    "stdin is closed for this session; rerun exec_command with tty=true to keep stdin open"
                );
            }
            session
                .control
                .interrupt()
                .context("failed to interrupt session")?;
            session.note_input();
        } else {
            match session.control.write(chars.as_bytes()) {
                Ok(()) => {
                    session.note_input();
                    // Pinned Codex gives the PTY 100ms to react before polling.
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) if !lock(&session.output).exited => {
                    return Err(anyhow!(error).context("failed to write to session stdin"));
                }
                Err(_) => {} // Report the known exit when a write races with EOF.
            }
        }
    }
    let started = Instant::now();
    let collected = match wait_and_collect(&session, wait, host) {
        Ok(collected) => collected,
        Err(error) => {
            // Cancelling a poll ends only this wait. The launched command and
            // its handle remain owned until exit, explicit interrupt or idle
            // cleanup, so a later turn can continue polling the same session.
            if !invocation_is_cancelled(host).unwrap_or(false) {
                terminate_session(session_id, &session);
            }
            return Err(error);
        }
    };
    let wall_time = started.elapsed();
    if collected.exited {
        lock(sessions()).remove(&session_id);
    }

    let mut metadata = json!({
        "stdin_bytes": chars.len(),
        "exec_generation": session.generation,
        "tty": session.tty,
        "sandbox": session.sandbox.as_ref().map(SandboxKind::label),
    });
    // Legacy cross-binding interaction remains valid, but cannot disclose the
    // capture handle of another bound store or start a replacement capture.
    if let Some(receipt) = capture.and_then(|store| store.metadata(session.capture.as_ref())) {
        metadata["source_capture"] = receipt;
    }
    Ok(render_result(
        &call_id,
        session_id,
        collected,
        wall_time,
        max_output_bytes,
        metadata,
    ))
}

fn resolve_yield_time_ms(args: Option<&Value>, default_ms: u64) -> u64 {
    args.and_then(|args| args.get("yield_time_ms"))
        .and_then(Value::as_u64)
        .map_or(default_ms, |requested| {
            requested.clamp(MIN_YIELD_MS, MAX_YIELD_MS)
        })
}

fn resolve_write_wait(args: Option<&Value>, chars: &str) -> Wait {
    if !chars.is_empty() {
        return Wait::Fixed(resolve_yield_time_ms(args, DEFAULT_WRITE_YIELD_MS));
    }
    match args.and_then(|args| args.get("yield_time_ms")) {
        None => Wait::DefaultPoll,
        Some(value) => Wait::Fixed(
            value
                .as_u64()
                .unwrap_or(MIN_EMPTY_WRITE_YIELD_MS)
                .clamp(MIN_EMPTY_WRITE_YIELD_MS, MAX_EMPTY_WRITE_YIELD_MS),
        ),
    }
}

fn resolve_max_output_bytes(args: Option<&Value>) -> usize {
    let tokens = args
        .and_then(|args| args.get("max_output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    usize::try_from(tokens.saturating_mul(APPROX_BYTES_PER_TOKEN)).unwrap_or(usize::MAX)
}

fn ensure_not_cancelled(host: &mut ToolModuleHostMut<'_>) -> Result<()> {
    if invocation_is_cancelled(host)? {
        anyhow::bail!("tool invocation canceled");
    }
    Ok(())
}

fn invocation_is_cancelled(host: &mut ToolModuleHostMut<'_>) -> Result<bool> {
    match host.is_cancelled() {
        Ok(cancelled) => Ok(cancelled),
        Err(error) => Err(anyhow!(
            "failed to query module cancellation: {}",
            error.message
        )),
    }
}

#[cfg(test)]
mod tests;
