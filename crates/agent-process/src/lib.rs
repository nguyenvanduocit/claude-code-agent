//! Process ownership for SDKs that drive a CLI over JSON lines, or a program of
//! their own over binary frames: spawn it, read and write its stdio, end its
//! whole process tree, and hand it to another process across an `exec`.
//!
//! [`spawn`] (or [`adopt`], or [`Process::from_streams`]) gives a [`Process`];
//! [`Process::start`] splits it into a [`Supervisor`], a [`LineWriter`] and a
//! [`LineReader`].
#![deny(unsafe_code)]
#![warn(missing_docs)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod lines;
#[cfg(unix)]
mod process_tree;
mod spawn;
mod supervisor;
#[cfg(windows)]
mod win_handles;
#[cfg(windows)]
mod win_pipe;

pub use lines::{LineReader, LineWriter, Next, SendError, WeakLineWriter};
pub use spawn::{Process, ShellMarkerEnv, SpawnConfig, StderrSink, adopt, spawn, spawn_scoped};
pub use supervisor::{Handover, OutputEnded, Supervisor};

/// Lifecycle of a process's transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    /// The transport is running.
    Running,
    /// Shutdown has been requested.
    Closing,
    /// The process exited or its streams' owner ended.
    Exited {
        /// Exit code if available. A signal on Unix has no numeric exit code here.
        code: Option<i32>,
    },
}

/// How a process ended.
#[derive(Debug, Clone)]
pub struct ExitInfo {
    /// Exit code if available.
    pub code: Option<i32>,
    /// The last lines of stderr.
    pub stderr: String,
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
