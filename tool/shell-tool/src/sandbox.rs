//! Общая sandbox/workdir policy для one-shot и unified shell execution.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::managed_context::ExecShell;
use anyhow::{Result, anyhow};
use serde_json::Value;

use crate::child_exit_wake::ChildExitWake;

const SANDBOX_ENV: &str = "PROTEUS_SHELL_SANDBOX";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SandboxKind {
    Bwrap(PathBuf),
}

impl SandboxKind {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Bwrap(_) => "bwrap",
        }
    }

    pub(crate) fn executable(&self) -> &Path {
        match self {
            Self::Bwrap(path) => path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SandboxAvailability {
    Available(PathBuf),
    Disabled,
    Missing,
    Unavailable(String),
}

/// Process-level sandbox policy. Detection is kept separate from selection so
/// both shell frontends can regression-test fail-closed behavior without
/// mutating process environment variables in parallel tests.
#[derive(Clone, Debug)]
pub(crate) struct SandboxPolicy {
    availability: SandboxAvailability,
}

impl SandboxPolicy {
    /// Used when the caller has already selected explicit unsandboxed
    /// execution. This avoids probing `bwrap` for a path that will not use it.
    pub(crate) fn not_required() -> Self {
        Self {
            availability: SandboxAvailability::Disabled,
        }
    }

    pub(crate) fn detect(workspace: &str) -> Self {
        let availability = if std::env::var(SANDBOX_ENV).is_ok_and(|value| value == "0") {
            SandboxAvailability::Disabled
        } else {
            match trusted_executable_in_path("bwrap", workspace) {
                Some(executable) => match probe_bwrap(&executable, workspace) {
                    Ok(()) => SandboxAvailability::Available(executable),
                    Err(error) => SandboxAvailability::Unavailable(error.to_string()),
                },
                None => SandboxAvailability::Missing,
            }
        };
        Self { availability }
    }

    pub(crate) fn select(
        &self,
        escalated: bool,
        uses_unsandboxed_backend: bool,
    ) -> Result<Option<SandboxKind>> {
        if escalated {
            return Ok(None);
        }
        if uses_unsandboxed_backend {
            return Err(anyhow!(
                "external terminal execution is unsandboxed and requires \
                 with_escalated_permissions=true"
            ));
        }
        match &self.availability {
            SandboxAvailability::Available(executable) => {
                Ok(Some(SandboxKind::Bwrap(executable.clone())))
            }
            SandboxAvailability::Disabled => Err(anyhow!(
                "sandboxed shell execution is disabled by {SANDBOX_ENV}=0; retry with \
                 with_escalated_permissions=true to request an unsandboxed run"
            )),
            SandboxAvailability::Missing => Err(anyhow!(
                "sandboxed shell execution requires executable 'bwrap' in PATH; retry with \
                 with_escalated_permissions=true to request an unsandboxed run"
            )),
            SandboxAvailability::Unavailable(reason) => Err(anyhow!(
                "sandboxed shell execution found 'bwrap', but it cannot establish the required \
                 isolation ({reason}); retry with with_escalated_permissions=true to request an unsandboxed run"
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn unavailable_for_test() -> Self {
        Self {
            availability: SandboxAvailability::Missing,
        }
    }

    #[cfg(test)]
    pub(crate) fn disabled_for_test() -> Self {
        Self {
            availability: SandboxAvailability::Disabled,
        }
    }

    #[cfg(test)]
    pub(crate) fn unusable_for_test() -> Self {
        Self {
            availability: SandboxAvailability::Unavailable("test probe failure".to_owned()),
        }
    }
}

/// A `bwrap` binary is available only when it can create the same namespace
/// and mount layout used for an actual non-escalated command. Presence in PATH
/// alone is insufficient on hosts that disable unprivileged namespaces.
fn probe_bwrap(executable: &Path, workspace: &str) -> Result<()> {
    // A login shell also tests /etc/profile and ~/.profile, which can do
    // unrelated work, fail without networking, or outlive the probe budget.
    let mut child = Command::new(executable)
        .args(bwrap_shell_args(
            "true",
            workspace,
            workspace,
            "-c",
            &ExecShell::DEFAULT,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| anyhow!("failed to start sandbox probe: {error}"))?;

    let deadline = Instant::now() + Duration::from_secs(1);
    let exit_wake = ChildExitWake::new(Some(child.id()));
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let stderr = probe_stderr(&mut child);
                return Err(anyhow!("sandbox probe {status}{stderr}"));
            }
            Ok(None) if Instant::now() < deadline => {
                exit_wake.wait_for(deadline.saturating_duration_since(Instant::now()));
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                let stderr = probe_stderr(&mut child);
                return Err(match result {
                    Err(error) => anyhow!("waiting for sandbox probe failed: {error}{stderr}"),
                    _ => anyhow!("sandbox probe timed out after 1 s{stderr}"),
                });
            }
        }
    }
}

fn probe_stderr(child: &mut Child) -> String {
    #[cfg(unix)]
    if let Some(mut pipe) = child.stderr.take()
        && crate::pipe_io::set_nonblocking(&pipe).is_ok()
    {
        // A descendant may still hold the write end. Read only bytes ready
        // now, and never make diagnostics bigger than the fixed buffer.
        let mut bytes = [0; 512];
        if let Ok(count) = pipe.read(&mut bytes) {
            let text = String::from_utf8_lossy(&bytes[..count]);
            let detail: String = text
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            if !detail.trim().is_empty() {
                return format!(": {}", detail.trim());
            }
        }
    }
    #[cfg(not(unix))]
    let _ = child;
    String::new()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    path.is_file()
        && path
            .metadata()
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn trusted_executable_in_path(name: &str, workspace: &str) -> Option<PathBuf> {
    let canonical_workspace = Path::new(workspace).canonicalize().ok()?;
    std::env::var_os("PATH").and_then(|path| {
        trusted_executable_in_directories(name, &canonical_workspace, std::env::split_paths(&path))
    })
}

fn trusted_executable_in_directories(
    name: &str,
    canonical_workspace: &Path,
    directories: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    directories.into_iter().find_map(|directory| {
        let candidate = directory.join(name);
        if !is_executable(&candidate) {
            return None;
        }
        let canonical_candidate = candidate.canonicalize().ok()?;
        (!canonical_candidate.starts_with(canonical_workspace)).then_some(canonical_candidate)
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedWorkdir {
    pub(crate) workspace: String,
    pub(crate) workdir: String,
}

/// Резолвит `workdir` и проверяет его по canonical paths, чтобы `..` и symlink
/// не позволяли неэскалированному вызову выйти из workspace.
pub(crate) fn resolve_workdir(
    cwd: &str,
    workdir: Option<&Value>,
    escalated: bool,
) -> Result<ResolvedWorkdir> {
    let requested = match workdir {
        None => Path::new(cwd).to_path_buf(),
        Some(value) => {
            let workdir = value
                .as_str()
                .ok_or_else(|| anyhow!("'workdir' must be a string"))?;
            if workdir.trim().is_empty() {
                Path::new(cwd).to_path_buf()
            } else {
                let path = Path::new(workdir);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    Path::new(cwd).join(path)
                }
            }
        }
    };
    if !requested.is_dir() {
        return Err(anyhow!(
            "workdir {requested:?} does not exist or is not a directory (workspace: {cwd:?})."
        ));
    }

    let canonical_workspace = Path::new(cwd)
        .canonicalize()
        .map_err(|error| anyhow!("failed to resolve shell workspace {cwd}: {error}"))?;
    let canonical_workdir = requested.canonicalize().map_err(|error| {
        anyhow!(
            "failed to resolve shell workdir {}: {error}",
            requested.display()
        )
    })?;
    if !escalated && !canonical_workdir.starts_with(&canonical_workspace) {
        return Err(anyhow!(
            "workdir {requested:?} resolves outside the workspace {canonical_workspace:?}. \
             The command did not run. This error does not request approval. \
             Omit workdir to use the workspace root. If this external directory is required, \
             retry with with_escalated_permissions=true (boolean) and a short justification \
             in the same call, even after a turn grant."
        ));
    }
    Ok(ResolvedWorkdir {
        workspace: canonical_workspace.display().to_string(),
        workdir: canonical_workdir.display().to_string(),
    })
}

/// Env запускаемых команд: нейтрализует интерактивность (pagers), цвет и
/// локаль. Копия `UNIFIED_EXEC_ENV` из upstream Codex; брендовый маркер
/// `CODEX_CI` заменён на `PROTEUS_CI`.
pub(crate) const EXEC_COMMAND_ENV: [(&str, &str); 10] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("PROTEUS_CI", "1"),
];

/// Обычный профиль bwrap: read-only корень, единственный rw-bind workspace, без сети,
/// с отдельным PID namespace и свежими /dev,/proc,/tmp. Внешний workdir сюда
/// попасть не может: policy отклоняет его до spawn.
pub(crate) fn bwrap_args(command: &str, workspace: &str, workdir: &str) -> Vec<String> {
    bwrap_shell_args(command, workspace, workdir, "-lc", &ExecShell::DEFAULT)
}

pub(crate) fn bwrap_shell_args(
    command: &str,
    workspace: &str,
    workdir: &str,
    shell_flag: &str,
    shell: &ExecShell,
) -> Vec<String> {
    let mut args = vec![
        "--die-with-parent".to_owned(),
        "--unshare-net".to_owned(),
        "--unshare-pid".to_owned(),
        "--ro-bind".to_owned(),
        "/".to_owned(),
        "/".to_owned(),
        "--dev".to_owned(),
        "/dev".to_owned(),
        "--proc".to_owned(),
        "/proc".to_owned(),
        "--tmpfs".to_owned(),
        "/tmp".to_owned(),
        "--bind".to_owned(),
        workspace.to_owned(),
        workspace.to_owned(),
    ];
    if let Some(context) = &shell.context {
        context.add_mounts(&mut args);
    }
    args.extend([
        "--chdir".to_owned(),
        workdir.to_owned(),
        shell.binary.to_owned(),
        shell_flag.to_owned(),
        command.to_owned(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_terminal_requires_escalation() {
        let error = SandboxPolicy::unusable_for_test()
            .select(false, true)
            .expect_err("external terminal must reject non-escalated execution");
        assert!(error.to_string().contains("external terminal"));
        assert_eq!(
            SandboxPolicy::unusable_for_test()
                .select(true, true)
                .expect("escalated external terminal"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn bwrap_probe_rejects_an_executable_that_cannot_create_a_sandbox() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("bwrap");
        fs::write(&executable, "#!/bin/sh\nfor arg do\n  [ \"$arg\" = -c ] && found=yes\ndone\n[ \"$found\" = yes ] || exit 2\nprintf 'bwrap: namespace refused\\n' >&2\nexit 1\n").expect("shim");
        let mut permissions = fs::metadata(&executable).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).expect("permissions");

        let failure = probe_bwrap(
            &executable,
            directory.path().to_str().expect("workspace path"),
        )
        .expect_err("namespace setup must fail");
        let policy = SandboxPolicy {
            availability: SandboxAvailability::Unavailable(failure.to_string()),
        };

        let error = policy
            .select(false, false)
            .expect_err("unusable bwrap must fail closed");
        assert!(
            error
                .to_string()
                .contains("cannot establish the required isolation"),
            "{error}"
        );
        assert!(
            error.to_string().contains("bwrap: namespace refused"),
            "{error}"
        );
        assert_eq!(
            SandboxPolicy::unusable_for_test()
                .select(true, false)
                .expect("escalated run bypasses sandbox"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn bwrap_probe_is_bounded_when_the_executable_hangs() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("bwrap");
        fs::write(&executable, "#!/bin/sh\nexec sleep 5\n").expect("shim");
        let mut permissions = fs::metadata(&executable).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).expect("permissions");

        let started = Instant::now();
        let error = probe_bwrap(
            &executable,
            directory.path().to_str().expect("workspace path"),
        )
        .expect_err("hanging probe must fail");
        assert!(error.to_string().contains("timed out after 1 s"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bwrap probe was not bounded: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn external_workdir_requires_escalation() {
        let workspace = tempfile::tempdir().expect("workspace");
        let external = tempfile::tempdir().expect("external");
        let requested = Value::String(external.path().display().to_string());

        let error = resolve_workdir(
            &workspace.path().display().to_string(),
            Some(&requested),
            false,
        )
        .expect_err("external workdir must fail without escalation");
        assert!(error.to_string().contains("outside the workspace"));

        let resolved = resolve_workdir(
            &workspace.path().display().to_string(),
            Some(&requested),
            true,
        )
        .expect("escalated external workdir");
        assert_eq!(resolved.workdir, external.path().display().to_string());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_requires_escalation() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("workspace");
        let external = tempfile::tempdir().expect("external");
        let link = workspace.path().join("outside");
        symlink(external.path(), &link).expect("symlink");
        let requested = Value::String(link.display().to_string());

        let error = resolve_workdir(
            &workspace.path().display().to_string(),
            Some(&requested),
            false,
        )
        .expect_err("symlink escape must fail without escalation");
        assert!(error.to_string().contains("outside the workspace"));
    }

    #[cfg(unix)]
    #[test]
    fn bwrap_candidate_inside_workspace_is_not_trusted() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let workspace = tempfile::tempdir().expect("workspace");
        let candidate = workspace.path().join("bwrap");
        fs::write(&candidate, "#!/bin/sh\nexit 0\n").expect("shim");
        let mut permissions = fs::metadata(&candidate).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&candidate, permissions).expect("permissions");

        assert_eq!(
            trusted_executable_in_directories(
                "bwrap",
                workspace.path(),
                [workspace.path().to_path_buf()]
            ),
            None
        );
    }
}
