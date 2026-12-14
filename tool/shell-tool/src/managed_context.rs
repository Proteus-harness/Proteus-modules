//! Only a bound exec_command profile can opt in. Never derive mounts from tool
//! arguments, the requested workdir, or a directory named by the model.
use anyhow::{Context, Result, ensure};
use proteus_contracts::{domain::EXEC_SHELL, process_module::ToolModuleInvocationContext};
use std::{path::Path, process::Command};

pub(crate) struct ExecShell {
    pub(crate) binary: &'static str,
    pub(crate) context: Option<ManagedContext>,
}

impl ExecShell {
    pub(crate) const DEFAULT: Self = Self {
        binary: EXEC_SHELL,
        context: None,
    };

    pub(crate) fn resolve(
        enabled: bool,
        context: &ToolModuleInvocationContext,
        workspace: &str,
    ) -> Result<Self> {
        if !enabled {
            return Ok(Self::DEFAULT);
        }
        let mut shell = Self {
            binary: "/bin/bash",
            context: None,
        };
        if let Some(agent) = &context.attribution.agent {
            let id = agent.session_id.to_string();
            let dir = proteus_working_context::session_dir(&context.cwd, &id)
                .context("failed to prepare working context")?;
            shell.context = Some(ManagedContext::open(&dir, &id, Path::new(workspace))?);
        }
        Ok(shell)
    }
}

pub(crate) struct ManagedContext {
    session: String,
    archives: String,
    work: String,
    #[cfg(target_os = "linux")]
    mounts: [std::os::fd::OwnedFd; 2],
}

impl ManagedContext {
    #[cfg(target_os = "linux")]
    pub(crate) fn open(dir: &Path, id: &str, workspace: &Path) -> Result<Self> {
        use rustix::fs::{self, AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags};
        use std::os::fd::{AsFd, AsRawFd};

        let archives = dir.parent().context("missing project context directory")?;
        ensure!(
            dir.is_absolute()
                && dir.file_name().is_some_and(|s| s == id)
                && archives
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|s| s == "working-context")
                && !workspace.starts_with(archives),
            "invalid working context or workspace overlaps the session archive"
        );

        fn private_dir(
            parent: impl AsFd,
            path: &Path,
            flags: ResolveFlags,
        ) -> Result<std::os::fd::OwnedFd> {
            let fd = fs::openat2(
                parent,
                path,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS | flags,
            )?;
            let stat = fs::fstat(&fd)?;
            ensure!(
                fd.as_raw_fd() >= 3
                    && stat.st_uid == rustix::process::geteuid().as_raw()
                    && stat.st_mode & 0o077 == 0,
                "working context requires private directories"
            );
            Ok(fd)
        }

        let root = private_dir(CWD, archives, ResolveFlags::empty())?;
        let below = ResolveFlags::BENEATH | ResolveFlags::NO_XDEV;
        let session = private_dir(&root, Path::new(id), below)?;
        let work = private_dir(&session, Path::new("work"), below)?;
        match fs::statat(&work, "memory.json", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => ensure!(
                FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && stat.st_nlink == 1,
                "working memory must be a regular file with no additional hard links"
            ),
            Err(rustix::io::Errno::NOENT) => (),
            Err(error) => return Err(error.into()),
        }
        let session = dir.to_str().context("working context path is not UTF-8")?;
        Ok(Self {
            session: session.into(),
            archives: archives.to_str().unwrap().into(),
            work: format!("{session}/work"),
            mounts: [root, work],
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(_: &Path, _: &str, _: &Path) -> Result<Self> {
        anyhow::bail!("managed working context requires Linux")
    }

    pub(crate) fn add_mounts(&self, args: &mut Vec<String>) {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // Mount after tmpfs and the workspace. A workspace containing the
            // archive must not make the index, blocks or sibling sessions writable.
            args.extend([
                "--ro-bind-fd".into(),
                self.mounts[0].as_raw_fd().to_string(),
                self.archives.clone(),
                "--bind-fd".into(),
                self.mounts[1].as_raw_fd().to_string(),
                self.work.clone(),
            ]);
        }
    }

    pub(crate) fn configure(self, command: &mut Command, sandboxed: bool) {
        command
            .env("PROTEUS_CONTEXT", self.session)
            .env("PROTEUS_MEMORY", format!("{}/memory.json", self.work))
            .env("PROTEUS_ARCHIVES", self.archives);
        #[cfg(target_os = "linux")]
        if sandboxed {
            use std::os::{fd::AsRawFd, unix::process::CommandExt};
            // Transfer only these descriptors to bwrap, never to an unsandboxed
            // shell or another concurrent spawn. The closure owns both until exec.
            unsafe {
                command.pre_exec(move || {
                    for fd in &self.mounts {
                        if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
