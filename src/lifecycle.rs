//! Observe a session, the OS processes beneath it, and task progress reported by Claude.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use serde_json::Value;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio_stream::Stream;

use crate::Session;
use crate::protocol::{InboundMessage, SystemMessage};

/// OS-reported scheduling state for a sampled process.
pub use sysinfo::ProcessStatus;

/// Lifecycle of the CLI transport, including replay sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// The transport is running.
    Running,
    /// Shutdown has been requested.
    Closing,
    /// The CLI exited or the replay ended.
    Exited {
        /// Exit code if available. A signal on Unix has no numeric exit code here.
        code: Option<i32>,
    },
}

/// One observed descendant. PID and start time together identify a sampled process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildProcess {
    /// OS process ID.
    pub pid: u32,
    /// Direct parent at the time of observation.
    pub parent_pid: u32,
    /// Start time, in seconds since the Unix epoch.
    pub start_time: u64,
    /// OS scheduling state at the time of this observation.
    pub status: ProcessStatus,
    /// Process name as reported by the OS.
    pub name: String,
}

/// Change between samples of the CLI's descendant tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildProcessEvent {
    /// Present on the first sample or newly visible.
    Observed(ChildProcess),
    /// The same descendant changed scheduling state between samples.
    StatusChanged {
        /// Status in the previous sample.
        previous: ProcessStatus,
        /// Current observation.
        process: ChildProcess,
    },
    /// Absent from a later sample, including after exit or reparenting.
    NoLongerObserved(ChildProcess),
}

/// Kind of a task frame emitted by the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStage {
    /// The task started or resumed.
    Started,
    /// A progress update, often with usage or the last tool name.
    Progress,
    /// Task properties changed. See `details["patch"]`.
    Updated,
    /// A terminal notification. See `status` for completed, failed or stopped.
    Notification,
}

/// Task or subagent event from the stdio protocol.
#[derive(Debug, Clone)]
pub struct TaskEvent {
    /// Kind of update.
    pub stage: TaskStage,
    /// CLI session that sent this frame.
    pub session_id: String,
    /// Claude task ID, usable with Session::stop_task and Session::task_output.
    pub task_id: String,
    /// One execution of the task. A resume can have a new run ID.
    pub run_id: Option<String>,
    /// Parent task, when present on this frame.
    pub parent_task_id: Option<String>,
    /// Tool invocation that launched the task, when provided.
    pub tool_use_id: Option<String>,
    /// Status on a notification or update patch.
    pub status: Option<String>,
    /// Remaining wire fields, including summaries, usage and update patches.
    pub details: HashMap<String, Value>,
}

impl TaskEvent {
    /// Decode a task frame. Other system frames are skipped.
    pub fn from_system(frame: &SystemMessage) -> Option<Self> {
        let stage = match frame.subtype.as_str() {
            "task_started" => TaskStage::Started,
            "task_progress" => TaskStage::Progress,
            "task_updated" => TaskStage::Updated,
            "task_notification" => TaskStage::Notification,
            _ => return None,
        };
        let field = |key: &str| frame.extra.get(key)?.as_str().map(str::to_owned);
        let status = match stage {
            TaskStage::Updated => frame
                .extra
                .get("patch")
                .and_then(|v| v["status"].as_str())
                .map(str::to_owned),
            _ => field("status"),
        };
        Some(Self {
            stage,
            status,
            session_id: frame.session_id.clone(),
            task_id: field("task_id")?,
            run_id: field("run_id"),
            parent_task_id: field("parent_task_id"),
            tool_use_id: field("tool_use_id"),
            details: frame.extra.clone(),
        })
    }
}

pub(crate) type Tree = BTreeMap<(u32, u64), ChildProcess>;

pub(crate) fn descendants(system: &System, root: Pid) -> Option<Tree> {
    system.process(root)?;
    let mut by_parent = HashMap::<_, Vec<_>>::new();
    for process in system.processes().values() {
        if let Some(parent) = process.parent() {
            by_parent.entry(parent).or_default().push(process);
        }
    }
    let mut frontier = vec![root];
    let mut seen = HashSet::from([root]);
    let mut result = Tree::new();
    while let Some(parent) = frontier.pop() {
        for process in by_parent.remove(&parent).unwrap_or_default() {
            let id = process.pid();
            if seen.insert(id) {
                frontier.push(id);
                let pid = id.as_u32();
                let start_time = process.start_time();
                result.insert(
                    (pid, start_time),
                    ChildProcess {
                        pid,
                        start_time,
                        parent_pid: parent.as_u32(),
                        status: process.status(),
                        name: process.name().to_string_lossy().into_owned(),
                    },
                );
            }
        }
    }
    Some(result)
}

impl Session {
    /// Subscribe immediately to task frames from this point forward, including between turns.
    /// Dropping the stream unsubscribes. An unpolled receiver buffers CLI frames.
    pub fn watch_tasks(&self) -> impl Stream<Item = TaskEvent> + Send + 'static + use<> {
        let mut frames = self.subscribe();
        async_stream::stream! {
            while let Some(frame) = frames.recv().await {
                if let InboundMessage::System(system) = &*frame
                    && let Some(event) = TaskEvent::from_system(system)
                {
                    yield event;
                }
            }
        }
    }

    /// Sample descendants when the stream is polled. The observer never keeps the CLI alive.
    /// Short-lived children can fall between samples. Replay and exited sessions end the stream.
    /// A zero interval is invalid. Sampling stops at CLI exit, which need not coincide with child exit.
    pub fn watch_children(
        &self,
        interval: Duration,
    ) -> std::io::Result<impl Stream<Item = ChildProcessEvent> + Send + 'static + use<>> {
        if interval.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "sampling interval must be positive",
            ));
        }
        let pid = self.pid();
        let mut state = self.watch_state();
        Ok(async_stream::stream! {
            let Some(pid) = pid else { return };
            let mut previous = Tree::new();
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                if matches!(*state.borrow_and_update(), SessionState::Exited { .. }) { break; }
                tokio::select! {
                    changed = state.changed() => {
                        if changed.is_err() { break; }
                        continue;
                    }
                    _ = ticks.tick() => {}
                }
                let Ok(sample) = tokio::task::spawn_blocking(move || {
                    let mut system = System::new();
                    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().without_tasks());
                    descendants(&system, Pid::from_u32(pid))
                }).await else { break };
                if matches!(*state.borrow(), SessionState::Exited { .. }) { break; }
                let Some(current) = sample else { continue };
                for (key, entry) in &previous {
                    if !current.contains_key(key) { yield ChildProcessEvent::NoLongerObserved(entry.clone()); }
                }
                for (key, entry) in &current {
                    match previous.get(key) {
                        None => yield ChildProcessEvent::Observed(entry.clone()),
                        Some(old) if old.status != entry.status => yield ChildProcessEvent::StatusChanged {
                            previous: old.status, process: entry.clone(),
                        },
                        _ => {}
                    }
                }
                previous = current;
            }
        })
    }
}
