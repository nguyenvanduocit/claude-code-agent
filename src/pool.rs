//! Session pool — pre-warmed persistent processes with idle reuse.
//!
//!   - at most `max_sessions` sessions are checked out at once (semaphore)
//!   - every session uses `PoolConfig::options` (hooks, MCP servers, model, …)
//!   - `acquire_with(Checkout { model, effort, permission_mode })` hands out
//!     a session with its own model, effort or permission mode; `None`
//!     keeps the pool's value
//!   - a returned session is reset before it is handed out again: `/clear`
//!     empties the conversation, and model, effort and permission mode are
//!     set for the next checkout, so a task may change them for itself
//!     (`set_model`, `set_effort`, `set_permission_mode`) without affecting
//!     the next one. A permission mode left `None` is the one the session
//!     started in (the settings' `permissions.defaultMode`, else `default`)
//!   - dead sessions are dropped and replaced by a fresh spawn
//!   - a checkout asking for `bypassPermissions` gets a session started in
//!     it: the CLI switches to that mode only when it started in it
//!   - a session is not reused when its turn is still running, when the CLI
//!     cannot `/clear` it (`SessionOptions::disable_slash_commands`), or
//!     when `max_sessions` sessions are idle already; it ends once its last
//!     handle is dropped (until then it runs outside the `max_sessions`
//!     count)
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Semaphore;
use tokio_stream::StreamExt;

use crate::agent::{Agent, AgentEvent};
use crate::protocol::{Effort, Initialize, PermissionMode};
use crate::session::{Result, Session, SessionError, SessionOptions};

/// Configuration of a `SessionPool`.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Most sessions checked out at once. Default 4.
    pub max_sessions: usize,
    /// Options every pooled session is spawned with (`cwd`, hooks, …).
    /// `record` names a pattern: session N records to `<stem>.N.<ext>`
    /// (`hi.jsonl` → `hi.1.jsonl`, `hi.2.jsonl`, …), one file each.
    pub options: SessionOptions,
    /// Close a session that has waited this long for its next checkout.
    /// Each idle session is a live CLI process. `None` (default) keeps idle
    /// sessions until the pool is dropped. Needs a Tokio runtime.
    pub idle_timeout: Option<Duration>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self { max_sessions: 4, options: SessionOptions::default(), idle_timeout: None }
    }
}

/// Settings for one checkout. `None` keeps the value from
/// `PoolConfig::options`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Checkout {
    /// Model (`Session::set_model`).
    pub model: Option<String>,
    /// Effort level (`Session::set_effort`).
    pub effort: Option<Effort>,
    /// Permission mode (`Session::set_permission_mode`).
    pub permission_mode: Option<PermissionMode>,
}

// Borrow the effective settings. Clone the full options only for a new child.
struct Settings<'a> {
    model: Option<&'a str>,
    effort: Option<Effort>,
    permission_mode: Option<PermissionMode>,
}

struct Idle {
    session: Session,
    /// Holds a previous task's conversation; needs `/clear` before reuse.
    used: bool,
    /// When it became idle.
    since: Instant,
}

struct PoolInner {
    idle: Mutex<Vec<Idle>>,
    semaphore: Arc<Semaphore>,
    config: PoolConfig,
    init: Initialize,
    /// Sessions spawned so far; numbers their recording files.
    spawned: AtomicU64,
    /// A task is closing idle sessions as they expire.
    reaping: AtomicBool,
}

/// A pool of pre-warmed Claude sessions. Cheap to clone.
#[derive(Clone)]
pub struct SessionPool(Arc<PoolInner>);

impl SessionPool {
    /// An empty pool; sessions spawn on `warm` or `acquire`.
    #[must_use]
    pub fn new(config: PoolConfig) -> Self {
        Self::with_initialize(config, Initialize::default())
    }

    /// Use the same initialization request for every fresh and pre-warmed child.
    #[must_use]
    pub fn with_initialize(config: PoolConfig, init: Initialize) -> Self {
        let max = config.max_sessions;
        SessionPool(Arc::new(PoolInner {
            idle: Mutex::new(Vec::new()),
            semaphore: Arc::new(Semaphore::new(max)),
            config,
            init,
            spawned: AtomicU64::new(0),
            reaping: AtomicBool::new(false),
        }))
    }

    /// Spawn up to `n` idle sessions in parallel, within `max_sessions`
    /// idle plus checked-out sessions. Returns how many were added.
    pub async fn warm(&self, n: usize) -> usize {
        let room = self.0.semaphore.available_permits().saturating_sub(self.idle().len());
        let count = n.min(room);
        // Held while spawning, so a concurrent acquire() cannot spawn past the limit.
        let Ok(permits) = u32::try_from(count) else { return 0 };
        let Ok(_permits) = Arc::clone(&self.0.semaphore).try_acquire_many_owned(permits) else {
            return 0;
        };
        // A JoinSet: dropping this future aborts the spawns still running,
        // and an aborted spawn ends the CLI it had started.
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..count {
            let opts = self.spawn_options(self.0.config.options.clone());
            let init = self.0.init.clone();
            tasks.spawn(async move { Session::spawn(opts, init).await });
        }
        let mut warmed = 0;
        while let Some(task) = tasks.join_next().await {
            match task {
                Ok(Ok(session)) => {
                    self.idle().push(Idle { session, used: false, since: Instant::now() });
                    warmed += 1;
                }
                Ok(Err(e)) => tracing::warn!(error = %e, "pool warm-up spawn failed"),
                Err(e) => tracing::warn!(error = %e, "pool warm-up task failed"),
            }
        }
        self.reap_idle();
        warmed
    }

    /// Check out a session with an empty conversation and the pool's
    /// settings; waits while `max_sessions` are checked out.
    pub async fn acquire(&self) -> Result<PooledSession> {
        self.acquire_with(Checkout::default()).await
    }

    /// Check out a session with an empty conversation and `checkout`'s
    /// model, effort and permission mode; waits while `max_sessions` are
    /// checked out.
    pub async fn acquire_with(&self, checkout: Checkout) -> Result<PooledSession> {
        let permit = Arc::clone(&self.0.semaphore).acquire_owned().await.map_err(|_| SessionError::Closed)?;
        self.prepare(checkout, permit).await
    }

    #[cfg(feature = "multi-account")]
    pub(crate) fn has_room(&self) -> bool {
        self.0.semaphore.available_permits() > 0
    }

    #[cfg(feature = "multi-account")]
    pub(crate) fn checked_out(&self) -> bool {
        self.0.semaphore.available_permits() != self.0.config.max_sessions
    }

    #[cfg(feature = "multi-account")]
    pub(crate) async fn try_checkout(&self) -> Result<Option<PooledSession>> {
        let Ok(permit) = self.0.semaphore.clone().try_acquire_owned() else {
            return Ok(None);
        };
        self.prepare(Checkout::default(), permit).await.map(Some)
    }

    async fn prepare(&self, checkout: Checkout, permit: tokio::sync::OwnedSemaphorePermit) -> Result<PooledSession> {
        let base = &self.0.config.options;
        let options = Settings {
            model: checkout.model.as_deref().or(base.model.as_deref()),
            effort: checkout.effort.or(base.effort),
            permission_mode: checkout.permission_mode.or(base.permission_mode),
        };

        loop {
            let next = {
                let mut idle = self.idle();
                idle.iter().rposition(|i| can_take(&i.session, &options)).map(|i| idle.remove(i))
            };
            let Some(Idle { session, used, .. }) = next else { break };
            if !session.can_reuse() {
                continue;
            }
            // An unused session already runs the pool's settings.
            let prepared = match (used, checkout == Checkout::default()) {
                (false, true) => Ok(()),
                (false, false) => apply(&session, &options).await,
                (true, _) => reset(&session, &options).await,
            };
            if prepared.is_err() {
                tracing::warn!("pooled session reset failed; replacing it");
                session.close().await;
                continue;
            }
            return Ok(PooledSession { session, pool: self.clone(), reusable: true, _permit: permit });
        }

        let options = SessionOptions {
            model: options.model.map(str::to_owned),
            effort: options.effort,
            permission_mode: options.permission_mode,
            ..base.clone()
        };
        let session = Session::spawn(self.spawn_options(options), self.0.init.clone()).await?;
        Ok(PooledSession { session, pool: self.clone(), reusable: true, _permit: permit })
    }

    /// Return a session which still runs this pool's configuration.
    fn recycle(&self, session: &Session) {
        if session.can_reuse() && !session.is_busy() && session.offers_command("clear") {
            let mut idle = self.idle();
            if idle.len() < self.0.config.max_sessions {
                idle.push(Idle { session: session.clone(), used: true, since: Instant::now() });
            }
            drop(idle);
            self.reap_idle();
        }
    }

    /// Start the task that closes idle sessions past `idle_timeout`, unless
    /// one runs. It ends when no session is idle and holds the pool weakly.
    fn reap_idle(&self) {
        let Some(timeout) = self.0.config.idle_timeout else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        if self.0.reaping.swap(true, Ordering::AcqRel) {
            return;
        }
        let pool = Arc::downgrade(&self.0);
        runtime.spawn(async move {
            loop {
                let (expired, wait) = {
                    let Some(inner) = pool.upgrade() else { return };
                    let mut idle = inner.idle.lock().unwrap_or_else(PoisonError::into_inner);
                    let now = Instant::now();
                    let mut expired = vec![];
                    idle.retain(|entry| {
                        let keep = now.duration_since(entry.since) < timeout;
                        if !keep {
                            expired.push(entry.session.clone());
                        }
                        keep
                    });
                    let oldest = idle.iter().map(|entry| entry.since).min();
                    if oldest.is_none() {
                        // Under the lock: a session returned after this
                        // sees the flag cleared and starts a new task.
                        inner.reaping.store(false, Ordering::Release);
                    }
                    (expired, oldest.map(|since| timeout.saturating_sub(now.duration_since(since))))
                };
                // `close`, not a drop: dropping a session blocks its thread.
                for session in expired {
                    session.close().await;
                }
                match wait {
                    Some(wait) => tokio::time::sleep(wait.max(Duration::from_millis(10))).await,
                    None => return,
                }
            }
        });
    }

    #[cfg(feature = "multi-account")]
    pub(crate) async fn close_idle(&self) {
        let idle = std::mem::take(&mut *self.idle());
        for entry in idle {
            entry.session.close().await;
        }
    }

    /// `options` for the next spawned session: its own recording file.
    fn spawn_options(&self, mut options: SessionOptions) -> SessionOptions {
        let n = self.0.spawned.fetch_add(1, Ordering::Relaxed) + 1;
        options.record = options.record.map(|path| numbered(&path, n));
        options
    }

    fn idle(&self) -> MutexGuard<'_, Vec<Idle>> {
        self.0.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A reset makes no API call; anything slower means a stuck CLI.
const RESET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Reset a used session for the next task: `/clear` the conversation (runs
/// locally in the CLI, no API call, new session id), then set the next
/// checkout's model, effort and permission mode.
async fn reset(session: &Session, options: &Settings<'_>) -> std::result::Result<(), String> {
    let run = async {
        let mut stream = Agent::new(session.clone()).prompt("/clear").await.map_err(|e| e.to_string())?;
        loop {
            match stream.next().await {
                Some(AgentEvent::Done(_)) => break,
                Some(AgentEvent::Error(e)) => return Err(e.to_string()),
                Some(_) => {}
                None => return Err("stream ended without a result".to_string()),
            }
        }
        apply(session, options).await
    };
    tokio::time::timeout(RESET_TIMEOUT, run).await.unwrap_or_else(|_| Err("reset timed out".into()))
}

/// Set model, effort and permission mode from `options` on a live session.
async fn apply(session: &Session, options: &Settings<'_>) -> std::result::Result<(), String> {
    session.set_model(options.model).await.map_err(|e| e.to_string())?;
    session.set_effort(options.effort).await.map_err(|e| e.to_string())?;
    let mode = options.permission_mode.or_else(|| session.launch_permission_mode()).unwrap_or(PermissionMode::Default);
    session.set_permission_mode(mode).await.map_err(|e| e.to_string())
}

/// Whether `session` can switch to `options`' permission mode: the CLI
/// refuses `bypassPermissions` unless the session started in it.
fn can_take(session: &Session, options: &Settings<'_>) -> bool {
    options.permission_mode != Some(PermissionMode::BypassPermissions)
        || session.launch_permission_mode() == Some(PermissionMode::BypassPermissions)
}

/// A session borrowed from the pool. Returns to the pool on Drop. Keep
/// clones of `session` (e.g. inside an `Agent`) no longer than the
/// `PooledSession`: after Drop another task may get the same session.
pub struct PooledSession {
    /// The borrowed session.
    pub session: Session,
    pool: SessionPool,
    reusable: bool,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl std::ops::Deref for PooledSession {
    type Target = Session;
    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

#[cfg(feature = "multi-account")]
impl PooledSession {
    // A cancelled or switched conversation must never be reset for another caller.
    pub(crate) fn set_reusable(&mut self, reusable: bool) {
        self.reusable = reusable;
    }
}

impl Drop for PooledSession {
    fn drop(&mut self) {
        // Synchronous: safe to drop outside a Tokio runtime.
        if self.reusable {
            self.pool.recycle(&self.session);
        }
        // Permit dropped here → semaphore released.
    }
}

/// `path` with `n` before its extension: `hi.jsonl` → `hi.3.jsonl`.
pub(crate) fn numbered(path: &std::path::Path, n: u64) -> std::path::PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let name = match path.extension() {
        Some(ext) => format!("{stem}.{n}.{}", ext.to_string_lossy()),
        None => format!("{stem}.{n}"),
    };
    path.with_file_name(name)
}
