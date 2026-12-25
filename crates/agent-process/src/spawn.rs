//! Starting a process, or taking one over, and its stderr.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::lines::LossyLines;
use crate::lock;
use crate::supervisor::Handover;

const STDERR_TAIL_LINES: usize = 40;
/// Longest stderr line kept in the tail.
const STDERR_TAIL_LINE_BYTES: usize = 8 * 1024;
/// Longest stderr line read; the rest of a longer one is discarded, so the
/// sink gets its first 64 KiB.
const STDERR_LINE_BYTES: usize = 64 * 1024;
/// After the process exits, how long stderr may still deliver its last lines.
const STDERR_LINGER: Duration = Duration::from_millis(500);

/// Gets every stderr line.
pub type StderrSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Names for the macOS marker that shell commands inherit as an open file,
/// for a CLI that runs its shell commands through a prefix it reads from the
/// environment.
#[derive(Debug, Clone, Copy)]
pub struct ShellMarkerEnv {
    /// The variable the CLI reads its shell prefix from. It must be unused.
    pub prefix_env: &'static str,
    /// The variable that carries the marker file's path.
    pub path_env: &'static str,
    /// Start of the marker file's name.
    pub file_prefix: &'static str,
}

/// What [`spawn`] needs besides the command.
pub struct SpawnConfig {
    /// The environment variable that marks the processes of this launch.
    pub scope_env: &'static str,
    /// Whether the command's environment was cleared: `Command` cannot be asked.
    pub env_cleared: bool,
    /// Used on macOS only.
    pub shell_marker: Option<ShellMarkerEnv>,
    /// Gets every stderr line.
    pub on_stderr: Option<StderrSink>,
}

/// Byte streams of a running process: a real subprocess, an adopted one, or
/// streams the caller opened.
pub struct Process {
    pub(crate) stdin: Box<dyn AsyncWrite + Unpin + Send>,
    pub(crate) stdout: Box<dyn AsyncRead + Unpin + Send>,
    /// Resolves with the exit code when the process has exited.
    pub(crate) exit: Pin<Box<dyn Future<Output = Option<i32>> + Send>>,
    /// Polled after `exit`: the last stderr lines.
    pub(crate) stderr_tail: Pin<Box<dyn Future<Output = String> + Send>>,
    /// Unix: process group of the process and everything it started. Windows:
    /// its pid, root of its process tree.
    pub(crate) pid: Option<i32>,
    /// Streams served by a task of this process: aborting it is what a signal
    /// is to a process.
    pub(crate) task: Option<tokio::task::AbortHandle>,
    #[cfg(unix)]
    pub(crate) marker: Option<crate::process_tree::SessionMarker>,
    /// Copies of the pipe ends (Windows: and a handle to the process), kept so
    /// the running process can be handed over.
    pub(crate) handover: Option<Handover>,
    /// Windows: a job holding the process and every process it starts; closing
    /// its last handle ends them.
    #[cfg(windows)]
    pub(crate) job: Option<std::os::windows::io::OwnedHandle>,
}

impl Process {
    /// Caller-owned streams, with no process of their own. `exit` resolves with
    /// the exit code once the far side is gone (`None` when unknown).
    pub fn from_streams<R, W, E>(stdout: R, stdin: W, exit: E) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        E: Future<Output = Option<i32>> + Send + 'static,
    {
        Self {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            exit: Box::pin(exit),
            stderr_tail: Box::pin(async { String::new() }),
            pid: None,
            task: None,
            #[cfg(unix)]
            marker: None,
            handover: None,
            #[cfg(windows)]
            job: None,
        }
    }

    /// The streams are served by `task`: aborting it is what a signal is to a process.
    pub fn with_task(mut self, task: tokio::task::AbortHandle) -> Self {
        self.task = Some(task);
        self
    }
}

/// Start `cmd` with piped stdio, in a process group (Windows: a job) of its own.
/// Needs a Tokio runtime.
pub fn spawn(cmd: tokio::process::Command, cfg: SpawnConfig) -> std::io::Result<Process> {
    spawn_with(cmd, cfg, None)
}

/// [`spawn`] with `cfg.scope_env` set to `nonce`, for a caller that has to repeat
/// the value elsewhere, such as in a CLI's own environment policy for its shell
/// commands. `nonce` must be new for each launch: every orphan carrying it is
/// ended with this process.
pub fn spawn_scoped(cmd: tokio::process::Command, cfg: SpawnConfig, nonce: &str) -> std::io::Result<Process> {
    spawn_with(cmd, cfg, Some(nonce))
}

fn spawn_with(mut cmd: tokio::process::Command, cfg: SpawnConfig, nonce: Option<&str>) -> std::io::Result<Process> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false); // close() / Drop end the whole process group instead
    // Own process group: tools the process starts (shells, background tasks)
    // join it, so close() and Drop can end them too.
    #[cfg(unix)]
    cmd.process_group(0);

    #[cfg(unix)]
    let marker = Some(crate::process_tree::SessionMarker::install(
        &mut cmd,
        cfg.scope_env,
        cfg.env_cleared,
        cfg.shell_marker.as_ref(),
        nonce,
    )?);
    // Windows ends the tree through a job object, which needs no marker.
    #[cfg(windows)]
    if let Some(nonce) = nonce {
        cmd.env(cfg.scope_env, nonce);
    }
    let mut child = cmd.spawn()?;
    let pid = child.id().and_then(|id| i32::try_from(id).ok());
    #[cfg(windows)]
    let job = child.raw_handle().and_then(crate::supervisor::job_for);
    let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(std::io::Error::other("subprocess pipes missing"));
    };
    #[cfg(unix)]
    let handover = {
        use std::os::fd::AsFd;
        Some([
            stdin.as_fd().try_clone_to_owned()?,
            stdout.as_fd().try_clone_to_owned()?,
            stderr.as_fd().try_clone_to_owned()?,
        ])
    };
    #[cfg(windows)]
    let (stdout, handover) = {
        use std::os::windows::io::AsHandle;
        let process = crate::win_handles::process_handle(&child)?;
        let stdout = stdout.into_owned_handle()?;
        let kept = [
            stdin.as_handle().try_clone_to_owned()?,
            stdout.try_clone()?,
            stderr.as_handle().try_clone_to_owned()?,
            process,
        ];
        (crate::win_pipe::PipeReader::new(stdout), Some(kept))
    };
    let stderr_tail = drain_tail(stderr, cfg.on_stderr);
    // Exit is the child's, not stderr's EOF: a tool it started can inherit
    // stderr and hold it open after it is gone.
    let exit = Box::pin(async move { child.wait().await.ok().and_then(|s| s.code()) });
    Ok(Process {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        exit,
        stderr_tail,
        pid,
        task: None,
        #[cfg(unix)]
        marker,
        handover,
        #[cfg(windows)]
        job,
    })
}

/// Take over a process another host detached: `unread` is what it had read
/// from stdout and not used, `pipes` its stdin, stdout and stderr ends. The
/// process must be a child of this one (the same process after `exec`).
#[cfg(unix)]
pub fn adopt(pid: i32, unread: Vec<u8>, pipes: Handover, on_stderr: Option<StderrSink>) -> std::io::Result<Process> {
    use tokio::io::AsyncReadExt;
    use tokio::net::unix::pipe;
    let kept = [pipes[0].try_clone()?, pipes[1].try_clone()?, pipes[2].try_clone()?];
    let [stdin, stdout, stderr] = pipes;
    let stdin = pipe::Sender::from_owned_fd(stdin)?;
    let stdout = std::io::Cursor::new(unread).chain(pipe::Receiver::from_owned_fd(stdout)?);
    let stderr = pipe::Receiver::from_owned_fd(stderr)?;
    let stderr_tail = drain_tail(stderr, on_stderr);
    // On a plain thread: a runtime waits for its blocking pool when it shuts
    // down, and this wait lasts as long as the process, across the next `exec`.
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("agent-process-wait".into()).spawn(move || {
        use nix::sys::wait::{WaitStatus, waitpid};
        let code = match waitpid(nix::unistd::Pid::from_raw(pid), None) {
            Ok(WaitStatus::Exited(_, code)) => Some(code),
            _ => None,
        };
        let _ = exit_tx.send(code);
    })?;
    Ok(Process {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        exit: Box::pin(async move { exit_rx.await.ok().flatten() }),
        stderr_tail,
        pid: Some(pid),
        task: None,
        marker: None,
        handover: Some(kept),
    })
}

/// [`adopt`] on Windows, over handles inherited or duplicated into this
/// process: stdin, stdout, stderr and the process, and the job to hold open.
#[cfg(windows)]
pub fn adopt(
    pid: i32,
    unread: Vec<u8>,
    pipes: Handover,
    job: Option<std::os::windows::io::OwnedHandle>,
    on_stderr: Option<StderrSink>,
) -> std::io::Result<Process> {
    use tokio::io::AsyncReadExt;
    let [stdin, stdout, stderr, process] = pipes;
    let kept = [stdin.try_clone()?, stdout.try_clone()?, stderr.try_clone()?, process.try_clone()?];
    let stdin = tokio::fs::File::from_std(std::fs::File::from(stdin));
    let stdout = std::io::Cursor::new(unread).chain(crate::win_pipe::PipeReader::new(stdout));
    let stderr = tokio::fs::File::from_std(std::fs::File::from(stderr));
    let stderr_tail = drain_tail(stderr, on_stderr);
    // On a plain thread, as on Unix: the wait lasts as long as the process.
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("agent-process-wait".into()).spawn(move || {
        let _ = exit_tx.send(crate::win_handles::wait_exit(&process));
    })?;
    Ok(Process {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        exit: Box::pin(async move { exit_rx.await.ok().flatten() }),
        stderr_tail,
        pid: Some(pid),
        task: None,
        job,
        handover: Some(kept),
    })
}

/// Drain stderr in a task; the future yields its last lines.
fn drain_tail(
    stderr: impl AsyncRead + Unpin + Send + 'static,
    on_stderr: Option<StderrSink>,
) -> Pin<Box<dyn Future<Output = String> + Send>> {
    let tail = Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
    let mut drain = tokio::spawn(drain_stderr(stderr, on_stderr, tail.clone()));
    Box::pin(async move {
        if tokio::time::timeout(STDERR_LINGER, &mut drain).await.is_err() {
            drain.abort();
        }
        Vec::from(std::mem::take(&mut *lock(&tail))).join("\n")
    })
}

/// Feed every stderr line to `on_stderr` and keep the last ones in `tail`.
/// A panicking callback is logged, not fatal: the drain must keep running.
async fn drain_stderr(
    stderr: impl AsyncRead + Unpin,
    on_stderr: Option<StderrSink>,
    tail: Arc<std::sync::Mutex<VecDeque<String>>>,
) {
    let mut lines = LossyLines::new(stderr, Some(STDERR_LINE_BYTES), true);
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(cb) = &on_stderr
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(&line))).is_err()
        {
            tracing::warn!("on_stderr callback panicked");
        }
        let mut line = line;
        if line.len() > STDERR_TAIL_LINE_BYTES {
            let mut end = STDERR_TAIL_LINE_BYTES;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push('…');
            line.shrink_to_fit();
        }
        let mut tail = lock(&tail);
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }
}
