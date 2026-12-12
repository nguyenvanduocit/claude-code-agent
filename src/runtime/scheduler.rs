//! The scheduler is the only writer of the task ledger. Commit admission before
//! starting work and terminal outcomes before waking clients.
use super::*;
use std::{
    collections::BTreeMap,
    fs::File,
    io::Write,
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::{AbortHandle, Id, JoinSet},
};
use uuid::Uuid;

/// Budget limits in micro-USD. Totals cover the lifetime of the ledger.
#[derive(Clone, Default)]
pub struct Budget {
    /// Shared cap across all owners.
    pub total: Option<u64>,
    /// Optional cap for each principal.
    pub owners: BTreeMap<String, u64>,
    /// Limit charges admitted on each UTC day.
    pub daily: Option<u64>,
}
/// Scheduler settings. One runtime owns one optional state file.
#[derive(Clone)]
pub struct Config {
    /// Maximum simultaneous executors.
    pub concurrency: usize,
    /// Maximum queued jobs, including delayed jobs.
    pub capacity: usize,
    /// Optional durable state path, including plaintext task inputs and outputs.
    pub storage: Option<PathBuf>,
    /// Admission limits.
    pub budget: Budget,
    /// Default model policy.
    pub router: Router,
}
impl Default for Config {
    fn default() -> Self {
        Self { concurrency: 4, capacity: 128, storage: None, budget: Budget::default(), router: Router::default() }
    }
}
/// Task lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Waiting for a slot.
    Queued,
    /// Reservation committed.
    Running,
    /// Output available.
    Succeeded,
    /// Failed, timed out or interrupted.
    Failed,
    /// Cancelled by the host.
    Cancelled,
}
/// Metadata only. No prompt, model output, path or owner.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
    /// Stable task ID.
    pub id: String,
    /// Current lifecycle phase.
    pub phase: Phase,
    /// Charge or outstanding reservation.
    pub cost: u64,
}
/// Read-only runtime metrics.
#[derive(Default, Clone, Debug, Serialize)]
pub struct Metrics {
    /// Tasks awaiting execution.
    pub queued: usize,
    /// Active tasks.
    pub running: usize,
    /// Successful tasks.
    pub succeeded: usize,
    /// Failed tasks.
    pub failed: usize,
    /// Cancelled tasks.
    pub cancelled: usize,
    /// Settled micro-USD.
    pub spent: u64,
    /// In-flight micro-USD.
    pub reserved: u64,
    /// Reported tokens on successful jobs.
    pub tokens: u64,
}
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    id: String,
    job: Job,
    ready: u64,
    deadline: u64,
    day: u64,
    phase: Phase,
    charge: u64,
    outcome: Option<Result<Output>>,
}
impl Record {
    fn event(&self) -> Event {
        Event { id: self.id.clone(), phase: self.phase, cost: self.charge }
    }
    fn finish(&mut self, result: Result<Output>) {
        self.phase = match &result {
            Ok(out) => {
                self.charge = out.cost;
                Phase::Succeeded
            }
            Err(Error::Cancelled) => Phase::Cancelled,
            Err(_) => Phase::Failed,
        };
        self.outcome = Some(result);
    }
}
fn now() -> u64 {
    millis(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}
fn millis(d: Duration) -> u64 {
    d.as_millis().min(u64::MAX as u128) as u64
}
const DAY: u64 = 86_400_000;

#[derive(Default, Clone, Serialize, Deserialize)]
struct Ledger {
    jobs: Vec<Record>,
    memory: BTreeMap<String, BTreeMap<String, String>>,
}
impl Ledger {
    fn metrics(&self) -> Metrics {
        let mut m = Metrics::default();
        for r in &self.jobs {
            match r.phase {
                Phase::Running => {
                    m.running += 1;
                    m.reserved = m.reserved.saturating_add(r.charge);
                    continue;
                }
                Phase::Queued => m.queued += 1,
                Phase::Succeeded => m.succeeded += 1,
                Phase::Failed => m.failed += 1,
                Phase::Cancelled => m.cancelled += 1,
            }
            m.spent = m.spent.saturating_add(r.charge);
            if let Some(Ok(out)) = &r.outcome {
                m.tokens = m.tokens.saturating_add(out.tokens);
            }
        }
        m
    }
    fn remaining(&self, b: &Budget, owner: &str, day: u64, include_running: bool) -> u64 {
        let mut total = b.total.unwrap_or(u64::MAX);
        let mut daily = b.daily.unwrap_or(u64::MAX);
        let mut personal = b.owners.get(owner).copied().unwrap_or(u64::MAX);
        for r in &self.jobs {
            if !include_running && r.phase == Phase::Running {
                continue;
            }
            total = total.saturating_sub(r.charge);
            if r.day == day {
                daily = daily.saturating_sub(r.charge);
            }
            if r.job.owner == owner {
                personal = personal.saturating_sub(r.charge);
            }
        }
        total.min(daily).min(personal)
    }
}
struct Store {
    path: PathBuf,
    _lock: File,
}
impl Store {
    fn open(path: PathBuf) -> Result<(Self, Ledger)> {
        let mut lock = path.as_os_str().to_os_string();
        lock.push(".lock");
        let lock = File::options().write(true).create(true).truncate(false).open(lock)?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| Error::Conflict)?;
        let mut ledger: Ledger = match File::open(&path) {
            Ok(file) => serde_json::from_reader(file).map_err(|_| Error::Io)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ledger::default(),
            Err(_) => return Err(Error::Io),
        };
        for r in &mut ledger.jobs {
            if r.phase == Phase::Running || (r.phase == Phase::Queued && r.job.transient) {
                r.finish(Err(Error::Interrupted));
            }
        }
        Ok((Self { path, _lock: lock }, ledger))
    }
    fn save(&self, state: &Ledger) -> Result<()> {
        let dir = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, state).map_err(|_| Error::Io)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|_| Error::Io)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}
type Outcome = Option<Result<Output>>;
type Waiter = watch::Receiver<Outcome>;
enum Command {
    Submit(String, Box<Job>, oneshot::Sender<Result<(String, Waiter)>>),
    Cancel(String),
    Get(String, oneshot::Sender<Result<Waiter>>),
    History(oneshot::Sender<Vec<Event>>),
    Remember(String, String, String, oneshot::Sender<()>),
    Recall(String, oneshot::Sender<BTreeMap<String, String>>),
    Pause(bool, oneshot::Sender<()>),
    Limits(Budget, oneshot::Sender<()>),
    Stop,
}
/// A submitted task keeps running when the handle is dropped. Use [Task::cancel]
/// to request cancellation or [Runtime::run] for scoped execution.
#[derive(Clone)]
pub struct Task {
    id: String,
    rx: Waiter,
    tx: mpsc::UnboundedSender<Command>,
}
impl Task {
    /// Stable across restarts when storage is configured.
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Cancel queued or active work. Active work retains its cost reservation.
    pub fn cancel(&self) {
        let _ = self.tx.send(Command::Cancel(self.id.clone()));
    }
    /// Wait for the persisted terminal result.
    pub async fn join(&self) -> Result<Output> {
        let mut rx = self.rx.clone();
        loop {
            if let Some(result) = rx.borrow_and_update().clone() {
                return result;
            }
            rx.changed().await.map_err(|_| Error::Closed)?;
        }
    }
}
struct Scoped<'a> {
    rt: &'a Runtime,
    id: Option<String>,
}
impl Drop for Scoped<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = self.rt.tx.send(Command::Cancel(id));
        }
    }
}

/// Cloneable runtime handle.
#[derive(Clone)]
pub struct Runtime {
    tx: mpsc::UnboundedSender<Command>,
    metrics: watch::Receiver<Metrics>,
    events: broadcast::Sender<Event>,
    stopped: watch::Receiver<Option<Result<()>>>,
}
impl Runtime {
    /// Launch one fresh CLI per job. Use job branches to share transcript history.
    /// Runtime controls the model, max budget and session identity.
    /// A record path names a pattern, e.g. trace.jsonl becomes trace.ID.jsonl.
    pub async fn start(mut config: Config, options: SessionOptions) -> Result<Self> {
        if options.resume.is_some()
            || options.session_id.is_some()
            || options.continue_conversation
            || options.fork_session
            || options.resume_session_at.is_some()
            || options.worktree.is_some()
        {
            return Err(Error::Invalid);
        }
        if let Some(model) = &options.model {
            config.router = Router { simple: model.clone(), standard: model.clone(), complex: model.clone() };
        }
        Self::with_executor(config, move |job| execute(options.clone(), job)).await
    }
    /// Supply a host executor. It receives the routed model, must enforce the
    /// job cap and must report per-attempt cost. Cancellation drops its future.
    pub async fn with_executor<F, Fut>(config: Config, executor: F) -> Result<Self>
    where
        F: Fn(Job) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Output>> + Send + 'static,
    {
        if config.concurrency == 0 || config.capacity == 0 {
            return Err(Error::Invalid);
        }
        let (store, ledger) = if let Some(path) = config.storage.clone() {
            let (s, l) = tokio::task::spawn_blocking(move || Store::open(path)).await.map_err(|_| Error::Io)??;
            (Some(Arc::new(s)), l)
        } else {
            (None, Ledger::default())
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let (metrics, view) = watch::channel(ledger.metrics());
        let (events, _) = broadcast::channel(256);
        let (done, stopped) = watch::channel(None);
        let waiters = ledger.jobs.iter().map(|r| watch::channel(r.outcome.clone()).0).collect();
        let mut actor = Actor {
            config,
            ledger,
            store,
            waiters,
            metrics,
            events: events.clone(),
            paused: false,
            closing: false,
            workers: JoinSet::new(),
            running: std::collections::HashMap::new(),
        };
        actor.commit().await?;
        tokio::spawn(async move {
            let result = actor.drive(rx, Arc::new(executor)).await;
            drop(actor);
            done.send_replace(Some(result));
        });
        Ok(Self { tx, metrics: view, events, stopped })
    }
    async fn request<T>(&self, build: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(build(tx)).map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)
    }
    /// Queue a durable task. Cancelling admission after the request was sent
    /// may leave a submitted job. Prefer [Self::run] for scoped execution.
    pub async fn submit(&self, job: Job) -> Result<Task> {
        self.submit_id(Uuid::new_v4().to_string(), job).await
    }
    async fn submit_id(&self, id: String, job: Job) -> Result<Task> {
        let (id, rx) = self.request(|tx| Command::Submit(id, Box::new(job), tx)).await??;
        Ok(Task { id, rx, tx: self.tx.clone() })
    }
    /// Run a job and cancel it when this future is dropped.
    pub async fn run(&self, job: Job) -> Result<Output> {
        let id = Uuid::new_v4().to_string();
        let mut guard = Scoped { rt: self, id: Some(id.clone()) };
        let task = self.submit_id(id, job).await?;
        let result = task.join().await;
        guard.id = None;
        result
    }
    /// Reattach to a persisted task.
    pub async fn task(&self, id: &str) -> Result<Task> {
        let rx = self.request(|tx| Command::Get(id.into(), tx)).await??;
        Ok(Task { id: id.into(), rx, tx: self.tx.clone() })
    }
    /// Metadata for all retained tasks.
    pub async fn history(&self) -> Result<Vec<Event>> {
        self.request(Command::History).await
    }
    /// Store an explicit scoped memory entry. Never automatically injected.
    pub async fn remember(&self, scope: &str, key: &str, value: &str) -> Result<()> {
        self.request(|tx| Command::Remember(scope.into(), key.into(), value.into(), tx)).await
    }
    /// Load host-selected context for a scope.
    pub async fn recall(&self, scope: &str) -> Result<BTreeMap<String, String>> {
        self.request(|tx| Command::Recall(scope.into(), tx)).await
    }
    /// Pause or resume dispatch. Deadlines still apply.
    pub async fn pause(&self, value: bool) -> Result<()> {
        self.request(|tx| Command::Pause(value, tx)).await
    }
    /// Replace limits for subsequent admissions.
    pub async fn set_budget(&self, budget: Budget) -> Result<()> {
        self.request(|tx| Command::Limits(budget, tx)).await
    }
    #[cfg(feature = "dashboard")]
    pub(super) fn stop_signal(&self) -> watch::Receiver<Option<Result<()>>> {
        self.stopped.clone()
    }
    /// Aggregate usage.
    pub fn metrics(&self) -> Metrics {
        self.metrics.borrow().clone()
    }
    /// Subscribe to committed transitions.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
    /// Stop admission, cancel queued jobs and drain active jobs.
    pub async fn shutdown(&self) -> Result<()> {
        let _ = self.tx.send(Command::Stop);
        let mut rx = self.stopped.clone();
        loop {
            if let Some(result) = *rx.borrow_and_update() {
                return result;
            }
            rx.changed().await.map_err(|_| Error::Closed)?;
        }
    }
}

struct Running {
    index: usize,
    handle: AbortHandle,
}
struct Actor {
    config: Config,
    ledger: Ledger,
    store: Option<Arc<Store>>,
    waiters: Vec<watch::Sender<Outcome>>,
    metrics: watch::Sender<Metrics>,
    events: broadcast::Sender<Event>,
    paused: bool,
    closing: bool,
    workers: JoinSet<Result<Output>>,
    running: std::collections::HashMap<Id, Running>,
}
impl Actor {
    async fn commit(&self) -> Result<()> {
        if let Some(store) = self.store.clone() {
            let ledger = self.ledger.clone();
            tokio::task::spawn_blocking(move || store.save(&ledger)).await.map_err(|_| Error::Io)??;
        }
        self.metrics.send_replace(self.ledger.metrics());
        Ok(())
    }
    async fn publish(&self, i: usize) -> Result<()> {
        self.commit().await?;
        let r = &self.ledger.jobs[i];
        let e = r.event();
        tracing::info!(task_id=%e.id,phase=?e.phase,cost=e.cost,"runtime task");
        let _ = self.events.send(e);
        if r.outcome.is_some() {
            self.waiters[i].send_replace(r.outcome.clone());
        }
        Ok(())
    }
    async fn finish(&mut self, i: usize, result: Result<Output>) -> Result<()> {
        self.ledger.jobs[i].finish(result);
        self.publish(i).await
    }
    async fn command(&mut self, c: Command) -> Result<()> {
        match c {
            Command::Submit(id, job, reply) => {
                if reply.is_closed() {
                    return Ok(());
                }
                if self.closing {
                    let _ = reply.send(Err(Error::Closed));
                    return Ok(());
                }
                if job.cap == 0 || job.prompt.trim().is_empty() || job.delay >= job.timeout || job.owner.is_empty() {
                    let _ = reply.send(Err(Error::Invalid));
                    return Ok(());
                }
                if self.metrics.borrow().queued >= self.config.capacity {
                    let _ = reply.send(Err(Error::Full));
                    return Ok(());
                }
                let t = now();

                let i = self.ledger.jobs.len();
                self.ledger.jobs.push(Record {
                    id: id.clone(),
                    ready: t.saturating_add(millis(job.delay)),
                    deadline: t.saturating_add(millis(job.timeout)),
                    job: *job,
                    phase: Phase::Queued,
                    day: 0,
                    charge: 0,
                    outcome: None,
                });
                let (tx, rx) = watch::channel(None);
                self.waiters.push(tx);
                self.publish(i).await?;
                if reply.send(Ok((id, rx))).is_err() {
                    self.finish(i, Err(Error::Cancelled)).await?;
                }
            }
            Command::Cancel(id) => {
                if let Some(i) = self.ledger.jobs.iter().position(|r| r.id == id && r.outcome.is_none()) {
                    if let Some(w) = self.running.values().find(|w| w.index == i) {
                        w.handle.abort();
                    } else {
                        self.finish(i, Err(Error::Cancelled)).await?;
                    }
                }
            }
            Command::Get(id, tx) => {
                let _ = tx.send(
                    self.ledger
                        .jobs
                        .iter()
                        .position(|r| r.id == id)
                        .map(|i| self.waiters[i].subscribe())
                        .ok_or(Error::Missing),
                );
            }
            Command::History(tx) => {
                let _ = tx.send(self.ledger.jobs.iter().map(Record::event).collect());
            }
            Command::Remember(scope, key, value, tx) => {
                self.ledger.memory.entry(scope).or_default().insert(key, value);
                self.commit().await?;
                let _ = tx.send(());
            }
            Command::Recall(scope, tx) => {
                let _ = tx.send(self.ledger.memory.get(&scope).cloned().unwrap_or_default());
            }
            Command::Pause(value, tx) => {
                self.paused = value;
                let _ = tx.send(());
            }
            Command::Limits(b, tx) => {
                self.config.budget = b;
                let _ = tx.send(());
            }
            Command::Stop => self.closing = true,
        }
        Ok(())
    }
    async fn drive<F, Fut>(&mut self, mut rx: mpsc::UnboundedReceiver<Command>, executor: Arc<F>) -> Result<()>
    where
        F: Fn(Job) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Output>> + Send + 'static,
    {
        loop {
            let t = now();
            let mut next = 60_000;
            let mut best = None;
            let mut reject = None;
            for (i, r) in self.ledger.jobs.iter().enumerate().filter(|(_, r)| r.phase == Phase::Queued) {
                if self.closing {
                    reject = Some((i, Error::Cancelled));
                    break;
                }
                if r.deadline <= t {
                    reject = Some((i, Error::Timeout));
                    break;
                }
                next = next.min(r.deadline - t);
                if r.ready > t {
                    next = next.min(r.ready - t);
                    continue;
                }
                if self.paused || self.workers.len() >= self.config.concurrency {
                    continue;
                }
                let remaining = self.ledger.remaining(&self.config.budget, &r.job.owner, t / DAY, true);
                if remaining < r.job.cap {
                    if self.ledger.remaining(&self.config.budget, &r.job.owner, t / DAY, false) < r.job.cap {
                        reject = Some((i, Error::Budget));
                        break;
                    }
                    continue;
                }
                if best.is_none_or(|(_, priority, _)| r.job.priority > priority) {
                    best = Some((i, r.job.priority, remaining));
                }
            }
            if let Some((i, e)) = reject {
                self.finish(i, Err(e)).await?;
                continue;
            }
            if let Some((i, _, remaining)) = best {
                let r = &mut self.ledger.jobs[i];
                let mut job = r.job.clone();
                job.id = r.id.clone();
                let model = self.config.router.route(&job, remaining);
                job.model = Some(model.clone());
                let deadline = r.deadline;
                r.charge = job.cap;
                r.day = t / DAY;
                r.phase = Phase::Running;
                self.publish(i).await?;
                if deadline <= now() {
                    self.ledger.jobs[i].charge = 0;
                    self.finish(i, Err(Error::Timeout)).await?;
                    continue;
                }
                let exec = executor.clone();
                let handle = self.workers.spawn(async move {
                    let start = tokio::time::Instant::now();
                    let mut out =
                        tokio::time::timeout(Duration::from_millis(deadline.saturating_sub(now())), exec(job))
                            .await
                            .map_err(|_| Error::Timeout)??;
                    out.model = model;
                    out.elapsed_ms = millis(start.elapsed());
                    Ok(out)
                });
                self.running.insert(handle.id(), Running { index: i, handle });
                continue;
            }
            if self.closing && self.workers.is_empty() {
                return Ok(());
            }
            tokio::select! {
                cmd=rx.recv(),if !self.closing || !rx.is_closed() || !rx.is_empty() => {
                    self.command(cmd.unwrap_or(Command::Stop)).await?;
                },
                Some(done)=self.workers.join_next_with_id(),if !self.workers.is_empty()=>{
                    let (id,result)=match done{
                        Ok(pair)=>pair,
                        Err(e)=>(e.id(),Err(if e.is_cancelled(){Error::Cancelled}else{Error::Execution}))
                    };
                    if let Some(w)=self.running.remove(&id){self.finish(w.index,result).await?;}
                }
                _=tokio::time::sleep(Duration::from_millis(next))=>{}
            }
        }
    }
}
