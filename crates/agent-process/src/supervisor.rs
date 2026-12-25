//! Owning a running process: exit watch, process tree, close, hand-over and drop.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{mpsc, oneshot, watch};

use crate::lines::{LineReader, LineWriter, Outbound};
use crate::{ExitInfo, Process, ProcessState, lock};

/// How long tool process groups get between SIGTERM and SIGKILL.
#[cfg(unix)]
const GROUP_GRACE: Duration = Duration::from_secs(2);

/// What a running process is handed over with: its stdin, stdout and stderr.
#[cfg(unix)]
pub type Handover = [std::os::fd::OwnedFd; 3];
/// What a running process is handed over with: its stdin, stdout, stderr and
/// a handle to the process.
#[cfg(windows)]
pub type Handover = [std::os::windows::io::OwnedHandle; 4];

/// The process's output had ended, so there is nothing left to hand over.
#[derive(Debug, thiserror::Error)]
#[error("the process's output ended")]
pub struct OutputEnded;

/// Owns a running process. Dropping it ends the process and what it started.
pub struct Supervisor {
    pid: Option<i32>,
    task: Option<tokio::task::AbortHandle>,
    state: watch::Sender<ProcessState>,
    exit: watch::Receiver<Option<ExitInfo>>,
    /// Set once nothing may be signalled any more: ended, or handed over.
    disarmed: AtomicBool,
    #[cfg(unix)]
    marker: Mutex<Option<crate::process_tree::SessionMarker>>,
    handover: Mutex<Option<Handover>>,
    #[cfg(windows)]
    job: Mutex<Option<std::os::windows::io::OwnedHandle>>,
    /// Tells the reader to stop; dropping it stops the reader too.
    stop_read: watch::Sender<bool>,
    unread: Mutex<Option<oneshot::Receiver<Vec<u8>>>>,
    writer_done: watch::Receiver<bool>,
    close_grace: Duration,
    tasks: [tokio::task::AbortHandle; 2],
}

impl Process {
    /// Start the writer and watchdog tasks. `max_line` bounds one stdout line;
    /// `close_grace` is how long [`Supervisor::close`] waits after closing
    /// stdin and after each signal. Needs a Tokio runtime.
    pub fn start(self, max_line: Option<usize>, close_grace: Duration) -> (Supervisor, LineWriter, LineReader) {
        let Process {
            stdin,
            stdout,
            exit: exit_fut,
            stderr_tail,
            pid,
            task,
            #[cfg(unix)]
            marker,
            handover,
            #[cfg(windows)]
            job,
        } = self;
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Outbound>(256);
        let (state, _) = watch::channel(ProcessState::Running);
        let (exit_tx, exit_rx) = watch::channel(None);
        let (stop_read, stop_rx) = watch::channel(false);
        let (unread_tx, unread_rx) = oneshot::channel();
        let (writer_done_tx, writer_done) = watch::channel(false);

        let writer = tokio::spawn(async move {
            let mut w = BufWriter::new(stdin);
            while let Some(Outbound { bytes, _budget }) = stdin_rx.recv().await {
                if w.write_all(&bytes).await.is_err()
                    || w.write_all(b"\n").await.is_err()
                    || w.flush().await.is_err()
                {
                    break;
                }
            }
            let _ = w.shutdown().await;
            let _ = writer_done_tx.send(true);
        });

        let state2 = state.clone();
        let watchdog = tokio::spawn(async move {
            let code = exit_fut.await;
            state2.send_replace(ProcessState::Exited { code });
            let stderr = stderr_tail.await;
            let _ = exit_tx.send(Some(ExitInfo { code, stderr }));
        });

        let reader = LineReader::new(stdout, max_line, exit_rx.clone(), stop_rx, unread_tx);
        let supervisor = Supervisor {
            pid,
            task,
            state,
            exit: exit_rx,
            disarmed: AtomicBool::new(false),
            #[cfg(unix)]
            marker: Mutex::new(marker),
            handover: Mutex::new(handover),
            #[cfg(windows)]
            job: Mutex::new(job),
            stop_read,
            unread: Mutex::new(Some(unread_rx)),
            writer_done,
            close_grace,
            tasks: [writer.abort_handle(), watchdog.abort_handle()],
        };
        (supervisor, LineWriter::new(stdin_tx), reader)
    }
}

impl Supervisor {
    /// The process id; `None` for caller-owned streams.
    pub fn pid(&self) -> Option<i32> {
        self.pid
    }

    /// The transport's state now.
    pub fn state(&self) -> ProcessState {
        *self.state.borrow()
    }

    /// Follow the transport's state.
    pub fn watch_state(&self) -> watch::Receiver<ProcessState> {
        self.state.subscribe()
    }

    /// How the process ended, waiting at most `timeout` for it.
    pub async fn wait_exit(&self, timeout: Duration) -> Option<ExitInfo> {
        let mut rx = self.exit.clone();
        let waited = tokio::time::timeout(timeout, async {
            rx.wait_for(Option::is_some).await.ok().and_then(|info| info.clone())
        })
        .await;
        waited.ok().flatten()
    }

    /// End the process and everything it started: close stdin, wait, then
    /// signal. `None` when it could not be ended in time.
    pub async fn close(&self, stdin: &LineWriter) -> Option<ExitInfo> {
        mark_closing(&self.state);
        #[cfg(unix)]
        let pgid = self.pid;
        // Before stdin closes: once the process exits, its tools lose the
        // parent link that finds them. Not for one already reaped: its pid may
        // belong to another process by now.
        #[cfg(unix)]
        let mut groups = if matches!(*self.state.borrow(), ProcessState::Exited { .. }) {
            vec![]
        } else {
            blocking(move || tool_groups(pgid)).await
        };
        // A kept copy of the stdin pipe would keep the process from seeing EOF.
        lock(&self.handover).take();
        stdin.close();
        let mut exit = self.wait_exit(self.close_grace).await;
        #[cfg(unix)]
        for signal in [nix::sys::signal::Signal::SIGTERM, nix::sys::signal::Signal::SIGKILL] {
            if exit.is_some() {
                break;
            }
            for group in blocking(move || tool_groups(pgid)).await {
                if !groups.contains(&group) {
                    groups.push(group);
                }
            }
            self.signal_group(signal);
            exit = self.wait_exit(self.close_grace).await;
        }
        // The process's own group holds the children it left running (MCP
        // servers, background tasks).
        #[cfg(unix)]
        {
            groups.extend(pgid);
            let marker = lock(&self.marker).take();
            blocking(move || end_groups(&groups, marker.as_ref())).await;
        }
        // The job holds the process, if still running, and what it left running.
        #[cfg(windows)]
        {
            let job = lock(&self.job).take();
            if job.is_none() && exit.is_none() {
                let pid = self.pid;
                blocking(move || kill_tree(pid)).await;
                if let Some(task) = &self.task {
                    task.abort();
                }
            }
            drop(job);
            if exit.is_none() {
                exit = self.wait_exit(self.close_grace).await;
            }
        }
        self.disarmed.store(true, Ordering::Release);
        exit
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) {
        if let Some(pgid) = self.pid {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), signal);
        } else if let Some(task) = &self.task {
            task.abort();
        }
    }

    /// The pipe ends to hand over; `None` for caller-owned streams, and once taken.
    pub fn take_handover(&self) -> Option<Handover> {
        lock(&self.handover).take()
    }

    /// The job to hand over with them; the adopter must hold it open.
    #[cfg(windows)]
    pub fn take_job(&self) -> Option<std::os::windows::io::OwnedHandle> {
        lock(&self.job).take()
    }

    /// Stop driving the process without ending it: drains the writer, stops
    /// the reader and disarms every signal path. Returns the stdout bytes read
    /// and not yet used. `grace` bounds each wait.
    pub async fn detach(&self, stdin: &LineWriter, grace: Duration) -> Result<Vec<u8>, OutputEnded> {
        // The writer drains what is queued and stops; the kept copy of stdin
        // keeps the pipe open for the adopter.
        stdin.close();
        let mut writer_done = self.writer_done.clone();
        let _ = tokio::time::timeout(grace, writer_done.wait_for(|d| *d)).await;
        let unread = lock(&self.unread).take();
        let _ = self.stop_read.send(true);
        let unread = match unread {
            Some(rx) => tokio::time::timeout(grace, rx).await.ok().and_then(|r| r.ok()),
            None => None,
        };
        // No answer: the reader is gone, so stdout ended, and so did the process.
        let unread = unread.ok_or(OutputEnded)?;
        // Nothing may signal the process now: not `Drop`, not the watchdog's child handle.
        self.disarmed.store(true, Ordering::Release);
        #[cfg(unix)]
        lock(&self.marker).take();
        for task in &self.tasks {
            task.abort();
        }
        mark_closing(&self.state);
        Ok(unread)
    }
}

impl Drop for Supervisor {
    /// Ends the process and what it started, as `close()` does: SIGTERM now to
    /// its group and its tools' groups, then from a cleanup thread SIGKILL to
    /// whatever is left after the grace periods. The thread needs no Tokio
    /// runtime. The group is signalled even when the process already died, for
    /// the children it left (MCP servers). Reading the process table blocks
    /// this thread: the process must not get SIGTERM before its tools are
    /// found, and a host exiting right after the drop would end a thread doing
    /// it. Windows: the job (a field) ends what is in it when dropped.
    fn drop(&mut self) {
        mark_closing(&self.state);
        #[cfg(unix)]
        if let Some(pgid) = self.pid
            && !self.disarmed.load(Ordering::Acquire)
        {
            use nix::sys::signal::{Signal, killpg};
            let group = nix::unistd::Pid::from_raw(pgid);
            let running = !matches!(*self.state.borrow(), ProcessState::Exited { .. });
            // Read before signalling: a dead process's tools lose their parent
            // link. One table serves the tools and the orphans.
            let marker = lock(&self.marker).take();
            let table = crate::process_tree::snapshot();
            let host = nix::unistd::getpgrp().as_raw();
            let mut groups =
                if running { crate::process_tree::descendant_groups(&table, pgid, host) } else { vec![] };
            groups.push(pgid);
            for &g in &groups {
                let _ = killpg(nix::unistd::Pid::from_raw(g), Signal::SIGTERM);
            }
            if let Some(marker) = &marker {
                marker.signal_orphans_in(&table, Signal::SIGTERM);
            }
            let exit = self.exit.clone();
            let grace = self.close_grace;
            let cleanup = move || {
                if running {
                    let deadline = std::time::Instant::now() + grace;
                    while exit.borrow().is_none()
                        && killpg(group, None).is_ok()
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                end_groups(&groups, marker.as_ref());
            };
            if let Err(e) = std::thread::Builder::new().name("agent-process-cleanup".into()).spawn(cleanup) {
                tracing::warn!(error = %e, "could not start the process cleanup thread");
            }
        }
        // Windows: dropping the job (a field) ends what is in it.
        #[cfg(windows)]
        if lock(&self.job).is_none()
            && !self.disarmed.load(Ordering::Acquire)
            && !matches!(*self.state.borrow(), ProcessState::Exited { .. })
        {
            let pid = self.pid;
            if let Err(e) = std::thread::Builder::new().name("agent-process-cleanup".into()).spawn(move || kill_tree(pid)) {
                tracing::warn!(error = %e, "could not start the process cleanup thread");
            }
        }
    }
}

fn mark_closing(state: &watch::Sender<ProcessState>) {
    state.send_if_modified(|current| {
        if *current != ProcessState::Running {
            return false;
        }
        *current = ProcessState::Closing;
        true
    });
}

/// Run blocking `work` off the async threads.
async fn blocking<T: Default + Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.unwrap_or_default()
}

/// Process groups of the hooks and tools the process `pgid` leads is running.
/// Blocking: reads the process table.
#[cfg(unix)]
fn tool_groups(pgid: Option<i32>) -> Vec<i32> {
    let Some(root) = pgid else { return vec![] };
    let host = nix::unistd::getpgrp().as_raw();
    crate::process_tree::descendant_groups(&crate::process_tree::snapshot(), root, host)
}

/// SIGTERM every group, then SIGKILL the ones still there after
/// `GROUP_GRACE`. Blocking. A group id is not reused while any process
/// is in the group, so signalling a remembered id reaches either that
/// group or, once it is empty, nobody (barring a pid wrap-around to that
/// exact id within the grace period).
#[cfg(unix)]
fn end_groups(groups: &[i32], marker: Option<&crate::process_tree::SessionMarker>) {
    use nix::sys::signal::{Signal, killpg};
    let pid = nix::unistd::Pid::from_raw;
    for &group in groups {
        let _ = killpg(pid(group), Signal::SIGTERM);
    }
    let still_there = |groups: &[i32]| -> Vec<i32> {
        groups.iter().copied().filter(|&g| killpg(pid(g), None).is_ok()).collect()
    };
    let mut orphan = marker.is_some_and(|m| m.signal_orphans(Signal::SIGTERM));
    let deadline = std::time::Instant::now() + GROUP_GRACE;
    let mut left = still_there(groups);
    let mut polls = 0u32;
    while (orphan || !left.is_empty()) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        left = still_there(&left);
        polls += 1;
        // Finding orphans reads the whole process table: less often than
        // the (cheap) group checks.
        if orphan && polls.is_multiple_of(5) {
            orphan = marker.is_some_and(|m| m.signal_orphans(Signal::SIGTERM));
        }
    }
    for group in left {
        let _ = killpg(pid(group), Signal::SIGKILL);
    }
    if let Some(marker) = marker {
        marker.signal_orphans(Signal::SIGKILL);
    }
}

/// A job holding `process` that ends what is in it when dropped; `None`
/// if Windows refuses (the process then ends with `kill_tree`).
#[cfg(windows)]
pub(crate) fn job_for(process: std::os::windows::io::RawHandle) -> Option<std::os::windows::io::OwnedHandle> {
    let mut limits = win32job::ExtendedLimitInfo::new();
    limits.limit_kill_on_job_close();
    let job = win32job::Job::create_with_limit_info(&limits)
        .inspect_err(|e| tracing::warn!(error = %e, "could not create a job for the process"))
        .ok()?;
    job.assign_process(process as isize)
        .inspect_err(|e| tracing::warn!(error = %e, "could not put the process in a job"))
        .ok()?;
    Some(crate::win_handles::own_job(job))
}

/// End the process and every process it started that is still its descendant
/// (Windows has no process groups). Blocking.
#[cfg(not(unix))]
fn kill_tree(pid: Option<i32>) {
    if let Some(pid) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}
