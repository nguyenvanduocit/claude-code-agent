//! Optional task runtime. A single scheduler owns the queue, budget reservations
//! and recovery file. [Runtime::start] uses Claude Code. [Runtime::with_executor]
//! accepts another backend, including an application-owned account manager.
//!
//! Use [Job::branch] to fork a persisted conversation without a worktree.
//! Use [Runtime::transaction] for validated filesystem changes. Neither
//! conversation branching nor a staging directory is a security sandbox.
mod approval;
mod context;
#[cfg(feature = "dashboard")]
mod dashboard;
mod experiment;
mod scheduler;
mod team;
mod workspace;

pub use approval::*;
pub use context::*;
#[cfg(feature = "dashboard")]
pub use dashboard::*;
pub use experiment::*;
pub use scheduler::*;
pub use team::*;
pub use workspace::*;

use crate::{Agent, AgentEvent, Initialize, Session, SessionOptions};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};
use tokio_stream::StreamExt;

/// Failures deliberately omit prompts, CLI stderr, file contents and credentials.
#[derive(Debug, Clone, Copy, thiserror::Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum Error {
    /// Invalid configuration or input.
    #[error("invalid configuration")]
    Invalid,
    /// No free queue slot.
    #[error("queue full")]
    Full,
    /// Admission stopped.
    #[error("runtime closed")]
    Closed,
    /// Unknown task or recipient.
    #[error("not found")]
    Missing,
    /// Reservation exceeds an applicable limit.
    #[error("budget exhausted")]
    Budget,
    /// The host cancelled the operation.
    #[error("cancelled")]
    Cancelled,
    /// The task expired.
    #[error("deadline exceeded")]
    Timeout,
    /// The executor failed.
    #[error("execution failed")]
    Execution,
    /// Repeated identical tool activity.
    #[error("tool loop detected")]
    Loop,
    /// Process exited before committing a final outcome.
    #[error("interrupted, reconcile external effects before retrying")]
    Interrupted,
    /// Storage, filesystem or bind failure.
    #[error("I/O failed")]
    Io,
    /// A source file diverged or two patches disagree.
    #[error("conflicting changes")]
    Conflict,
    /// A validation command failed.
    #[error("validation failed")]
    Validation,
    /// Rollback encountered another filesystem error.
    #[error("incomplete rollback")]
    Rollback,
    /// A required human approval was denied.
    #[error("approval denied")]
    Denied,
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}
/// Return type for runtime operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Routing hint. Explicit model names take precedence.
#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub enum Complexity {
    /// Use prompt length and the runtime's remaining funds.
    #[default]
    Auto,
    /// Small transformations.
    Simple,
    /// Normal coding tasks.
    Standard,
    /// Complex planning or analysis.
    Complex,
}

/// Configurable model tiers for adaptive routing.
#[derive(Clone)]
pub struct Router {
    /// Economical model.
    pub simple: String,
    /// Standard model.
    pub standard: String,
    /// Highest capability model.
    pub complex: String,
}
impl Default for Router {
    fn default() -> Self {
        Self { simple: "haiku".into(), standard: "sonnet".into(), complex: "opus".into() }
    }
}
impl Router {
    /// Route auto prompts by length, using the economy tier when only one
    /// reservation remains. Explicit retry can escalate by one tier.
    pub fn route(&self, job: &Job, remaining: u64) -> String {
        if let Some(name) = &job.model {
            return name.clone();
        }
        let tier = match job.complexity {
            Complexity::Auto if remaining <= job.cap => 0,
            Complexity::Auto => match job.prompt.split_whitespace().count() {
                0..=20 => 0,
                21..=500 => 1,
                _ => 2,
            },
            Complexity::Simple => 0,
            Complexity::Standard => 1,
            Complexity::Complex => 2,
        };
        match tier + u32::from(job.escalate) {
            0 => &self.simple,
            1 => &self.standard,
            _ => &self.complex,
        }
        .clone()
    }
}

/// Serializable task description. Monetary amounts are integer micro-USD.
/// Do not put secrets in tasks if persistence is enabled.
#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    /// User message.
    pub prompt: String,
    /// Trusted role instructions, separate from user input and previous outputs.
    /// Custom executors should append these to the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    /// Spending principal.
    pub owner: String,
    /// Higher priorities run first. Equal priorities run FIFO.
    pub priority: i32,
    /// Maximum spend per attempt, default one dollar.
    pub cap: u64,
    /// Wall-clock limit from submission, including queue time.
    pub timeout: Duration,
    /// Delay admission by this duration.
    pub delay: Duration,
    /// Explicit model override.
    pub model: Option<String>,
    /// Hint for the adaptive router.
    pub complexity: Complexity,
    /// Move up one model tier.
    pub escalate: bool,
    /// Fork the CLI transcript from this point.
    pub branch: Option<Checkpoint>,
    /// Optional trusted working directory.
    pub cwd: Option<PathBuf>,
    /// Number of consecutive identical tool calls that stops the task. Zero disables.
    pub loop_limit: usize,
    /// Optional pre-turn compaction policy for a resumed session.
    pub context: Option<ContextPolicy>,
    /// Built-in tools this job may use, in place of the runtime's
    /// `SessionOptions::tools`. `Some(vec![])` gives it none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Tools and permission rules denied to this job on top of the
    /// runtime's `SessionOptions::disallowed_tools`: a tool name such as
    /// `Bash` or `mcp__docs__search`, or a rule such as `Skill(review)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
    // Assigned only to the executor's copy. Never accept IDs from a job payload.
    #[serde(skip)]
    id: String,
    /// A task in an ephemeral staging directory cannot survive a restart.
    pub(crate) transient: bool,
}
impl Job {
    /// Create a task with a five-minute deadline.
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            append_system_prompt: None,
            owner: "default".into(),
            priority: 0,
            cap: 1_000_000,
            timeout: Duration::from_secs(300),
            delay: Duration::ZERO,
            model: None,
            complexity: Complexity::Auto,
            escalate: false,
            branch: None,
            cwd: None,
            loop_limit: 0,
            context: None,
            tools: None,
            disallowed_tools: vec![],
            transient: false,
            id: String::new(),
        }
    }
    /// Stable task ID inside a custom executor. Empty before scheduling.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Use a new CLI session with history through the given point.
    pub fn branch(mut self, point: Checkpoint) -> Self {
        self.branch = Some(point);
        self
    }
}
/// Per-task outcome, safe to clone across task handles. Contains model output.
#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Output {
    /// Final text.
    pub text: String,
    /// Actual or conservatively estimated charge in micro-USD.
    pub cost: u64,
    /// Input plus output tokens.
    pub tokens: u64,
    /// Persisted CLI session ID, when available.
    pub session: Option<String>,
    /// Selected model.
    pub model: String,
    /// Per-job JSONL path when CLI recording was requested.
    #[serde(default)]
    pub recording: Option<PathBuf>,
    /// Execution time excluding queue delay.
    pub elapsed_ms: u64,
}
impl Output {
    /// Start another branch at the last persisted turn.
    pub fn checkpoint(&self) -> Result<Checkpoint> {
        Ok(Checkpoint { session: self.session.clone().ok_or(Error::Missing)?, message: None })
    }
}

async fn execute(mut options: SessionOptions, job: Job) -> Result<Output> {
    if let Some(dir) = job.cwd {
        options.cwd = Some(dir);
    }
    if let Some(point) = job.branch {
        point.apply(&mut options)?;
    }
    options.model = job.model.clone();
    if job.tools.is_some() {
        options.tools = job.tools;
    }
    options.disallowed_tools.extend(job.disallowed_tools);
    let cap = job.cap as f64 / 1_000_000.;
    options.max_budget_usd = Some(options.max_budget_usd.map_or(cap, |v| v.min(cap)));
    let persist = options.persist_session && !job.transient;
    if job.transient {
        options.persist_session = false;
    }
    let recording = options.record.as_ref().map(|path| {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        path.with_file_name(format!("{stem}.{}.jsonl", job.id))
    });
    options.record = recording.clone();
    let init = Initialize { append_system_prompt: job.append_system_prompt, ..Default::default() };
    let session = Session::spawn(options, init).await.map_err(|_| Error::Execution)?;
    // A timeout or cancellation drops this future before the `close` below.
    // Closing then must not wait for the turn's cancellation to be answered.
    let mut closing = CloseOnDrop(Some(session.clone()));
    let agent = Agent::new(session.clone());
    let result = async {
        if let Some(policy) = job.context {
            policy.maintain(&agent).await?;
        }
        let mut stream = agent.prompt(job.prompt).await.map_err(|_| Error::Execution)?;
        let mut previous = None;
        let mut repeated = 0;
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::ToolUse { name, input, .. } if job.loop_limit > 0 => {
                    let call = (name, input);
                    repeated = if previous.as_ref() == Some(&call) { repeated + 1 } else { 1 };
                    previous = Some(call);
                    if repeated >= job.loop_limit {
                        return Err(Error::Loop);
                    }
                }
                AgentEvent::Done(turn) => {
                    return Ok(Output {
                        text: turn.result.unwrap_or_default(),
                        recording,
                        cost: turn
                            .total_cost_usd
                            .filter(|v| v.is_finite() && *v >= 0.)
                            .map_or(job.cap, |v| (v * 1_000_000.).ceil() as u64),
                        tokens: turn
                            .input_tokens
                            .unwrap_or_default()
                            .saturating_add(turn.output_tokens.unwrap_or_default()),
                        session: if persist { turn.session_id.or_else(|| session.session_id()) } else { None },
                        ..Default::default()
                    });
                }
                AgentEvent::Error(_) => return Err(Error::Execution),
                _ => {}
            }
        }
        Err(Error::Execution)
    }
    .await;
    closing.0 = None;
    session.close().await;
    result
}

/// Closes the job's CLI from a task of its own when the executor is dropped.
struct CloseOnDrop(Option<Session>);
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(session) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move { session.close().await });
        }
    }
}

impl Runtime {
    /// Validate a read-only answer locally. On rejection, try one higher tier
    /// exactly once. Never retry execution errors, timeouts or an explicit model.
    /// Each attempt gets its own reservation and deadline.
    pub async fn run_checked(&self, mut job: Job, accept: impl Fn(&Output) -> bool) -> Result<Output> {
        let first = self.run(job.clone()).await?;
        if accept(&first) {
            return Ok(first);
        }
        if job.model.is_some() || job.escalate || job.complexity == Complexity::Complex {
            return Err(Error::Validation);
        }
        job.escalate = true;
        let second = self.run(job).await?;
        if accept(&second) { Ok(second) } else { Err(Error::Validation) }
    }

    /// Ask the host to authorize the task and its cost ceiling before submission.
    /// The operator receives the full task prompt, owner and cap.
    pub async fn run_approved(&self, job: Job, approvals: &ApprovalQueue) -> Result<Output> {
        approvals.ask("run task", serde_json::json!({"owner":job.owner,"cap":job.cap,"prompt":job.prompt})).await?;
        self.run(job).await
    }
}
