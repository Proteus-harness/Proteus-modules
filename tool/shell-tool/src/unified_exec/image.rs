//! Explicit, non-interactive exec_command builtin. No ordinary command output
//! (including output from an untrusted build) is inspected for paths or blobs.
use super::{SandboxKind, ToolModuleHostMut, ensure_not_cancelled};
use crate::sandbox::ResolvedWorkdir;
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use proteus_contracts::domain::{ToolContent, ToolResult};
use rustix::fs::{MemfdFlags, memfd_create};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Seek},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const LIMIT: u64 = 1024 * 1024;
const USAGE: &str = "Usage: view-image [--crop X Y W H] [--max-edge 128..2048] 'relative/path.png' (standalone, no shell expansion)";

pub(super) fn request(cmd: &str) -> Option<&str> {
    let rest = cmd.trim().strip_prefix("view-image")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest.trim_start())
}

pub(super) fn view(
    id: String,
    request: &str,
    args: Option<&Value>,
    dir: &ResolvedWorkdir,
    sandbox: Option<&SandboxKind>,
    tty: bool,
    host: &mut ToolModuleHostMut<'_>,
) -> Result<String> {
    let error = |message: &str| -> Result<String> {
        Ok(serde_json::to_string(&ToolResult::error(
            id.clone(),
            message,
        ))?)
    };
    let Some(sandbox) = sandbox.filter(|_| !tty) else {
        return error("view-image needs a sandboxed exec_command without tty or escalation.");
    };
    if request.is_empty() || request.len() > 8192 || request.contains(['\0', '\r', '\n']) {
        return error(USAGE);
    }
    // A preview never yields a terminal session or writes a capture. Internal
    // decoder bytes go to an anonymous, per-call fd, never a terminal buffer.
    let timeout_ms = args
        .and_then(|a| a.get("timeout_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(15000)
        .clamp(1, 15000);
    let mut pixels = File::from(memfd_create("proteus-preview", MemfdFlags::CLOEXEC)?);
    ensure_not_cancelled(host)?;
    let start = Instant::now();
    let child = Command::new(sandbox.executable())
        .env_clear()
        .args([
            "--die-with-parent",
            "--unshare-net",
            "--unshare-pid",
            "--unshare-ipc",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--dev",
            "/dev",
            "--ro-bind",
            &dir.workdir,
            "/work",
            "--chdir",
            "/work",
            "/usr/bin/python3",
            "-IB",
            "-c",
            include_str!("image.py"),
            request,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(pixels.try_clone()?))
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("could not start sandboxed view-image")?;
    let (output, timeout) = crate::execution::wait_with_timeout_and_cancel(
        child,
        Duration::from_millis(timeout_ms),
        &mut || {
            host.is_cancelled()
                .map_err(|e| std::io::Error::other(e.message))
        },
    )?;
    ensure_not_cancelled(host)?;
    if timeout {
        return error("view-image timed out");
    }
    if !output.status.success() {
        return error(match output.status.code() {
            Some(2) => USAGE,
            Some(3) => "Image must be a regular file under workdir without symlinks or '..'.",
            Some(4) => {
                "Unsupported or invalid picture. Use PNG/JPEG/WebP/GIF up to 24 MiB and 32 MP."
            }
            Some(5) => "Crop must lie inside the upright image and have positive dimensions.",
            Some(6) => "view-image requires Pillow for /usr/bin/python3.",
            _ => {
                "Cannot start view-image or create preview. Check bwrap, system Python and Pillow."
            }
        });
    }
    pixels.rewind()?;
    let mut data = Vec::new();
    pixels.take(LIMIT + 1).read_to_end(&mut data)?;
    let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else {
        return error("Decoder did not return an image.");
    };
    if data.len() > LIMIT as usize {
        return error("Preview exceeds 1 MiB. Use --crop or a smaller --max-edge.");
    }
    let label = output.stderr.into_text();
    let result = ToolResult::ok(id, label.trim())
        .with_content(vec![ToolContent::Image {
            mime_type: mime.to_owned(),
            data: STANDARD.encode(&data),
        }])
        .with_metadata(json!({
            "workdir":dir.workdir, "sandbox":sandbox.label(), "escalated":false,
            "exited":true, "exit_code":0, "session_id":null, "tty":false,
            "wall_time_seconds":start.elapsed().as_secs_f64(), "image_bytes":data.len(),
        }));
    Ok(serde_json::to_string(&result)?)
}
