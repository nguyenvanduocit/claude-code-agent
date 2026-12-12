//! A conversation that outlives its CLI process.
//!
//! A [`Session`] is one live `claude` process, and an idle one still costs
//! its memory. A [`DurableSession`] keeps the conversation instead: after
//! `idle` without a turn it closes the process and remembers the session
//! id, and the next prompt starts a new process with `--resume`. A host can
//! then hold thousands of conversations over a handful of processes. A CLI
//! that died is replaced the same way.
//!
//! The CLI's own transcript carries the conversation across, so
//! `SessionOptions::persist_session` must stay on, and the new process must
//! see the same transcript directory. What lives only in the old process
//! is gone after a wake: a model, effort, permission mode or system prompt
//! changed on the live session, and MCP servers set at runtime. Put those
//! in the launch options ([`DurableSession::update_options`]) to keep them.
//! A session with such runtime overrides is not put to sleep by the idle
//! timer.
//!
//! ```rust,no_run
//! use claude_code_agent::hibernate::DurableSession;
//! use claude_code_agent::{Initialize, SessionOptions};
//! use std::time::Duration;
//!
//! # async fn demo() -> anyhow::Result<()> {
//! let chat = DurableSession::new(SessionOptions::default(), Initialize::default(), Some(Duration::from_secs(300)));
//! let _stream = chat.prompt("hello").await?; // starts the CLI
//! // … five idle minutes later the process is gone …
//! let _stream = chat.prompt("still there?").await?; // resumes the conversation
//! # Ok(()) }
//! ```
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::agent::{Agent, AgentError, AgentStream};
use crate::protocol::{Initialize, UserMessage};
use crate::session::{Result, Session, SessionError, SessionOptions};

type Launch = Pin<Box<dyn Future<Output = Result<Session>> + Send>>;
type Launcher = Arc<dyn Fn(SessionOptions, Initialize) -> Launch + Send + Sync>;

struct State {
    live: Option<Session>,
    /// Id of the conversation, once a turn has reported it.
    session_id: Option<String>,
    closed: bool,
}

struct Inner {
    options: Mutex<SessionOptions>,
    init: Initialize,
    idle: Option<Duration>,
    launcher: Launcher,
    state: tokio::sync::Mutex<State>,
    /// When the session was last handed out or seen busy.
    used: Mutex<Instant>,
    launches: AtomicU64,
    /// The idle timer task runs.
    timing: AtomicBool,
}

/// A conversation whose CLI process is closed while idle and resumed on
/// demand. Cheap to clone.
#[derive(Clone)]
pub struct DurableSession(Arc<Inner>);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DurableSession {
    /// A conversation run by `Session::spawn(options, init)`. No process
    /// starts until the first use. `idle` is how long the process may sit
    /// without a turn before it is closed; `None` closes it only on
    /// [`DurableSession::hibernate`].
    #[must_use]
    pub fn new(options: SessionOptions, init: Initialize, idle: Option<Duration>) -> Self {
        Self::with_launcher(options, init, idle, Session::spawn)
    }

    /// Like [`DurableSession::new`], starting each process with `launch`:
    /// a session over a remote transport ([`Session::connect_io`]), with
    /// another settings delivery, or a simulated one in tests. `launch`
    /// gets the options of that start, `resume` set after the first.
    #[must_use]
    pub fn with_launcher<F, Fut>(options: SessionOptions, init: Initialize, idle: Option<Duration>, launch: F) -> Self
    where
        F: Fn(SessionOptions, Initialize) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Session>> + Send + 'static,
    {
        DurableSession(Arc::new(Inner {
            options: Mutex::new(options),
            init,
            idle,
            launcher: Arc::new(move |options, init| Box::pin(launch(options, init))),
            state: tokio::sync::Mutex::new(State { live: None, session_id: None, closed: false }),
            used: Mutex::new(Instant::now()),
            launches: AtomicU64::new(0),
            timing: AtomicBool::new(false),
        }))
    }

    /// The live session, started or resumed first when there is none or
    /// the last one died. Ask again for each use rather than keeping the
    /// handle: a kept one fails with `Closed` after the next hibernation.
    pub async fn session(&self) -> Result<Session> {
        let mut state = self.0.state.lock().await;
        if state.closed {
            return Err(SessionError::Closed);
        }
        *lock(&self.0.used) = Instant::now();
        if let Some(session) = &state.live {
            if session.is_alive() {
                return Ok(session.clone());
            }
            // The CLI died: keep its conversation, let go of the process.
            state.session_id = session.session_id().or(state.session_id.take());
            if let Some(dead) = state.live.take() {
                dead.close().await;
            }
        }
        let n = self.0.launches.fetch_add(1, Ordering::AcqRel) + 1;
        let mut options = lock(&self.0.options).clone();
        if let Some(id) = &state.session_id {
            options.resume = Some(id.clone());
            // These chose the starting point of the first launch only.
            options.continue_conversation = false;
            options.fork_session = false;
            options.resume_session_at = None;
            options.session_id = None;
        }
        // A later process must not truncate an earlier one's recording.
        if n > 1 {
            options.record = options.record.map(|path| crate::pool::numbered(&path, n));
        }
        let session = (self.0.launcher)(options, self.0.init.clone()).await?;
        state.live = Some(session.clone());
        drop(state);
        self.start_timer();
        Ok(session)
    }

    /// Send a prompt, waking the conversation first.
    pub async fn prompt(&self, text: impl Into<String>) -> std::result::Result<AgentStream, AgentError> {
        self.prompt_message(UserMessage::text(text)).await
    }

    /// Send a prompt message, waking the conversation first.
    pub async fn prompt_message(&self, message: UserMessage) -> std::result::Result<AgentStream, AgentError> {
        Agent::new(self.session().await?).prompt_message(message).await
    }

    /// Close the CLI process now and keep the conversation. Returns
    /// `false` when no process was running. Fails with
    /// `SessionError::Busy` while a turn runs, and with
    /// `SessionError::NotResumable` when the transcript is not persisted.
    pub async fn hibernate(&self) -> Result<bool> {
        self.sleep(false).await
    }

    /// `idle_only`: the timer's attempt, which leaves a session that was
    /// used meanwhile, or that holds runtime overrides, alone.
    async fn sleep(&self, idle_only: bool) -> Result<bool> {
        let mut state = self.0.state.lock().await;
        let Some(session) = &state.live else { return Ok(false) };
        if session.is_alive() {
            if !lock(&self.0.options).persist_session {
                return Err(SessionError::NotResumable);
            }
            if session.is_busy() {
                *lock(&self.0.used) = Instant::now();
                return Err(SessionError::Busy);
            }
            if idle_only {
                let rested = self.0.idle.is_some_and(|idle| lock(&self.0.used).elapsed() >= idle);
                if !rested || !session.can_reuse() {
                    return Ok(false);
                }
            }
        }
        state.session_id = session.session_id().or(state.session_id.take());
        if let Some(session) = state.live.take() {
            session.close().await;
        }
        Ok(true)
    }

    /// End the conversation's process for good; later calls fail with
    /// `SessionError::Closed`. The transcript stays on disk:
    /// [`DurableSession::session_id`] still names it.
    pub async fn close(&self) {
        let mut state = self.0.state.lock().await;
        state.closed = true;
        if let Some(session) = state.live.take() {
            state.session_id = session.session_id().or(state.session_id.take());
            session.close().await;
        }
    }

    /// Whether no CLI process runs for the conversation right now.
    pub async fn is_hibernating(&self) -> bool {
        !self.0.state.lock().await.live.as_ref().is_some_and(Session::is_alive)
    }

    /// The conversation's id: the live session's, else the one resumed on
    /// the next wake. `None` until a turn has run.
    pub async fn session_id(&self) -> Option<String> {
        let state = self.0.state.lock().await;
        state.live.as_ref().and_then(Session::session_id).or_else(|| state.session_id.clone())
    }

    /// How many CLI processes the conversation has started so far.
    #[must_use]
    pub fn launches(&self) -> u64 {
        self.0.launches.load(Ordering::Acquire)
    }

    /// Change the options later processes start with, e.g. the model after
    /// a `set_model` on the live session. The running process is not
    /// touched.
    pub fn update_options(&self, change: impl FnOnce(&mut SessionOptions)) {
        change(&mut lock(&self.0.options));
    }

    /// Start the task that puts the session to sleep after `idle`, unless
    /// one runs. It holds the conversation weakly and ends once no process
    /// is left to close.
    fn start_timer(&self) {
        let Some(idle) = self.0.idle else { return };
        if self.0.timing.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            // Often enough to notice a turn between two checks.
            let step = (idle / 4).max(Duration::from_millis(5));
            loop {
                tokio::time::sleep(step).await;
                let Some(inner) = weak.upgrade() else { return };
                let durable = DurableSession(inner);
                let _ = durable.sleep(true).await;
                let state = durable.0.state.lock().await;
                if state.live.is_none() {
                    // Under the lock: a wake after this starts a new timer.
                    durable.0.timing.store(false, Ordering::Release);
                    return;
                }
            }
        });
    }
}
