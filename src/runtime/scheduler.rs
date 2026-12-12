//! The scheduler is the only writer of the task ledger. Commit admission before
//! starting work and terminal outcomes before waking clients.
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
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
    /// Completed records kept for [Runtime::task] and [Runtime::history],
    /// each with its prompt and output. Older ones are pruned automatically,
    /// as by [Runtime::prune_completed]. None keeps every record.
    pub retain: Option<usize>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            concurrency: 4,
            capacity: 128,
            storage: None,
            budget: Budget::default(),
            router: Router::default(),
            retain: Some(1024),
        }
    }
}
/// Journal size that triggers a snapshot, which empties the journal.
const JOURNAL_LIMIT: u64 = 8 << 20;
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
/// A task that succeeded, with what it was asked and what it answered.
#[derive(Clone)]
pub struct Past {
    /// Stable task ID.
    pub id: String,
    /// The job as submitted.
    pub job: Job,
    /// Its output.
    pub output: Output,
}
/// Read-only runtime metrics.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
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
    job: Arc<Job>,
    ready: u64,
    deadline: u64,
    day: u64,
    phase: Phase,
    charge: u64,
    outcome: Outcome,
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
        self.outcome = Some(Arc::new(result));
    }
}
fn now() -> u64 {
    millis(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}
fn millis(d: Duration) -> u64 {
    d.as_millis().min(u64::MAX as u128) as u64
}
const DAY: u64 = 86_400_000;

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    jobs: Vec<Record>,
    memory: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    archived: Totals,
    #[serde(default)]
    revision: u64,
}

// Settled counters survive pruning. Reservations live only until finish().
#[derive(Clone, Default, Serialize, Deserialize)]
struct Totals {
    metrics: Metrics,
    daily: BTreeMap<u64, u64>,
    owners: BTreeMap<String, u64>,
}

impl Totals {
    fn settle(&mut self, r: &Record) {
        let m = &mut self.metrics;
        match r.phase {
            Phase::Succeeded => m.succeeded += 1,
            Phase::Failed => m.failed += 1,
            Phase::Cancelled => m.cancelled += 1,
            _ => return,
        }
        if let Some(Ok(out)) = r.outcome.as_deref() {
            m.tokens = m.tokens.saturating_add(out.tokens);
        }
        m.spent = m.spent.saturating_add(r.charge);
        let day = self.daily.entry(r.day).or_default();
        *day = day.saturating_add(r.charge);
        let owner = self.owners.entry(r.job.owner.clone()).or_default();
        *owner = owner.saturating_add(r.charge);
    }
}

#[derive(Default)]
struct Accounting {
    settled: Totals,
    daily: BTreeMap<u64, u64>,
    owners: BTreeMap<String, u64>,
}

impl Accounting {
    fn reserve(&mut self, r: &Record) {
        let m = &mut self.settled.metrics;
        m.queued -= 1;
        m.running += 1;
        m.reserved += r.charge;
        *self.daily.entry(r.day).or_default() += r.charge;
        *self.owners.entry(r.job.owner.clone()).or_default() += r.charge;
    }

    fn release(&mut self, r: &Record) {
        let m = &mut self.settled.metrics;
        if r.phase == Phase::Queued {
            m.queued -= 1;
        } else {
            m.running -= 1;
            m.reserved -= r.charge;
            // An entry back at zero is removed: days and owners come and go.
            if let Some(day) = self.daily.get_mut(&r.day) {
                *day = day.saturating_sub(r.charge);
                if *day == 0 {
                    self.daily.remove(&r.day);
                }
            }
            if let Some(owner) = self.owners.get_mut(&r.job.owner) {
                *owner = owner.saturating_sub(r.charge);
                if *owner == 0 {
                    self.owners.remove(&r.job.owner);
                }
            }
        }
    }

    fn remaining(&self, b: &Budget, owner: &str, day: u64, include_running: bool) -> u64 {
        let m = &self.settled.metrics;
        let available = |limit: Option<u64>, spent: u64, reserved: u64| {
            limit.unwrap_or(u64::MAX).saturating_sub(spent).saturating_sub(if include_running { reserved } else { 0 })
        };
        let total = available(b.total, m.spent, m.reserved);
        let daily = available(
            b.daily,
            self.settled.daily.get(&day).copied().unwrap_or(0),
            self.daily.get(&day).copied().unwrap_or(0),
        );
        let personal = available(
            b.owners.get(owner).copied(),
            self.settled.owners.get(owner).copied().unwrap_or(0),
            self.owners.get(owner).copied().unwrap_or(0),
        );
        total.min(daily).min(personal)
    }
}

#[derive(Serialize, Deserialize)]
enum Change {
    /// A new record, or (journals of older versions) a whole replacement.
    Task(usize, Record),
    Memory(String, String, String),
    /// A transition of record `index` with this id: phase, charge, day and
    /// outcome. The job itself is journaled once, by `Task`.
    Update(usize, String, Phase, u64, u64, Outcome),
}

struct Store {
    path: PathBuf,
    _lock: File,
    journal: File,
}
impl Store {
    fn open(path: PathBuf) -> Result<(Self, Ledger)> {
        let mut lock = path.as_os_str().to_os_string();
        lock.push(".lock");
        let lock = File::options().write(true).create(true).truncate(false).open(lock)?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| Error::Conflict)?;
        let mut ledger: Ledger = match File::open(&path) {
            Ok(file) => serde_json::from_reader(BufReader::new(file)).map_err(|_| Error::Io)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ledger::default(),
            Err(_) => return Err(Error::Io),
        };
        let mut name = path.as_os_str().to_os_string();
        name.push(".journal");
        let mut opts = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let journal = opts.create(true).read(true).write(true).truncate(false).open(name)?;
        if !path.try_exists()? && journal.metadata()?.len() != 0 {
            return Err(Error::Io);
        }
        let mut input = BufReader::new(&journal);
        let mut line = Vec::new();
        while input.read_until(b'\n', &mut line)? != 0 {
            // Only newline-terminated commits can have been acknowledged.
            if !line.ends_with(b"\n") {
                break;
            }
            let (revision, change): (u64, Change) = serde_json::from_slice(&line).map_err(|_| Error::Io)?;
            line.clear();
            // A crash between snapshot replacement and journal truncation.
            if revision <= ledger.revision {
                continue;
            }
            if ledger.revision.checked_add(1) != Some(revision) {
                return Err(Error::Io);
            }
            match change {
                Change::Task(i, record) if i == ledger.jobs.len() => ledger.jobs.push(record),
                Change::Task(i, record) if i < ledger.jobs.len() && ledger.jobs[i].id == record.id => {
                    ledger.jobs[i] = record;
                }
                Change::Task(..) => return Err(Error::Io),
                Change::Update(i, id, phase, charge, day, outcome) => {
                    let r = ledger.jobs.get_mut(i).filter(|r| r.id == id).ok_or(Error::Io)?;
                    (r.phase, r.charge, r.day, r.outcome) = (phase, charge, day, outcome);
                }
                Change::Memory(scope, key, value) => {
                    ledger.memory.entry(scope).or_default().insert(key, value);
                }
            }
            ledger.revision = revision;
        }
        for r in &mut ledger.jobs {
            if r.phase == Phase::Running || (r.phase == Phase::Queued && r.job.transient) {
                r.finish(Err(Error::Interrupted));
            }
        }
        let store = Self { path, _lock: lock, journal };
        store.save(&ledger)?;
        Ok((store, ledger))
    }
    /// Returns the bytes appended.
    fn append(&self, revision: u64, change: Change) -> Result<u64> {
        let mut line = serde_json::to_vec(&(revision, change)).map_err(|_| Error::Io)?;
        line.push(b'\n');
        let mut file = &self.journal;
        file.seek(SeekFrom::End(0))?;
        file.write_all(&line)?;
        self.journal.sync_all()?;
        Ok(line.len() as u64)
    }
    fn save(&self, state: &Ledger) -> Result<()> {
        let dir = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        {
            let mut out = BufWriter::new(&mut file);
            serde_json::to_writer(&mut out, state).map_err(|_| Error::Io)?;
            out.flush()?;
        }
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|_| Error::Io)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        self.journal.set_len(0)?;
        self.journal.sync_all()?;
        Ok(())
    }
}
type Outcome = Option<Arc<Result<Output>>>;
type Waiter = watch::Receiver<Outcome>;
enum Command {
    Submit(String, Box<Job>, oneshot::Sender<Result<(String, Waiter)>>),
    Cancel(String),
    Get(String, oneshot::Sender<Result<Waiter>>),
    History(oneshot::Sender<Vec<Event>>),
    Recent(usize, oneshot::Sender<Vec<Event>>),
    Past(usize, oneshot::Sender<Vec<Past>>),
    Prune(usize, oneshot::Sender<usize>),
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
            if let Some(result) = rx.borrow_and_update().as_deref() {
                return result.clone();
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
    /// Submissions sent to the scheduler that it has not processed yet.
    admitting: Arc<AtomicUsize>,
    /// Most jobs the scheduler can take from a burst: queue plus free slots.
    admission: usize,
    /// `Config::concurrency`: more jobs than this never run at once.
    pub(super) window: usize,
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
        let admitting = Arc::new(AtomicUsize::new(0));
        let admission = config.capacity.saturating_add(config.concurrency);
        let window = config.concurrency;
        let mut accounting = Accounting { settled: ledger.archived.clone(), ..Default::default() };
        let mut queued = BTreeSet::new();
        for (i, r) in ledger.jobs.iter().enumerate() {
            if r.phase == Phase::Queued {
                queued.insert(i);
            } else {
                accounting.settled.settle(r);
            }
        }
        accounting.settled.metrics.queued = queued.len();
        let (metrics, view) = watch::channel(accounting.settled.metrics.clone());
        let (events, _) = broadcast::channel(256);
        let (done, stopped) = watch::channel(None);
        let waiters = ledger.jobs.iter().map(|r| watch::channel(r.outcome.clone()).0).collect();
        let index = ledger.jobs.iter().enumerate().map(|(i, r)| (r.id.clone(), i)).collect();
        let deadlines = queued.iter().map(|&i| (ledger.jobs[i].deadline, i)).collect();
        let mut actor = Actor {
            config,
            ledger,
            accounting,
            queued,
            deadlines,
            index,
            journaled: 0,
            admitting: admitting.clone(),
            store,
            waiters,
            metrics,
            events: events.clone(),
            paused: false,
            closing: false,
            workers: JoinSet::new(),
            running: std::collections::HashMap::new(),
        };
        tokio::spawn(async move {
            let result = actor.drive(rx, Arc::new(executor)).await;
            drop(actor);
            done.send_replace(Some(result));
        });
        Ok(Self { tx, metrics: view, events, stopped, admitting, admission, window })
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
        // Refuse before the job enters the (unbounded) command channel: a
        // burst must not park more jobs there than the scheduler could admit.
        let pending = self.admitting.fetch_add(1, Ordering::AcqRel);
        if pending.saturating_add(self.metrics.borrow().queued) >= self.admission {
            self.admitting.fetch_sub(1, Ordering::AcqRel);
            return Err(Error::Full);
        }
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
    /// Metadata for the newest `limit` retained tasks, newest first.
    pub async fn recent(&self, limit: usize) -> Result<Vec<Event>> {
        self.request(|tx| Command::Recent(limit, tx)).await
    }
    /// The newest `limit` retained tasks that succeeded, newest first, each
    /// with its job and output: the material for comparing a change against
    /// work already done ([`Experiment::from_past`]). Unlike [Self::history]
    /// this returns prompts and model output.
    pub async fn past(&self, limit: usize) -> Result<Vec<Past>> {
        self.request(|tx| Command::Past(limit, tx)).await
    }
    /// Drop all but the newest `keep` completed records in submission order.
    /// Outstanding tasks, existing Task handles, metrics and budget charges survive.
    /// Pruned IDs are no longer available via [Self::task]. Returns the count removed.
    pub async fn prune_completed(&self, keep: usize) -> Result<usize> {
        self.request(|tx| Command::Prune(keep, tx)).await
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
    accounting: Accounting,
    queued: BTreeSet<usize>,
    /// The queued jobs by deadline, so an idle pass need not scan the queue.
    deadlines: BTreeSet<(u64, usize)>,
    /// Record index by task id.
    index: std::collections::HashMap<String, usize>,
    /// Journal bytes written since the last snapshot.
    journaled: u64,
    admitting: Arc<AtomicUsize>,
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
    async fn checkpoint(&mut self) -> Result<()> {
        if let Some(store) = self.store.clone() {
            let ledger = std::mem::take(&mut self.ledger);
            self.ledger = tokio::task::spawn_blocking(move || {
                store.save(&ledger)?;
                Ok::<_, Error>(ledger)
            })
            .await
            .map_err(|_| Error::Io)??;
            self.journaled = 0;
        }
        Ok(())
    }

    fn dequeue(&mut self, i: usize) {
        self.queued.remove(&i);
        self.deadlines.remove(&(self.ledger.jobs[i].deadline, i));
    }

    /// Between commands: bound the retained history and the journal.
    async fn maintain(&mut self) -> Result<()> {
        if let Some(keep) = self.config.retain {
            let completed = self.ledger.jobs.len() - self.queued.len() - self.running.len();
            // In batches: pruning rewrites the snapshot.
            if completed > keep.saturating_add((keep / 4).max(16)) {
                self.prune(keep).await?;
            }
        }
        if self.journaled > JOURNAL_LIMIT {
            self.checkpoint().await?;
        }
        Ok(())
    }

    async fn prune(&mut self, keep: usize) -> Result<usize> {
        let completed = self.ledger.jobs.len() - self.queued.len() - self.running.len();
        let remove = completed.saturating_sub(keep);
        if remove > 0 {
            let mut left = remove;
            let mut indices = Vec::with_capacity(self.ledger.jobs.len());
            let mut jobs = Vec::with_capacity(self.ledger.jobs.len() - remove);
            let mut waiters = Vec::with_capacity(jobs.capacity());
            self.queued.clear();
            self.deadlines.clear();
            self.index.clear();
            for (r, waiter) in self.ledger.jobs.drain(..).zip(self.waiters.drain(..)) {
                indices.push(jobs.len());
                if left > 0 && r.outcome.is_some() {
                    self.ledger.archived.settle(&r);
                    left -= 1;
                    continue;
                }
                if r.phase == Phase::Queued {
                    self.queued.insert(jobs.len());
                    self.deadlines.insert((r.deadline, jobs.len()));
                }
                self.index.insert(r.id.clone(), jobs.len());
                jobs.push(r);
                waiters.push(waiter);
            }
            for w in self.running.values_mut() {
                w.index = indices[w.index];
            }
            self.ledger.jobs = jobs;
            self.waiters = waiters;
            self.checkpoint().await?;
        }
        Ok(remove)
    }

    async fn commit(&mut self, change: Change) -> Result<()> {
        if let Some(store) = self.store.clone() {
            let revision = self.ledger.revision.checked_add(1).ok_or(Error::Io)?;
            let written =
                tokio::task::spawn_blocking(move || store.append(revision, change)).await.map_err(|_| Error::Io)??;
            self.journaled = self.journaled.saturating_add(written);
            self.ledger.revision = revision;
        }
        Ok(())
    }

    /// `admitted`: the record is new, so its job is journaled too.
    async fn publish(&mut self, i: usize, admitted: bool) -> Result<()> {
        if self.store.is_some() {
            let r = &self.ledger.jobs[i];
            let change = if admitted {
                Change::Task(i, r.clone())
            } else {
                Change::Update(i, r.id.clone(), r.phase, r.charge, r.day, r.outcome.clone())
            };
            self.commit(change).await?;
        }
        self.metrics.send_replace(self.accounting.settled.metrics.clone());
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
        self.dequeue(i);
        self.accounting.release(&self.ledger.jobs[i]);
        self.settle(i, result).await
    }
    async fn settle(&mut self, i: usize, result: Result<Output>) -> Result<()> {
        let r = &mut self.ledger.jobs[i];
        r.finish(result);
        self.accounting.settled.settle(r);
        self.publish(i, false).await
    }
    async fn command(&mut self, c: Command) -> Result<()> {
        match c {
            Command::Submit(id, job, reply) => {
                self.admitting.fetch_sub(1, Ordering::AcqRel);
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
                    job: job.into(),
                    phase: Phase::Queued,
                    day: 0,
                    charge: 0,
                    outcome: None,
                });
                let (tx, rx) = watch::channel(None);
                self.waiters.push(tx);
                self.queued.insert(i);
                self.deadlines.insert((self.ledger.jobs[i].deadline, i));
                self.index.insert(id.clone(), i);
                self.accounting.settled.metrics.queued += 1;
                self.publish(i, true).await?;
                if reply.send(Ok((id, rx))).is_err() {
                    self.finish(i, Err(Error::Cancelled)).await?;
                }
            }
            Command::Cancel(id) => {
                if let Some(i) = self.index.get(&id).copied().filter(|&i| self.ledger.jobs[i].outcome.is_none()) {
                    if let Some(w) = self.running.values().find(|w| w.index == i) {
                        w.handle.abort();
                    } else {
                        self.finish(i, Err(Error::Cancelled)).await?;
                    }
                }
            }
            Command::Get(id, tx) => {
                let _ = tx.send(
                    self.index.get(&id).map(|&i| self.waiters[i].subscribe()).ok_or(Error::Missing),
                );
            }
            Command::History(tx) => {
                let _ = tx.send(self.ledger.jobs.iter().map(Record::event).collect());
            }
            Command::Recent(limit, tx) => {
                let _ = tx.send(self.ledger.jobs.iter().rev().take(limit).map(Record::event).collect());
            }
            Command::Past(limit, tx) => {
                let past = self.ledger.jobs.iter().rev().filter_map(|r| match r.outcome.as_deref() {
                    Some(Ok(output)) => {
                        Some(Past { id: r.id.clone(), job: (*r.job).clone(), output: output.clone() })
                    }
                    _ => None,
                });
                let _ = tx.send(past.take(limit).collect());
            }
            Command::Prune(keep, tx) => {
                let removed = self.prune(keep).await?;
                let _ = tx.send(removed);
            }
            Command::Remember(scope, key, value, tx) => {
                if self.store.is_some() {
                    self.commit(Change::Memory(scope.clone(), key.clone(), value.clone())).await?;
                }
                self.ledger.memory.entry(scope).or_default().insert(key, value);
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
            self.maintain().await?;
            let t = now();
            let mut next = 60_000;
            let mut best = None;
            let mut reject = None;
            if self.closing {
                reject = self.queued.first().map(|&i| (i, Error::Cancelled));
            } else if let Some(&(deadline, i)) = self.deadlines.first() {
                if deadline <= t {
                    reject = Some((i, Error::Timeout));
                } else {
                    next = next.min(deadline - t);
                }
            }
            // Only a free slot needs the queue scanned for the next job.
            let free = reject.is_none() && !self.paused && self.workers.len() < self.config.concurrency;
            for &i in self.queued.iter().filter(|_| free) {
                let r = &self.ledger.jobs[i];
                if r.ready > t {
                    next = next.min(r.ready - t);
                    continue;
                }
                let remaining = self.accounting.remaining(&self.config.budget, &r.job.owner, t / DAY, true);
                if remaining < r.job.cap {
                    if self.accounting.remaining(&self.config.budget, &r.job.owner, t / DAY, false) < r.job.cap {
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
                let mut job = (*r.job).clone();
                job.id = r.id.clone();
                let model = self.config.router.route(&job, remaining);
                job.model = Some(model.clone());
                let deadline = r.deadline;
                r.charge = job.cap;
                r.day = t / DAY;
                r.phase = Phase::Running;
                self.dequeue(i);
                self.accounting.reserve(&self.ledger.jobs[i]);
                self.publish(i, false).await?;
                if deadline <= now() {
                    // This attempt timed out before the executor was launched.
                    let r = &mut self.ledger.jobs[i];
                    self.accounting.release(r);
                    r.charge = 0;
                    self.settle(i, Err(Error::Timeout)).await?;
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
                return self.checkpoint().await;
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
