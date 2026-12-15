//! Route Claude Code turns across a trusted group of accounts.
//!
//! Supply OAuth tokens from `claude setup-token`. All accounts share a CLI
//! configuration and workspace. Only put accounts allowed to see the same
//! conversation in one manager. A switch changes authentication in place.
//! The CLI must acknowledge the update before the next prompt is sent.
//!
//! Use [AccountManager::conversation] for affinity and [AccountManager::prompt]
//! for independent requests. Drop conversations when finished to release the CLI.
use crate::{
    Agent, AgentEvent, Initialize, PoolConfig, PooledSession, Session, SessionOptions, SessionPool, TurnResult,
    protocol::TurnErrorKind,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, watch};
use tokio_stream::StreamExt;
use uuid::Uuid;

/// Scheduling settings. Lowering concurrency lets existing requests drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum active attempts, including probes. Idle conversations keep their CLI.
    pub concurrency: usize,
    /// Zero rejects requests when all slots are occupied.
    pub queue: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self { concurrency: 2, queue: 32 }
    }
}

/// Account registration. Intentionally has no Debug or Serialize implementation.
pub struct AccountConfig {
    /// Stable account identifier.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Whether the scheduler may admit work.
    pub enabled: bool,
    /// Live scheduling settings.
    pub limits: Limits,
    /// Maximum children spawned by this account, including idle conversations
    /// and probes. Defaults to the larger of four and initial concurrency.
    pub max_live_sessions: Option<usize>,
    /// Expire idle conversation handles after this interval. Disabled by default.
    pub idle_timeout: Option<Duration>,
    token: String,
}
impl AccountConfig {
    /// Use a non-secret identifier. Only the identifier is included in events.
    pub fn new(id: impl Into<String>, name: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            token: token.into(),
            enabled: true,
            limits: Limits::default(),
            max_live_sessions: None,
            idle_timeout: None,
        }
    }
}

/// Request for another account. Contains no prompts or credentials.
#[derive(Debug, Clone)]
pub struct AccountRequest {
    /// Conversation being routed.
    pub conversation: Uuid,
    /// Preferred or last confirmed account.
    pub previous: Option<String>,
    /// IDs already considered for this prompt, in order.
    pub tried: Vec<String>,
    /// Why the scheduler needs a new account.
    pub reason: AccountReason,
}

/// Reason for asking the host for an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountReason {
    /// No account can serve a new turn.
    Unavailable,
    /// The previous turn was rejected before producing output.
    RateLimited,
    /// The CLI explicitly rejected authentication.
    AuthenticationFailed,
}

type Provider =
    Arc<dyn Fn(AccountRequest) -> Pin<Box<dyn Future<Output = Result<Option<AccountConfig>>> + Send>> + Send + Sync>;

/// Per-window CLI telemetry. Utilization is a fraction (1.0 means 100%).
#[derive(Clone, Debug, Default)]
pub struct Quota {
    /// Fraction consumed, if reported.
    pub utilization: Option<f64>,
    /// Server reset timestamp.
    pub resets_at: Option<SystemTime>,
}

/// Health from the most recent completed attempt or usage probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Health {
    #[default]
    /// No completed checks yet.
    Unknown,
    /// Last check or request succeeded.
    Healthy,
    /// Last check or request failed.
    Degraded,
}

/// Per-account attempts. A failover counts once on each participating account.
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// Stable account identifier.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Whether the scheduler may admit work.
    pub enabled: bool,
    /// Live scheduling settings.
    pub limits: Limits,
    /// Most recent health observation.
    pub health: Health,
    /// Successful prompts.
    pub succeeded: u64,
    /// Unsuccessful prompt attempts.
    pub failed: u64,
    /// Cancelled queued or running prompts.
    pub cancelled: u64,
    /// Active slots including health checks.
    pub running: usize,
    /// FIFO waiters including health checks.
    pub queued: usize,
    /// Reported input tokens.
    pub input_tokens: u64,
    /// Reported output tokens.
    pub output_tokens: u64,
    /// Number of rejection observations.
    pub rate_limits: u64,
    /// Earliest time the scheduler may use this account again.
    pub cooldown_until: Option<SystemTime>,
    /// Latest readings by CLI rate limit type.
    pub quota: BTreeMap<String, Quota>,
    /// Time of the last completed probe or attempt.
    pub last_checked: Option<SystemTime>,
}

/// Notifications for the host. All account strings are IDs.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Event {
    /// Account registered.
    Added(String),
    /// Account removed.
    Removed(String),
    /// Configuration changed.
    Updated(String),
    /// Attempt admitted.
    Started(String),
    /// Attempt completed.
    Finished {
        /// Account ID.
        account: String,
        /// Whether the attempt succeeded.
        success: bool,
    },
    /// Attempt cancelled.
    Cancelled(String),
    /// New cooldown recorded.
    RateLimited {
        /// Account ID.
        account: String,
        /// Recovery time.
        until: SystemTime,
    },
    /// CLI acknowledged the new account.
    Switched {
        /// Stable conversation ID.
        conversation: Uuid,
        /// Previous account ID.
        from: String,
        /// New account ID.
        to: String,
    },
    /// Health transitioned.
    HealthChanged {
        /// Account ID.
        account: String,
        /// Most recent health observation.
        health: Health,
    },
    /// Admission stopped.
    Shutdown,
}

/// Errors never include CLI output, prompts or credentials.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The host could not fetch a credential.
    #[error("account provider failed")]
    Provider,
    /// Invalid account or limits.
    #[error("invalid account or limits")]
    Invalid,
    /// Duplicate account.
    #[error("duplicate account")]
    Duplicate,
    /// Unknown account.
    #[error("unknown account")]
    Unknown,
    /// No eligible account.
    #[error("no eligible account")]
    Unavailable,
    /// Account has outstanding work.
    #[error("account has outstanding work")]
    Busy,
    /// All live CLI slots are reserved. Drop an idle conversation to free one.
    #[error("live session limit reached")]
    SessionLimit,
    /// Queue full.
    #[error("queue full")]
    QueueFull,
    /// Manager shut down.
    #[error("manager shut down")]
    Shutdown,
    /// CLI unavailable.
    #[error("CLI unavailable")]
    Cli,
    /// CLI did not confirm account switch.
    #[error("CLI did not confirm account switch")]
    Switch,
    /// The CLI rejected the credential.
    #[error("authentication failed")]
    Authentication,
    /// Turn failed.
    #[error("turn failed")]
    Turn,
    /// Rate limited.
    #[error("rate limited")]
    Limited,
    /// Conversation interrupted, start a new conversation.
    #[error("conversation interrupted, start a new conversation")]
    Interrupted,
}
type Result<T> = std::result::Result<T, Error>;

struct Account {
    status: Status,
    generation: Uuid,
    token: Arc<str>,
    pool: SessionPool,
    queue: VecDeque<(Uuid, Arc<tokio::sync::Notify>)>,
    idle_timeout: Option<Duration>,
}
impl Account {
    fn wake(&self, all: bool) {
        if all {
            for (_, signal) in &self.queue {
                signal.notify_one();
            }
        } else if self.status.running < self.status.limits.concurrency
            && let Some((_, signal)) = self.queue.front()
        {
            signal.notify_one();
        }
    }
    fn available(&self) -> bool {
        self.status.enabled && self.status.cooldown_until.is_none_or(|t| t <= SystemTime::now())
    }
    fn load(&self) -> (bool, bool, usize, u64) {
        let s = &self.status;
        let used = s
            .quota
            .values()
            .filter(|q| q.resets_at.is_none_or(|t| t > SystemTime::now()))
            .filter_map(|q| q.utilization)
            .fold(0., f64::max);
        (
            s.running >= s.limits.concurrency,
            s.health == Health::Degraded || used >= 0.9,
            s.running + s.queued,
            (used * 10000.) as u64,
        )
    }
}

struct Parked {
    lease: PooledSession,
    expiry: Option<Expiry>,
}
struct Expiry(tokio::task::JoinHandle<()>);
impl Drop for Expiry {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct State {
    accounts: BTreeMap<String, Account>,
    provider: Option<Provider>,
    sessions: BTreeMap<Uuid, Parked>,
    closed: bool,
    drained: bool,
}
struct Inner {
    lookup: tokio::sync::Mutex<()>,
    options: SessionOptions,
    init: Initialize,
    state: Mutex<State>,
    changed: watch::Sender<()>,
    events: broadcast::Sender<Event>,
}

/// Cloneable, thread-safe account registry and scheduler.
#[derive(Clone)]
pub struct AccountManager(Arc<Inner>);

/// An [AccountManager] handle that does not keep the registry alive. An
/// account provider that needs its manager should capture this: the manager
/// owns the provider, so a captured `AccountManager` would keep the registry
/// and its idle CLI sessions alive until [AccountManager::shutdown].
#[derive(Clone)]
pub struct WeakAccountManager(std::sync::Weak<Inner>);
impl WeakAccountManager {
    /// The manager, unless every `AccountManager` handle is gone.
    pub fn upgrade(&self) -> Option<AccountManager> {
        self.0.upgrade().map(AccountManager)
    }
}
impl AccountManager {
    /// A handle that does not keep the registry alive.
    pub fn downgrade(&self) -> WeakAccountManager {
        WeakAccountManager(Arc::downgrade(&self.0))
    }
    /// Shared CLI settings. The child inherits only basic OS paths and explicit
    /// option variables. Authentication is managed exclusively by this registry.
    pub fn new(options: SessionOptions) -> Self {
        Self::with_initialize(options, Initialize::default())
    }
    /// Apply these instructions and other initialization settings to every account.
    pub fn with_initialize(mut options: SessionOptions, init: Initialize) -> Self {
        if !options.clear_env {
            for key in ["PATH", "HOME", "USERPROFILE", "SystemRoot", "TEMP", "TMP", "TMPDIR", "APPDATA", "LOCALAPPDATA"]
            {
                if let Ok(v) = std::env::var(key) {
                    options.env.insert(0, (key.into(), v));
                }
            }
        }
        options.clear_env = true;
        options.env.retain(|(k, _)| {
            !matches!(
                k.to_ascii_uppercase().as_str(),
                "ANTHROPIC_API_KEY"
                    | "ANTHROPIC_AUTH_TOKEN"
                    | "CLAUDE_CODE_OAUTH_TOKEN"
                    | "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR"
            )
        });
        Self(Arc::new(Inner {
            lookup: tokio::sync::Mutex::new(()),
            options,
            init,
            state: Mutex::default(),
            changed: watch::channel(()).0,
            events: broadcast::channel(256).0,
        }))
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn emit(&self, event: Event) {
        tracing::info!(target: "claude_code_agent::multi_account", ?event, "account event");
        let _ = self.0.events.send(event);
    }
    /// Bounded broadcast. Refresh [Self::list] after a lag notification.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }

    /// Install or replace the lazy account source. Called when no registered
    /// account is eligible, at most once for initial selection and once for
    /// failover per prompt. Return `Ok(None)` if the source is exhausted.
    /// A successful registration is shared across conversations. The future
    /// may be cancelled on shutdown. Avoid recursively prompting this manager.
    pub fn set_account_provider<F, Fut>(&self, provider: F) -> Result<()>
    where
        F: Fn(AccountRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<AccountConfig>>> + Send + 'static,
    {
        let mut state = self.state();
        if state.closed {
            return Err(Error::Shutdown);
        }
        let previous = state.provider.replace(Arc::new(move |request| Box::pin(provider(request))));
        drop(state);
        drop(previous);
        Ok(())
    }

    /// Stop asking for additional accounts. Existing registrations remain.
    pub fn clear_account_provider(&self) {
        let previous = self.state().provider.take();
        drop(previous);
    }

    async fn resolve(&self, request: AccountRequest) -> Result<String> {
        // Serialize only external lookups. Recheck after waiting so simultaneous
        // cold starts use the first account loaded from the host.
        let mut changed = self.0.changed.subscribe();
        let lookup = async {
            let _guard = self.0.lookup.lock().await;
            match self.choose(request.previous.as_deref(), &request.tried) {
                Err(Error::Unavailable) => {}
                result => return result,
            }
            let provider = self.state().provider.clone().ok_or(Error::Unavailable)?;
            let excluded = request.tried.clone();
            let config = provider(request).await?.ok_or(Error::Unavailable)?;
            if excluded.contains(&config.id) || !config.enabled {
                return Err(Error::Unavailable);
            }
            let id = config.id.clone();
            self.add(config)?;
            Ok(id)
        };
        let stopped = async {
            while !self.state().closed {
                let _ = changed.changed().await;
            }
        };
        tokio::select! {
            biased;
            _ = stopped => Err(Error::Shutdown),
            result = lookup => result,
        }
    }

    /// Register credentials without starting a CLI.
    pub fn add(&self, c: AccountConfig) -> Result<()> {
        let max_sessions = c.max_live_sessions.unwrap_or_else(|| c.limits.concurrency.max(4));
        if max_sessions == 0
            || max_sessions > tokio::sync::Semaphore::MAX_PERMITS
            || c.idle_timeout.is_some_and(|d| d.is_zero() || std::time::Instant::now().checked_add(d).is_none())
            || c.id.trim().is_empty()
            || c.name.trim().is_empty()
            || c.token.trim().is_empty()
            || c.token.contains(['\0', '\r', '\n'])
            || c.limits.concurrency == 0
            || c.limits.concurrency > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(Error::Invalid);
        }
        let mut state = self.state();
        if state.closed {
            return Err(Error::Shutdown);
        }
        if state.accounts.contains_key(&c.id) {
            return Err(Error::Duplicate);
        }
        let mut options = self.0.options.clone();
        options.env.push(("CLAUDE_CODE_OAUTH_TOKEN".into(), c.token.clone()));
        let pool = SessionPool::with_initialize(PoolConfig { options, max_sessions, idle_timeout: c.idle_timeout }, self.0.init.clone());
        let status =
            Status { id: c.id.clone(), name: c.name, enabled: c.enabled, limits: c.limits, ..Default::default() };
        state.accounts.insert(
            c.id.clone(),
            Account {
                generation: Uuid::new_v4(),
                status,
                token: c.token.into(),
                pool,
                queue: VecDeque::new(),
                idle_timeout: c.idle_timeout,
            },
        );
        drop(state);
        self.emit(Event::Added(c.id));
        Ok(())
    }

    /// Remove an idle account. Disable first to stop admission and wake waiters.
    pub fn remove(&self, id: &str) -> Result<()> {
        let mut state = self.state();
        if state.closed {
            return Err(Error::Shutdown);
        }
        let a = state.accounts.get(id).ok_or(Error::Unknown)?;
        if a.status.running + a.status.queued != 0 || a.pool.checked_out() {
            return Err(Error::Busy);
        }
        let removed = state.accounts.remove(id);
        drop(state);
        drop(removed);
        self.emit(Event::Removed(id.into()));
        Ok(())
    }
    /// Resume admission, respecting any remaining cooldown.
    pub fn enable(&self, id: &str) -> Result<()> {
        self.update(id, |s| s.enabled = true)
    }
    /// Stop admission without interrupting active turns.
    pub fn disable(&self, id: &str) -> Result<()> {
        self.update(id, |s| s.enabled = false)
    }
    /// Change concurrency and queue capacity for future admissions.
    pub fn set_limits(&self, id: &str, limits: Limits) -> Result<()> {
        if limits.concurrency == 0 || limits.concurrency > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(Error::Invalid);
        }
        self.update(id, |s| s.limits = limits)
    }
    fn update(&self, id: &str, f: impl FnOnce(&mut Status)) -> Result<()> {
        let mut state = self.state();
        if state.closed {
            return Err(Error::Shutdown);
        }
        let a = state.accounts.get_mut(id).ok_or(Error::Unknown)?;
        f(&mut a.status);
        a.wake(!a.available());
        drop(state);
        self.emit(Event::Updated(id.into()));
        Ok(())
    }
    /// Snapshot sorted by ID. Cooldowns expire without a background task.
    pub fn list(&self) -> Vec<Status> {
        self.state()
            .accounts
            .values()
            .map(|a| {
                let mut s = a.status.clone();
                s.cooldown_until = s.cooldown_until.filter(|t| *t > SystemTime::now());
                s
            })
            .collect()
    }
    /// Prefer a specific account, or let the scheduler choose one.
    pub fn conversation(&self, preferred: Option<&str>) -> Conversation {
        Conversation {
            manager: self.clone(),
            id: Uuid::new_v4(),
            account: preferred.map(str::to_owned),
            generation: None,
            switched: false,
        }
    }
    /// Run an independent turn, choosing an available account automatically.
    pub async fn prompt(&self, text: &str) -> Result<TurnResult> {
        self.conversation(None).prompt(text).await
    }

    fn choose(&self, preferred: Option<&str>, tried: &[String]) -> Result<String> {
        let state = self.state();
        if state.closed {
            return Err(Error::Shutdown);
        }
        if let Some(id) = preferred
            && let Some(a) = state.accounts.get(id)
            && a.available()
            && !tried.contains(&a.status.id)
        {
            return Ok(id.into());
        }
        state
            .accounts
            .values()
            .filter(|a| a.available() && !tried.contains(&a.status.id))
            .min_by_key(|a| (!a.pool.has_room(), a.load()))
            .map(|a| a.status.id.clone())
            .ok_or(Error::Unavailable)
    }

    async fn acquire(&self, id: &str, probe: bool) -> Result<Attempt> {
        let mut signal = None;
        let mut ticket =
            Attempt { manager: self.clone(), account: id.into(), id: Uuid::new_v4(), phase: Phase::New, probe };
        loop {
            let waiter = {
                let mut state = self.state();
                if state.closed {
                    return Err(Error::Shutdown);
                }
                let a = state.accounts.get_mut(id).ok_or(Error::Unknown)?;
                if !a.available() {
                    return Err(Error::Unavailable);
                }
                let s = &mut a.status;
                if s.running < s.limits.concurrency && a.queue.front().is_none_or(|(q, _)| *q == ticket.id) {
                    a.queue.pop_front();
                    s.queued = a.queue.len();
                    s.running += 1;
                    ticket.phase = Phase::Running;
                    a.wake(false);
                    break;
                }
                if matches!(ticket.phase, Phase::New) {
                    if a.queue.len() >= s.limits.queue {
                        return Err(Error::QueueFull);
                    }
                    let notify = Arc::new(tokio::sync::Notify::new());
                    a.queue.push_back((ticket.id, notify.clone()));
                    signal = Some(notify);
                    s.queued = a.queue.len();
                    ticket.phase = Phase::Queued;
                }
                signal.as_ref().ok_or(Error::Interrupted)?
            };
            waiter.notified().await;
        }
        self.emit(Event::Started(id.into()));
        Ok(ticket)
    }

    /// Probe idle, enabled accounts sequentially until shutdown or cancellation.
    /// The first pass starts immediately. Subsequent passes wait `interval`
    /// after the preceding pass. Observe health through [Self::subscribe].
    pub async fn monitor(&self, interval: Duration) -> Result<()> {
        if interval.is_zero() {
            return Err(Error::Invalid);
        }
        let mut changed = self.0.changed.subscribe();
        loop {
            if self.state().closed {
                return Ok(());
            }
            for account in self.list() {
                if account.enabled && account.running == 0 && account.queued == 0 && account.cooldown_until.is_none() {
                    let _ = self.check(&account.id).await;
                }
            }
            let delay = tokio::time::sleep(interval);
            tokio::pin!(delay);
            while !self.state().closed {
                tokio::select! {
                    _ = &mut delay => break,
                    _ = changed.changed() => {},
                }
            }
        }
    }

    /// Ask the CLI for its experimental get_usage snapshot. No model prompt
    /// is sent. The returned JSON is for the host, never included in logs.
    pub async fn check(&self, id: &str) -> Result<Value> {
        let mut attempt = self.acquire(id, true).await?;
        let pool = self.state().accounts[id].pool.clone();
        let result = async {
            let session = pool.try_checkout().await.map_err(|_| Error::Cli)?.ok_or(Error::SessionLimit)?;
            let usage = session.get_usage(true).await.map_err(|_| Error::Cli)?;
            for key in ["rate_limits", "rateLimits", "rate_limit_usage", "rateLimitUsage"] {
                if let Some(windows) = usage[key].as_array() {
                    for window in windows {
                        if let Some(name) = window["rateLimitType"].as_str().or_else(|| window["type"].as_str()) {
                            attempt.observe(name, window, true);
                        }
                    }
                }
                if let Some(windows) = usage[key].as_object() {
                    for (name, window) in windows {
                        if window.is_object() {
                            attempt.observe(name, window, true);
                        }
                    }
                }
            }
            Ok(usage)
        }
        .await;
        attempt.complete(&result);
        result
    }

    /// Stop admission, reject queued work and wait for active turns and CLIs.
    /// Cleanup continues if the shutdown caller is cancelled.
    pub async fn shutdown(&self) {
        let mut changes = self.0.changed.subscribe();
        let (first, provider) = {
            let mut state = self.state();
            let first = !std::mem::replace(&mut state.closed, true);
            if first {
                for account in state.accounts.values() {
                    account.wake(true);
                }
            }
            (first, state.provider.take())
        };
        drop(provider);
        if first {
            self.0.changed.send_replace(());
            self.emit(Event::Shutdown);
            let manager = self.clone();
            tokio::spawn(async move {
                let mut changed = manager.0.changed.subscribe();
                loop {
                    if manager.state().accounts.values().all(|a| a.status.running + a.status.queued == 0) {
                        break;
                    }
                    let _ = changed.changed().await;
                }
                let (sessions, pools) = {
                    let mut state = manager.state();
                    (
                        std::mem::take(&mut state.sessions),
                        state.accounts.values().map(|a| a.pool.clone()).collect::<Vec<_>>(),
                    )
                };
                for parked in sessions.into_values() {
                    parked.lease.close().await;
                }
                for pool in pools {
                    pool.close_idle().await;
                }
                manager.state().drained = true;
                manager.0.changed.send_replace(());
            });
        }
        while !self.state().drained {
            let _ = changes.changed().await;
        }
    }
}

enum Phase {
    New,
    Queued,
    Running,
    Finished,
}
/// Owns a FIFO position or running slot across all cancellation points.
struct Attempt {
    manager: AccountManager,
    account: String,
    id: Uuid,
    phase: Phase,
    probe: bool,
}
impl Attempt {
    fn observe(&self, name: &str, info: &Value, percent: bool) -> bool {
        let reset = ["resetsAt", "resets_at"].into_iter().find_map(|key| {
            let v = &info[key];
            if let Some(t) = v.as_u64() {
                return UNIX_EPOCH.checked_add(Duration::from_secs(t));
            }
            chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok().map(SystemTime::from)
        });
        let used = info["utilization"].as_f64().map(|n| if percent { n / 100. } else { n });
        let rejected = info["status"] == "rejected" || (percent && used.is_some_and(|n| n >= 1.));
        let mut state = self.manager.state();
        let Some(account) = state.accounts.get_mut(&self.account) else {
            return false;
        };
        let s = &mut account.status;
        s.quota.insert(name.into(), Quota { utilization: used, resets_at: reset });
        if rejected {
            let now = SystemTime::now();
            let retry = info["retryAfter"]
                .as_u64()
                .or_else(|| info["retry_after"].as_u64())
                .and_then(|n| now.checked_add(Duration::from_secs(n)));
            let until = reset
                .into_iter()
                .chain(retry)
                .chain(s.cooldown_until)
                .filter(|t| *t > now)
                .max()
                .unwrap_or(now + Duration::from_secs(60));
            s.cooldown_until = Some(until);
            s.rate_limits += 1;
            account.wake(true);
            drop(state);
            self.manager.emit(Event::RateLimited { account: self.account.clone(), until });
        }
        rejected
    }
    fn record_usage(&self, r: &TurnResult) {
        if let Some(a) = self.manager.state().accounts.get_mut(&self.account) {
            a.status.input_tokens += r.input_tokens.unwrap_or_default();
            a.status.output_tokens += r.output_tokens.unwrap_or_default();
        }
    }
    fn complete<T>(&mut self, result: &Result<T>) {
        self.finish_with_health(result.is_ok(), !matches!(result, Err(Error::SessionLimit | Error::Interrupted)));
    }
    fn finish(&mut self, success: bool) {
        self.finish_with_health(success, true);
    }
    fn finish_with_health(&mut self, success: bool, observed: bool) {
        let mut state = self.manager.state();
        let Some(a) = state.accounts.get_mut(&self.account) else {
            return;
        };
        let s = &mut a.status;
        s.running -= 1;
        self.phase = Phase::Finished;
        if !self.probe {
            if success { s.succeeded += 1 } else { s.failed += 1 }
        }

        let health = if success { Health::Healthy } else { Health::Degraded };
        let changed = observed && s.health != health;
        if observed {
            s.health = health;
            s.last_checked = Some(SystemTime::now());
        }
        a.wake(false);
        let closing = state.closed;
        drop(state);
        if closing {
            self.manager.0.changed.send_replace(());
        }
        if changed {
            self.manager.emit(Event::HealthChanged { account: self.account.clone(), health });
        }
        self.manager.emit(Event::Finished { account: self.account.clone(), success });
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if matches!(self.phase, Phase::New | Phase::Finished) {
            return;
        }
        let mut state = self.manager.state();
        let Some(a) = state.accounts.get_mut(&self.account) else {
            return;
        };
        if matches!(self.phase, Phase::Queued) {
            a.queue.retain(|(q, _)| *q != self.id);
            a.status.queued = a.queue.len();
        } else {
            a.status.running -= 1;
        }
        if !self.probe {
            a.status.cancelled += 1;
        }
        a.wake(false);
        let closing = state.closed;
        drop(state);
        if closing {
            self.manager.0.changed.send_replace(());
        }
        self.manager.emit(Event::Cancelled(self.account.clone()));
    }
}

/// A serial conversation. A cancelled in-flight turn invalidates this handle
/// because its CLI may have partially applied a prompt or an account update.
pub struct Conversation {
    manager: AccountManager,
    id: Uuid,
    account: Option<String>,
    generation: Option<Uuid>,
    switched: bool,
}
impl Drop for Conversation {
    fn drop(&mut self) {
        let mut state = self.manager.state();
        if state.closed {
            return;
        }
        let parked = state.sessions.remove(&self.id);
        drop(state);
        if let Some(mut parked) = parked {
            parked.lease.set_reusable(!self.switched);
        }
    }
}
impl Conversation {
    fn park(&self, lease: PooledSession, account: &str) {
        let mut state = self.manager.state();
        let expiry = state.accounts[account].idle_timeout.map(|timeout| {
            let weak = Arc::downgrade(&self.manager.0);
            let id = self.id;
            Expiry(tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                if let Some(inner) = weak.upgrade() {
                    let manager = AccountManager(inner);
                    let mut state = manager.state();
                    // A previous timer may wake after a subsequent turn parked.
                    if !state.closed
                        && state
                            .sessions
                            .get(&id)
                            .and_then(|p| p.expiry.as_ref())
                            .is_some_and(|e| e.0.id() == tokio::task::id())
                    {
                        let expired = state.sessions.remove(&id);
                        drop(state);
                        drop(expired);
                    }
                }
            }))
        });
        state.sessions.insert(self.id, Parked { lease, expiry });
    }

    /// Stable identifier used in switch events.
    pub fn id(&self) -> Uuid {
        self.id
    }
    /// Preferred account before startup or last confirmed account.
    pub fn account_id(&self) -> Option<&str> {
        self.account.as_deref()
    }
    /// Start or switch this conversation without a model request. A switch
    /// completes only after the running CLI acknowledges the update.
    pub async fn switch_to(&mut self, id: &str) -> Result<()> {
        let mut slot = self.manager.acquire(id, true).await?;
        let result = self.activate(id).await.map(|session| {
            self.park(session, id);
        });
        slot.complete(&result);
        result
    }

    // Keep the session out of the registry from the first write until the
    // response is known. Cancellation must not return an ambiguous identity.
    async fn activate(&mut self, next: &str) -> Result<PooledSession> {
        let generation = self.manager.state().accounts[next].generation;
        let session = if let Some(previous) = self.generation {
            let Some(Parked { lease: session, .. }) = self.manager.state().sessions.remove(&self.id) else {
                return Err(Error::Interrupted);
            };
            if !session.is_alive() {
                return Err(Error::Cli);
            }
            if previous != generation {
                let token = self.manager.state().accounts[next].token.clone();
                if session.switch_account(&token).await.is_err() {
                    return Err(Error::Switch);
                }
                self.switched = true;
                self.manager.emit(Event::Switched {
                    conversation: self.id,
                    from: self.account.clone().unwrap_or_default(),
                    to: next.to_owned(),
                });
            }
            session
        } else {
            let pool = self.manager.state().accounts[next].pool.clone();
            let mut lease = pool.try_checkout().await.map_err(|_| Error::Cli)?.ok_or(Error::SessionLimit)?;
            lease.set_reusable(false);
            lease
        };
        self.generation = Some(generation);
        self.account = Some(next.to_owned());
        Ok(session)
    }

    /// Retry an explicitly rejected API turn on another account only before
    /// any reply or tool activity. Never replay a partially executed turn.
    pub async fn prompt(&mut self, text: &str) -> Result<TurnResult> {
        self.prompt_with(text, |_| {}).await
    }

    /// [Self::prompt] that also hands every event of each attempt to
    /// `on_event`, for hosts that render the turn as it streams. A retried
    /// attempt starts over on the next account, so its events follow the
    /// rejected attempt's.
    pub async fn prompt_with(&mut self, text: &str, mut on_event: impl FnMut(&AgentEvent) + Send) -> Result<TurnResult> {
        let mut tried = Vec::new();
        if self.generation.is_some() && !self.manager.state().sessions.contains_key(&self.id) {
            return Err(if self.manager.state().closed { Error::Shutdown } else { Error::Interrupted });
        }
        let mut may_lookup = true;
        let mut reason = AccountReason::Unavailable;
        loop {
            let selected = match self.manager.choose(self.account_id(), &tried) {
                Err(Error::Unavailable) if may_lookup => {
                    may_lookup = false;
                    self.manager
                        .resolve(AccountRequest {
                            conversation: self.id,
                            previous: self.account.clone(),
                            tried: tried.clone(),
                            reason,
                        })
                        .await
                }
                result => result,
            };
            let next = match selected {
                Err(Error::Unavailable) if reason == AccountReason::RateLimited => return Err(Error::Limited),
                Err(Error::Unavailable) if reason == AccountReason::AuthenticationFailed => {
                    return Err(Error::Authentication);
                }
                result => result?,
            };
            let mut attempt = match self.manager.acquire(&next, false).await {
                Ok(ticket) => ticket,
                Err(Error::Unavailable | Error::Unknown) => {
                    tried.push(next);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let session = match self.activate(&next).await {
                Ok(s) => s,
                Err(e) => {
                    attempt.finish_with_health(false, !matches!(e, Error::SessionLimit | Error::Interrupted));
                    return Err(e);
                }
            };
            let (outcome, retry) = run_turn(&session, &attempt, text, &mut on_event).await;
            self.park(session, &next);
            attempt.finish(outcome.is_ok());
            if !retry {
                return outcome;
            }
            tried.push(next);
            if reason == AccountReason::Unavailable {
                may_lookup = true;
            }
            reason = if matches!(outcome, Err(Error::Authentication)) {
                AccountReason::AuthenticationFailed
            } else {
                AccountReason::RateLimited
            };
        }
    }
}

async fn run_turn(
    session: &Session,
    attempt: &Attempt,
    text: &str,
    on_event: &mut (dyn FnMut(&AgentEvent) + Send),
) -> (Result<TurnResult>, bool) {
    let Ok(mut events) = Agent::new(session.clone()).managed_prompt(text).await else {
        return (Err(Error::Cli), false);
    };
    let mut rejected = false;
    let mut refusal = None;
    let mut partial = false;
    while let Some(event) = events.next().await {
        on_event(&event);
        match event {
            AgentEvent::Other { kind, data } if kind == "rate_limit_event" => {
                let info = &data["rate_limit_info"];
                rejected |= attempt.observe(info["rateLimitType"].as_str().unwrap_or("unknown"), info, false);
            }
            AgentEvent::Other { kind, data } if kind == "account_refusal" => refusal = Some(data),
            AgentEvent::Other { kind, .. } if kind == "account_activity" => partial = true,
            AgentEvent::Done(result) => {
                attempt.record_usage(&result);
                return (Ok(result), false);
            }
            AgentEvent::Error(e) => {
                if let Some(r) = &e.result {
                    attempt.record_usage(r);
                }
                if e.kind == TurnErrorKind::Api {
                    if refusal.as_ref().is_some_and(|v| v == "authentication_failed") {
                        let _ = attempt.manager.disable(&attempt.account);
                        return (Err(Error::Authentication), !partial);
                    }
                    if !rejected && refusal.as_ref().is_some_and(|v| v == "rate_limit") {
                        rejected = attempt.observe("unknown", &serde_json::json!({"status":"rejected"}), false);
                    }
                    if rejected {
                        return (Err(Error::Limited), !partial);
                    }
                }
                return (Err(Error::Turn), false);
            }
            _ => {}
        }
    }
    (Err(Error::Cli), false)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn registry() -> AccountManager {
        let manager = AccountManager::new(SessionOptions::default());
        let mut config = AccountConfig::new("a", "Alpha", "abc");
        config.limits = Limits { concurrency: 1, queue: 1 };
        manager.add(config).unwrap();
        manager
    }

    #[tokio::test]
    async fn cancellation_and_resize_release_fifo_slots() {
        let manager = registry();
        let running = manager.acquire("a", false).await.unwrap();
        let mut queued = Box::pin(manager.acquire("a", false));
        assert!(std::future::poll_fn(|cx| std::task::Poll::Ready(queued.as_mut().poll(cx).is_pending())).await);
        assert_eq!(manager.list()[0].queued, 1);
        assert!(matches!(manager.acquire("a", false).await, Err(Error::QueueFull)));
        assert_eq!(manager.remove("a"), Err(Error::Busy));
        drop(queued);
        assert_eq!(manager.list()[0].queued, 0);
        manager.set_limits("a", Limits { concurrency: 2, queue: 0 }).unwrap();
        let second = manager.acquire("a", false).await.unwrap();
        assert_eq!(manager.list()[0].running, 2);
        drop((second, running));
        assert_eq!(manager.list()[0].cancelled, 3);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn cancelled_front_passes_its_wakeup_to_next_waiter() {
        let manager = registry();
        manager.set_limits("a", Limits { concurrency: 1, queue: 2 }).unwrap();
        let active = manager.acquire("a", false).await.unwrap();
        let mut first = Box::pin(manager.acquire("a", false));
        let mut second = Box::pin(manager.acquire("a", false));
        std::future::poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert!(second.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(active);
        drop(first);
        let slot = tokio::time::timeout(Duration::from_secs(1), second).await.unwrap().unwrap();
        assert_eq!(manager.list()[0].queued, 0);
        drop(slot);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_wakes_waiters_and_drains_active_work() {
        let manager = registry();
        let mut active = manager.acquire("a", false).await.unwrap();
        let other = manager.clone();
        let waiter = tokio::spawn(async move { other.acquire("a", false).await });
        while manager.list()[0].queued == 0 {
            tokio::task::yield_now().await;
        }
        let closing = manager.clone();
        let task = tokio::spawn(async move { closing.shutdown().await });
        assert!(matches!(waiter.await.unwrap(), Err(Error::Shutdown)));
        assert!(!task.is_finished());
        active.finish(true);
        task.await.unwrap();
        assert_eq!(manager.list()[0].running, 0);
    }

    #[tokio::test]
    async fn concurrent_lookups_share_registration() {
        let m = AccountManager::new(SessionOptions::default());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        m.set_account_provider(move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {
                tokio::task::yield_now().await;
                Ok(Some(AccountConfig::new("fresh", "Fresh", "fixture")))
            }
        })
        .unwrap();
        let request = || AccountRequest {
            conversation: Uuid::new_v4(),
            previous: None,
            tried: vec![],
            reason: AccountReason::Unavailable,
        };
        let (one, two) = tokio::join!(m.resolve(request()), m.resolve(request()));
        assert_eq!(one.unwrap(), "fresh");
        assert_eq!(two.unwrap(), "fresh");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn quota_affinity_and_reset() {
        let m = registry();
        m.add(AccountConfig::new("b", "Beta", "def")).unwrap();
        let mut a = m.acquire("a", true).await.unwrap();
        a.observe("seven_day", &serde_json::json!({"utilization":92,"resets_at":"2100-01-01T00:00:00Z"}), true);
        a.finish(true);
        assert_eq!(m.choose(None, &[]).unwrap(), "b");
        assert_eq!(m.choose(Some("a"), &[]).unwrap(), "a");
        let mut a = m.acquire("a", false).await.unwrap();
        assert!(a.observe("five_hour", &serde_json::json!({"status":"rejected","retryAfter":60}), false));
        a.finish(false);
        assert_eq!(m.choose(Some("a"), &[]).unwrap(), "b");
        assert_eq!(m.list()[0].quota["seven_day"].resets_at, Some(UNIX_EPOCH + Duration::from_secs(4102444800)));
        m.state().accounts.get_mut("a").unwrap().status.cooldown_until = Some(UNIX_EPOCH);
        assert_eq!(m.choose(Some("a"), &[]).unwrap(), "a");
        assert!(m.list()[0].cooldown_until.is_none());
    }
}
