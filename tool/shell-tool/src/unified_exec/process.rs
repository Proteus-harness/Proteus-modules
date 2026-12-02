//! PTY and closed-stdin pipe backends behind the same session lifetime contract.
use std::{
    io::{self, Read, Write},
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use proteus_contracts::domain::EXEC_SHELL;

use super::capture::PreparedCapture;
use super::pipe_lifetime::PipeLifetime;
use super::pty_lifetime::PtyLifetime;
use super::session::{
    ExecSession, ExecSessionOwner, ProcessControl, ensure_session_janitor, lock, register_session,
    sessions,
};
use crate::child_exit_wake::ChildExitWake;
#[cfg(unix)]
use crate::pipe_io::set_nonblocking;
use crate::sandbox::{EXEC_COMMAND_ENV, SandboxKind, bwrap_args};

pub(super) fn spawn_session(
    command: &str,
    tty: bool,
    workspace: &str,
    workdir: &str,
    sandbox: Option<SandboxKind>,
    owner: ExecSessionOwner,
    capture: Option<PreparedCapture>,
) -> Result<(i64, Arc<ExecSession>)> {
    ensure_session_janitor()?;
    let (program, args) = match sandbox.as_ref() {
        Some(sandbox @ SandboxKind::Bwrap(_)) => (
            sandbox.executable().display().to_string(),
            bwrap_args(command, workspace, workdir),
        ),
        None => (EXEC_SHELL.to_owned(), vec!["-lc".into(), command.into()]),
    };
    let mut sessions = lock(sessions());
    register_session(&mut sessions, || {
        let terminal = super::terminal::Admission::prepare(owner.clone(), tty, command)?;
        let session = spawn_process(
            tty,
            Launch {
                program,
                args,
                workdir: workdir.to_owned(),
                sandbox,
                owner,
                capture,
                terminal: terminal.record(),
            },
        )?;
        terminal.commit(&session);
        Ok(session)
    })
}

/// The bwrap parent-death signal follows the OS thread that creates it.
/// Keep that thread alive through wait/drain/reap, not just invocation yield.
struct Launch {
    program: String,
    args: Vec<String>,
    workdir: String,
    sandbox: Option<SandboxKind>,
    owner: ExecSessionOwner,
    capture: Option<PreparedCapture>,
    terminal: Arc<super::terminal::TerminalRecord>,
}

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
type Started = mpsc::SyncSender<Result<Arc<ExecSession>>>;

fn spawn_process(tty: bool, launch: Launch) -> Result<Arc<ExecSession>> {
    // Rendezvous: a success cannot sit queued after the receiver times out.
    let (ready, receiver) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("proteus-exec-session-owner".into())
        .spawn(move || {
            let result = if tty {
                run_pty(launch, &ready)
            } else {
                run_pipes(launch, &ready)
            };
            if let Err(error) = result {
                let _ = ready.send(Err(error));
            }
        })
        .context("failed to spawn exec session owner")?;
    receiver
        .recv_timeout(STARTUP_TIMEOUT)
        .context("exec session owner did not complete startup")?
}

fn publish_session(ready: &Started, session: &Arc<ExecSession>) {
    if ready.send(Ok(session.clone())).is_err() {
        // Startup timed out or its caller disappeared. A late child has no
        // accepted handle; the owner must still terminate, drain and reap it.
        session.kill();
    }
}

/// Retain cleanup even if initialization or a reader-thread spawn unwinds.
struct FinishOnDrop<F: Fn()>(F);
impl<F: Fn()> Drop for FinishOnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

struct PtyControl {
    writer: Mutex<Box<dyn Write + Send>>,
    lifetime: Arc<PtyLifetime>,
    // Keep the controlling terminal alive until the session is released.
    master: Mutex<Box<dyn MasterPty + Send>>,
}

impl ProcessControl for PtyControl {
    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let mut writer = lock(&self.writer);
        writer.write_all(bytes)?;
        writer.flush()
    }

    fn interrupt(&self) -> io::Result<()> {
        self.write(b"\x03")
    }

    fn kill(&self) {
        self.lifetime.kill();
    }

    fn resize(&self, columns: u16, rows: u16) -> io::Result<()> {
        lock(&self.master)
            .resize(PtySize {
                rows,
                cols: columns,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io::Error::other)
    }
}

fn run_pty(launch: Launch, ready: &Started) -> Result<()> {
    let Launch {
        program,
        args,
        workdir,
        sandbox,
        owner,
        mut capture,
        terminal,
    } = launch;
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| anyhow!("failed to open PTY: {error}"))?;
    // Acquire I/O before spawning so an acquisition failure cannot orphan a child.
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|error| anyhow!("failed to clone PTY reader: {error}"))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|error| anyhow!("failed to take PTY writer: {error}"))?;
    let mut builder = CommandBuilder::new(&program);
    builder.args(args);
    builder.cwd(&workdir);
    for (key, value) in EXEC_COMMAND_ENV {
        builder.env(key, value);
    }
    let child = pair
        .slave
        .spawn_command(builder)
        .map_err(|error| anyhow!("failed to spawn command in PTY: {error}"))?;
    if let Some(capture) = &mut capture {
        capture.process_started();
    }
    let exit_wake = ChildExitWake::new(child.process_id());
    let lifetime = Arc::new(PtyLifetime::new(child));
    let _finish = FinishOnDrop(|| lifetime.finish());
    let control = PtyControl {
        writer: Mutex::new(writer),
        lifetime: lifetime.clone(),
        master: Mutex::new(pair.master),
    };
    drop(pair.slave);
    let session = Arc::new(
        ExecSession::new(Box::new(control), true, sandbox, owner)
            .with_capture(capture)
            .with_terminal(terminal),
    );
    read_output(reader, session.clone());
    publish_session(ready, &session);
    let wait_session = session;
    loop {
        match lifetime.observe_exit() {
            Ok(Some(code)) => {
                wait_session.mark_exited(Some(code));
                break;
            }
            Err(_) => {
                wait_session.mark_exited(None);
                break;
            }
            Ok(None) => exit_wake.wait(),
        }
    }
    // WNOWAIT retains process identity through the existing output drain
    // budget. Cancellation/eviction can still stop actual live descendants.
    loop {
        let closed = lock(&wait_session.output).readers.is_closed();
        if closed || wait_session.drain_expired() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

struct PipeControl {
    lifetime: Arc<PipeLifetime>,
}

impl ProcessControl for PipeControl {
    fn write(&self, _bytes: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "session stdin is closed",
        ))
    }

    fn interrupt(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.lifetime.interrupt()
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "process interrupt is not supported by this process backend",
            ))
        }
    }

    fn kill(&self) {
        self.lifetime.kill();
    }
}

fn run_pipes(launch: Launch, ready: &Started) -> Result<()> {
    let Launch {
        program,
        args,
        workdir,
        sandbox,
        owner,
        mut capture,
        terminal,
    } = launch;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in EXEC_COMMAND_ENV {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .context("failed to spawn command with pipes")?;
    if let Some(capture) = &mut capture {
        capture.process_started();
    }
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let exit_wake = ChildExitWake::new(Some(child.id()));
    let lifetime = Arc::new(PipeLifetime::new(child));
    let _finish = FinishOnDrop(|| lifetime.finish());
    #[cfg(unix)]
    if let Err(error) = set_nonblocking(&stdout).and_then(|()| set_nonblocking(&stderr)) {
        return Err(error.into());
    }
    let control = PipeControl {
        lifetime: lifetime.clone(),
    };
    let session = Arc::new(
        ExecSession::new(Box::new(control), false, sandbox, owner)
            .with_capture(capture)
            .with_terminal(terminal),
    );
    read_pipe_output(stdout, session.clone());
    read_pipe_output(stderr, session.clone());
    publish_session(ready, &session);
    let wait_session = session;
    loop {
        match lifetime.observe_exit() {
            Ok(Some(status)) => {
                wait_session.mark_exited(Some(exit_code(status)));
                break;
            }
            Err(_) => {
                wait_session.mark_exited(None);
                break;
            }
            Ok(None) => {}
        }
        exit_wake.wait();
    }
    loop {
        let closed = lock(&wait_session.output).readers.is_closed();
        if closed || wait_session.drain_expired() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[cfg(unix)]
fn read_pipe_output(
    reader: impl Read + std::os::fd::AsRawFd + Send + 'static,
    session: Arc<ExecSession>,
) {
    let descriptor = reader.as_raw_fd();
    read_output_with_wait(reader, session, move || {
        if crate::pipe_io::wait_readable(descriptor).is_err() {
            // Preserve bounded polling if this platform rejects readiness;
            // the next read still owns and reports its actual I/O outcome.
            std::thread::sleep(Duration::from_millis(5));
        }
    });
}

#[cfg(not(unix))]
fn read_pipe_output(reader: impl Read + Send + 'static, session: Arc<ExecSession>) {
    read_output(reader, session);
}

fn read_output(reader: impl Read + Send + 'static, session: Arc<ExecSession>) {
    read_output_with_wait(reader, session, || {
        std::thread::sleep(Duration::from_millis(5))
    });
}

fn read_output_with_wait(
    mut reader: impl Read + Send + 'static,
    session: Arc<ExecSession>,
    on_would_block: impl FnMut() + Send + 'static,
) {
    std::thread::spawn(move || {
        let end = super::reader::drain_output(
            &mut reader,
            || session.drain_expired(),
            |chunk| session.push_output(chunk),
            on_would_block,
        );
        session.mark_reader_ended(end);
    });
}

pub(super) fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

#[cfg(test)]
#[path = "tests/process_owner.rs"]
mod tests;
