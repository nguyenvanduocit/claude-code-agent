//! One `codex app-server` process: requests, replies and notifications.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use agent_process::{ExitInfo, LineReader, LineWriter, Next, SpawnConfig, Supervisor, spawn_scoped};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::{Error, RpcError};
use crate::options::ServerOptions;
use crate::protocol::methods::{Initialize, Method};
use crate::protocol::{InitializeCapabilities, InitializeParams, InitializeResponse, ServerNotification};
use crate::record::Recorder;
use crate::rpc::{self, Incoming};
use crate::wire::{Nullable, RequestId};
use crate::{policy, record};

/// The variable that marks every process of one launch.
const SCOPE_ENV: &str = "CODEX_AGENT_SCOPE";
/// How long to wait for the exit status of a server whose output has ended.
const EXIT_WAIT: Duration = Duration::from_millis(500);

/// How long to wait for a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeout {
    /// What the method usually gets.
    Default,
    /// This long.
    After(Duration),
    /// As long as it takes.
    Never,
}

type Reply = Result<Value, RpcError>;

/// Who waits for what. Gone once the server's output has ended.
struct Routes {
    pending: HashMap<i64, oneshot::Sender<Reply>>,
    events: Vec<mpsc::UnboundedSender<ServerNotification>>,
}

/// What the reader task holds. It has no hold on the process, so dropping every
/// [`Server`] ends it.
struct Shared {
    routes: Mutex<Option<Routes>>,
    record: Option<Recorder>,
}

impl Shared {
    fn routes(&self) -> MutexGuard<'_, Option<Routes>> {
        self.routes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self, line: &str) {
        let value = serde_json::from_str::<Value>(line);
        if let Some(record) = &self.record {
            match &value {
                Ok(value) => record.record("in", value),
                Err(_) => record.record("in", &json!(line)),
            }
        }
        match value.ok().and_then(rpc::classify) {
            Some(Incoming::Response { id: RequestId::Int(id), result }) => {
                let waiting = self.routes().as_mut().and_then(|r| r.pending.remove(&id));
                if let Some(waiting) = waiting {
                    let _ = waiting.send(result);
                }
            }
            Some(Incoming::Notification { method, params }) => {
                let notification = ServerNotification::decode(&method, params);
                if let Some(routes) = self.routes().as_mut() {
                    routes.events.retain(|tx| tx.send(notification.clone()).is_ok());
                }
            }
            Some(Incoming::Request { method, .. }) => tracing::warn!(method, "server request ignored"),
            Some(Incoming::Response { .. }) | None => tracing::warn!("skipped a line that is no message of ours"),
        }
    }
}

async fn read(shared: Arc<Shared>, mut reader: LineReader, done: watch::Sender<bool>) {
    loop {
        match reader.next().await {
            Ok(Next::Line(line)) if line.trim().is_empty() => {}
            Ok(Next::Line(line)) => shared.take(&line),
            Ok(Next::Eof | Next::Detached) => break,
            Err(error) => {
                tracing::warn!(%error, "reading the app-server failed");
                break;
            }
        }
    }
    // Dropping the senders fails every pending request and ends every stream.
    shared.routes().take();
    done.send_replace(true);
}

struct Inner {
    // Declared before `writer`: fields drop in order, and the tool processes
    // have to be found before stdin closes.
    supervisor: Supervisor,
    writer: LineWriter,
    shared: Arc<Shared>,
    next_id: AtomicI64,
    read_done: watch::Receiver<bool>,
    close_grace: Duration,
}

/// A request waiting for its reply; forgotten when the caller stops waiting.
struct Pending<'a> {
    shared: &'a Shared,
    id: i64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(routes) = self.shared.routes().as_mut() {
            routes.pending.remove(&self.id);
        }
    }
}

impl Inner {
    async fn closed(&self) -> Error {
        Error::Closed { exit: self.supervisor.wait_exit(EXIT_WAIT).await }
    }

    async fn send(&self, frame: &Value) -> Result<(), Error> {
        if let Some(record) = &self.shared.record {
            record.record("out", frame);
        }
        match self.writer.send(frame).await {
            Ok(()) => Ok(()),
            Err(agent_process::SendError::Json(error)) => Err(Error::Encode(error)),
            Err(agent_process::SendError::Closed) => Err(self.closed().await),
        }
    }

    /// Send once and wait for the reply.
    async fn exchange(&self, method: &str, params: Value) -> Result<Reply, Error> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let registered = self.shared.routes().as_mut().map(|r| r.pending.insert(id, tx)).is_some();
        if !registered {
            return Err(self.closed().await);
        }
        let _pending = Pending { shared: &self.shared, id };
        self.send(&rpc::frame(Some(id), method, params)).await?;
        match rx.await {
            Ok(reply) => Ok(reply),
            Err(_) => Err(self.closed().await),
        }
    }

    async fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, Error> {
        let mut attempt = 1;
        loop {
            let exchange = self.exchange(method, params.clone());
            let reply = match timeout {
                Some(after) => tokio::time::timeout(after, exchange)
                    .await
                    .map_err(|_| Error::Timeout { method: method.to_owned(), after })??,
                None => exchange.await?,
            };
            let error = match reply {
                Ok(result) => return Ok(result),
                Err(error) => error,
            };
            let jitter = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_micros();
            match policy::retry_after(method, &error, attempt, jitter) {
                Some(delay) => tokio::time::sleep(delay).await,
                None if policy::is_unsupported(method, &error) => {
                    return Err(Error::Unsupported { method: method.to_owned() });
                }
                None => return Err(Error::Rpc { method: method.to_owned(), error }),
            }
            attempt += 1;
        }
    }
}

/// The notifications of a server, from the moment this was made. Reading it late,
/// or never, holds nothing else up.
pub struct Events(mpsc::UnboundedReceiver<ServerNotification>);

impl Events {
    /// The next notification; `None` once the server is gone.
    pub async fn next(&mut self) -> Option<ServerNotification> {
        self.0.recv().await
    }
}

/// A running `codex app-server`. Clones share it; dropping the last one ends the
/// process and everything it started.
#[derive(Clone)]
pub struct Server {
    inner: Arc<Inner>,
    info: Arc<InitializeResponse>,
}

impl Server {
    /// Start the server and initialize it. The returned [`Events`] also holds what
    /// the server said during the handshake.
    pub async fn spawn(options: ServerOptions) -> Result<(Server, Events), Error> {
        let record = match &options.record {
            Some(path) => Some(record::Recorder::open(path).await.map_err(Error::Spawn)?),
            None => None,
        };
        let nonce = uuid::Uuid::new_v4().to_string();
        let mut command = tokio::process::Command::new(&options.program);
        command
            .args(&options.args)
            // Codex decides what its shell commands inherit; this keeps the marker among it.
            // A user's `shell_environment_policy.include_only` still removes it, and macOS
            // may then miss orphans.
            .arg("-c")
            .arg(format!("shell_environment_policy.set.{SCOPE_ENV}=\"{nonce}\""))
            .args(["app-server", "--listen", "stdio://"]);
        if options.env_clear {
            command.env_clear();
        }
        command.envs(options.envs.iter().map(|(k, v)| (k, v)));
        if let Some(home) = &options.codex_home {
            command.env("CODEX_HOME", home);
        }
        if let Some(cwd) = &options.cwd {
            command.current_dir(cwd);
        }
        let config = SpawnConfig {
            scope_env: SCOPE_ENV,
            env_cleared: options.env_clear,
            shell_marker: None,
            on_stderr: options.on_stderr.clone(),
        };
        let process = spawn_scoped(command, config, &nonce).map_err(Error::Spawn)?;
        // No line limit: images arrive as base64.
        let (supervisor, writer, reader) = process.start(None, options.close_grace);

        let (events_tx, events) = mpsc::unbounded_channel();
        let routes = Routes { pending: HashMap::new(), events: vec![events_tx] };
        let shared = Arc::new(Shared { routes: Mutex::new(Some(routes)), record });
        let (done, read_done) = watch::channel(false);
        tokio::spawn(read(shared.clone(), reader, done));
        let inner =
            Inner { supervisor, writer, shared, next_id: AtomicI64::new(1), read_done, close_grace: options.close_grace };

        let mut capabilities = InitializeCapabilities::new();
        capabilities.experimental_api = Some(options.experimental_api);
        let mut params = InitializeParams::new(options.client_info);
        params.capabilities = Nullable::Value(capabilities);
        let params = serde_json::to_value(params).map_err(Error::Encode)?;
        let result = inner.request(Initialize::NAME, params, Some(policy::HANDSHAKE_TIMEOUT)).await?;
        let info: InitializeResponse = serde_json::from_value(result)
            .map_err(|source| Error::Decode { method: Initialize::NAME.to_owned(), source })?;
        inner.send(&rpc::frame(None, "initialized", Value::Null)).await?;

        let generated = include_str!("../schema/VERSION");
        let version = policy::parse_version(&info.user_agent);
        if version.and_then(policy::release) != policy::release(generated) {
            tracing::warn!(server = version, types = generated.trim(), "the types are of another Codex release");
        }
        Ok((Server { inner: Arc::new(inner), info: Arc::new(info) }, Events(events)))
    }

    /// What the server answered to `initialize`.
    pub fn info(&self) -> &InitializeResponse {
        &self.info
    }

    /// The server's version, from its user agent.
    pub fn version(&self) -> Option<&str> {
        policy::parse_version(&self.info.user_agent)
    }

    /// The server's process id.
    pub fn pid(&self) -> Option<i32> {
        self.inner.supervisor.pid()
    }

    /// Send a typed request.
    pub async fn call<M: Method>(&self, params: M::Params) -> Result<M::Response, Error> {
        self.call_with::<M>(params, Timeout::Default).await
    }

    /// [`Server::call`] with a chosen wait. Where the params do not say who reviews
    /// approvals, a new, resumed or forked thread is told `user`: the client.
    pub async fn call_with<M: Method>(&self, params: M::Params, timeout: Timeout) -> Result<M::Response, Error> {
        let mut params = serde_json::to_value(params).map_err(Error::Encode)?;
        if matches!(M::NAME, "thread/start" | "thread/resume" | "thread/fork")
            && let Some(map) = params.as_object_mut()
        {
            map.entry("approvalsReviewer").or_insert_with(|| json!("user"));
        }
        let result = self.request_with(M::NAME, params, timeout).await?;
        serde_json::from_value(result).map_err(|source| Error::Decode { method: M::NAME.to_owned(), source })
    }

    /// Send a request by name, as written. `Null` params are left out.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Error> {
        self.request_with(method, params, Timeout::Default).await
    }

    /// [`Server::request`] with a chosen wait.
    pub async fn request_with(&self, method: &str, params: Value, timeout: Timeout) -> Result<Value, Error> {
        let timeout = match timeout {
            Timeout::Default => policy::default_timeout(method),
            Timeout::After(after) => Some(after),
            Timeout::Never => None,
        };
        self.inner.request(method, params, timeout).await
    }

    /// Follow the server's notifications from now on.
    pub fn events(&self) -> Events {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(routes) = self.inner.shared.routes().as_mut() {
            routes.events.push(tx);
        }
        Events(rx)
    }

    /// End the process and everything it started, for every clone. `None` when it
    /// could not be ended in time.
    pub async fn close(&self) -> Option<ExitInfo> {
        let exit = self.inner.supervisor.close(&self.inner.writer).await;
        let mut read_done = self.inner.read_done.clone();
        let _ = tokio::time::timeout(self.inner.close_grace, read_done.wait_for(|done| *done)).await;
        if let Some(record) = &self.inner.shared.record {
            record.flush().await;
        }
        exit
    }
}
