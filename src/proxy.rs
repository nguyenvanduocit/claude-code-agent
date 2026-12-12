//! Drop-in Claude Code launcher for harnesses that choose a CLI executable.
//!
//! [Proxy::main] forwards the original arguments, working directory, environment
//! and stderr. With both formats set to `stream-json`, [Proxy::intercept] can
//! edit either direction, and [Proxy::hooks] adds local callbacks to the host's
//! initialize request. The host still owns the session, permissions and MCP.
//! With only stream-json output, filters see only CLI output and stdin is
//! inherited. Other invocations (including the TUI) use inherited stdio.
use crate::{ControlResponse, HookRegistry};
use serde_json::Value;
use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    process::{Command, ExitStatus, Stdio},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::Mutex,
    task::{AbortHandle, JoinSet},
};

/// Direction of a stream-json frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// From the harness to Claude Code.
    ToClaude,
    /// From Claude Code to the harness.
    ToHarness,
}

/// What to do with a frame. Dropping a request or response can stall its peer.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "action", content = "frame", rename_all = "snake_case")]
pub enum Action {
    /// Preserve the original bytes, including whitespace and line ending.
    Forward,
    /// Send a new JSON line in place of this one.
    Replace(Value),
    /// Suppress this frame.
    Drop,
    /// Suppress this frame and return a JSON line to its sender. Requires
    /// duplex mode with the input side still open.
    Reply(Value),
}

/// A filter future that can borrow its input until the decision is returned.
pub type Decision<'a> = Pin<Box<dyn Future<Output = io::Result<Action>> + Send + 'a>>;
type BorrowedFilter = dyn for<'a> Fn(Direction, &'a Value) -> Decision<'a> + Send + Sync;
enum Filter {
    Owned(Box<dyn Fn(Direction, Value) -> Decision<'static> + Send + Sync>),
    Borrowed(Box<BorrowedFilter>),
}

/// A launcher for a real Claude Code executable. Defaults to
/// `CLAUDE_PROXY_BIN`, then `claude` on PATH.
pub struct Proxy {
    binary: PathBuf,
    hooks: HookRegistry,
    filters: Vec<Filter>,
}

impl Default for Proxy {
    fn default() -> Self {
        Self::new(env::var_os("CLAUDE_PROXY_BIN").unwrap_or_else(|| "claude".into()))
    }
}

impl Proxy {
    /// Select the real CLI. Use its absolute path when installing as `claude`.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            hooks: HookRegistry::new(),
            filters: vec![],
        }
    }

    /// Append these matchers to the harness's initialize request. Local callbacks
    /// are handled privately. No initialize request is synthesized.
    #[must_use]
    pub fn hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = hooks;
        self
    }

    /// Add an async filter. Filters run in registration order, concurrently
    /// across directions. Replacements feed the next filter. Drop and Reply
    /// short-circuit. An error ends the relay. Non-JSON lines pass unchanged.
    #[must_use]
    pub fn intercept<F, Fut>(mut self, filter: F) -> Self
    where
        F: Fn(Direction, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Action>> + Send + 'static,
    {
        self.filters
            .push(Filter::Owned(Box::new(move |d, v| Box::pin(filter(d, v)))));
        self
    }

    /// Inspect frames without cloning JSON. Return a boxed future using
    /// `|direction, frame| Box::pin(async move { ... })`. Clone only when editing.
    #[must_use]
    pub fn intercept_ref<F>(mut self, filter: F) -> Self
    where
        F: for<'a> Fn(Direction, &'a Value) -> Decision<'a> + Send + Sync + 'static,
    {
        self.filters.push(Filter::Borrowed(Box::new(filter)));
        self
    }

    /// Entry point for a standalone executable. Owns the process and runtime.
    pub fn main(self) -> ! {
        let args = env::args_os().skip(1).collect::<Vec<_>>();
        let result = self.launch(args);
        drop(self);
        match result {
            Ok(status) => std::process::exit(exit_code(status)),
            Err(err) => {
                eprintln!("claude-proxy: {err}");
                std::process::exit(if err.kind() == io::ErrorKind::NotFound {
                    127
                } else {
                    1
                });
            }
        }
    }

    fn launch(&self, args: Vec<OsString>) -> io::Result<ExitStatus> {
        check_target(&self.binary)?;
        let mut cmd = Command::new(&self.binary);
        cmd.args(&args);
        let (stream_input, stream_output) = stream_formats(&args);
        if !stream_output || (self.filters.is_empty() && (!stream_input || self.hooks.is_empty())) {
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                return Err(cmd.exec());
            }
            #[cfg(not(unix))]
            return cmd.status();
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = rt.block_on(async {
            if stream_input {
                cmd.stdin(Stdio::piped());
            }
            cmd.stdout(Stdio::piped());
            let mut child = tokio::process::Command::from(cmd)
                .kill_on_drop(true)
                .spawn()?;
            let input = child.stdin.take();
            let output = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing CLI stdout"))?;
            let activity = Activity::default();
            let relay =
                self.run_streams(tokio::io::stdin(), tokio::io::stdout(), input, output, Some(&activity));
            let wait = wait_child(&mut child);
            tokio::pin!(relay, wait);
            tokio::select! {
                done = &mut relay => {
                    done?;
                    wait.await
                }
                status = &mut wait => {
                    let status = status?;
                    // A process the CLI started can hold stdout open after
                    // the CLI is gone. Forward what still arrives, and stop
                    // once the pipe has been silent for `STDOUT_LINGER`.
                    loop {
                        let seen = activity.frames();
                        tokio::select! {
                            done = &mut relay => {
                                done?;
                                break;
                            }
                            () = tokio::time::sleep(STDOUT_LINGER) => {
                                if activity.quiet_since(seen) {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(status)
                }
            }
        });
        // A harness can leave stdin open after the CLI exits. Tokio's blocking
        // stdin read cannot be cancelled, so never wait for it on shutdown.
        rt.shutdown_background();
        result
    }

    /// Relay a duplex stream-json session on caller-supplied streams. Requires
    /// a Tokio runtime. Harness EOF closes CLI stdin and drains remaining output.
    /// CLI stdout EOF ends the relay even if harness input is still open.
    pub async fn relay(
        &self,
        harness_in: impl AsyncRead + Unpin,
        harness_out: impl AsyncWrite + Unpin,
        claude_in: impl AsyncWrite + Unpin,
        claude_out: impl AsyncRead + Unpin,
    ) -> io::Result<()> {
        self.run_streams(harness_in, harness_out, Some(claude_in), claude_out, None)
            .await
    }

    async fn run_streams(
        &self,
        harness_in: impl AsyncRead + Unpin,
        harness_out: impl AsyncWrite + Unpin,
        claude_in: Option<impl AsyncWrite + Unpin>,
        claude_out: impl AsyncRead + Unpin,
        activity: Option<&Activity>,
    ) -> io::Result<()> {
        let local = LocalHooks::new(&self.hooks)?;
        let duplex = claude_in.is_some();
        let cli = Mutex::new(claude_in);
        let host = Mutex::new(Some(harness_out));
        let upstream = async {
            let mut reader = BufReader::new(harness_in);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line).await? != 0 {
                if let Ok(frame) = serde_json::from_slice(&line)
                    && !self
                        .filter(Direction::ToClaude, frame, &mut line, &host, Some(&local))
                        .await?
                {
                    line.clear();
                    continue;
                }
                if let Err(e) = send(&cli, &line).await {
                    if e.kind() == io::ErrorKind::BrokenPipe {
                        return Ok(());
                    }
                    return Err(e);
                }
                line.clear();
            }
            if let Some(mut input) = cli.lock().await.take() {
                input.shutdown().await?;
            }
            Ok::<_, io::Error>(())
        };
        let downstream = async {
            let mut reader = BufReader::new(claude_out);
            let mut line = Vec::new();
            let mut pending = HashMap::new();
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    result = tasks.join_next(), if !tasks.is_empty() => {
                        match result {
                            Some(Ok((id, reply))) => {
                                if pending.remove(&id).is_some() {
                                    send(&cli, &encode(&reply)?).await?;
                                }
                            }
                            Some(Err(e)) if !e.is_cancelled() => return Err(io::Error::other(e)),
                            _ => {}
                        }
                    }
                    n = reader.read_until(b'\n', &mut line) => {
                        if n? == 0 { return Ok(()); }
                        if let Some(activity) = activity { activity.begin(); }
                        let forward = match serde_json::from_slice(&line) {
                            Ok(mut frame) => !local.handle(&mut frame, &mut pending, &mut tasks)?
                                && self.filter(Direction::ToHarness, frame, &mut line, &cli, None).await?,
                            Err(_) => true,
                        };
                        if forward { send(&host, &line).await?; }
                        line.clear();
                        if let Some(activity) = activity { activity.end(); }
                    }
                }
            }
        };
        if !duplex {
            return downstream.await;
        }
        tokio::pin!(downstream);
        tokio::select! {
            result = &mut downstream => result,
            result = upstream => {
                result?;
                downstream.await
            }
        }
    }

    async fn filter(
        &self,
        direction: Direction,
        mut frame: Value,
        line: &mut Vec<u8>,
        sender: &Mutex<Option<impl AsyncWrite + Unpin>>,
        local: Option<&LocalHooks<'_>>,
    ) -> io::Result<bool> {
        let mut dirty = false;
        for (index, filter) in self.filters.iter().enumerate() {
            let action = match filter {
                Filter::Borrowed(f) => f(direction, &frame).await?,
                Filter::Owned(f)
                    if !dirty
                        && index + 1 == self.filters.len()
                        && local.is_none_or(|hooks| !hooks.needs_install(&frame)) =>
                {
                    // Forward can use the original bytes, so the last owner
                    // can consume the parsed frame without keeping a backup.
                    f(direction, frame.take()).await?
                }
                Filter::Owned(f) => f(direction, frame.clone()).await?,
            };
            match action {
                Action::Forward => {}
                Action::Replace(v) => {
                    dirty = true;
                    frame = v;
                }
                Action::Drop => return Ok(false),
                Action::Reply(v) => {
                    send(sender, &encode(&v)?).await?;
                    return Ok(false);
                }
            }
        }
        if let Some(hooks) = local {
            dirty |= hooks.install(&mut frame)?;
        }
        if dirty {
            line.clear();
            serde_json::to_writer(&mut *line, &frame)?;
            line.push(b'\n');
        }
        Ok(true)
    }
}

/// After the CLI exits, how long its stdout may stay silent before the
/// relay stops waiting for it to close.
const STDOUT_LINGER: std::time::Duration = std::time::Duration::from_millis(250);

/// Progress of the CLI-to-harness direction, for the wait after CLI exit.
#[derive(Default)]
struct Activity {
    frames: std::sync::atomic::AtomicU64,
    busy: std::sync::atomic::AtomicBool,
}

impl Activity {
    fn begin(&self) {
        self.busy.store(true, std::sync::atomic::Ordering::Release);
        self.frames.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    fn end(&self) {
        self.busy.store(false, std::sync::atomic::Ordering::Release);
    }
    fn frames(&self) -> u64 {
        self.frames.load(std::sync::atomic::Ordering::Acquire)
    }
    /// No line arrived since `seen` and none is being filtered or written.
    fn quiet_since(&self, seen: u64) -> bool {
        !self.busy.load(std::sync::atomic::Ordering::Acquire) && self.frames() == seen
    }
}

async fn send(out: &Mutex<Option<impl AsyncWrite + Unpin>>, line: &[u8]) -> io::Result<()> {
    let mut guard = out.lock().await;
    let Some(writer) = guard.as_mut() else {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "proxy input closed",
        ));
    };
    writer.write_all(line).await?;
    writer.flush().await
}

fn encode(value: &impl serde::Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

// Only callbacks we advertised belong to us. The harness can itself be an
// instance of this SDK using exactly the same hook_0, hook_1, ... identifiers.
struct LocalHooks<'a> {
    registry: &'a HookRegistry,
    config: Value,
    ids: HashMap<String, String>,
}

impl<'a> LocalHooks<'a> {
    fn new(registry: &'a HookRegistry) -> io::Result<Self> {
        let mut config = registry.initialize_config().unwrap_or_default();
        let mut ids = HashMap::new();
        for matcher in config.values_mut().flatten() {
            for id in &mut matcher.hook_callback_ids {
                let private = format!("proxy_{}", uuid::Uuid::new_v4());
                ids.insert(private.clone(), std::mem::replace(id, private));
            }
        }
        Ok(Self {
            registry,
            ids,
            config: serde_json::to_value(config)?,
        })
    }

    fn needs_install(&self, frame: &Value) -> bool {
        !self.ids.is_empty()
            && frame["type"] == "control_request"
            && frame["request"]["subtype"] == "initialize"
    }

    fn install(&self, frame: &mut Value) -> io::Result<bool> {
        if !self.needs_install(frame) {
            return Ok(false);
        }
        let hooks = &mut frame["request"]["hooks"];
        if hooks.is_null() {
            *hooks = serde_json::json!({});
        }
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid initialize hooks");
        let obj = hooks.as_object_mut().ok_or_else(invalid)?;
        for (event, entries) in self.config.as_object().ok_or_else(invalid)? {
            let list = obj.entry(event).or_insert_with(|| Value::Array(vec![]));
            list.as_array_mut()
                .ok_or_else(invalid)?
                .extend_from_slice(entries.as_array().ok_or_else(invalid)?);
        }
        Ok(true)
    }

    fn handle(
        &self,
        frame: &mut Value,
        pending: &mut HashMap<String, AbortHandle>,
        tasks: &mut JoinSet<(String, ControlResponse)>,
    ) -> io::Result<bool> {
        if self.ids.is_empty() {
            return Ok(false);
        }
        let Some(id) = frame["request_id"].as_str() else {
            return Ok(false);
        };
        if frame["type"] == "control_cancel_request" {
            if let Some(task) = pending.remove(id) {
                task.abort();
                return Ok(true);
            }
            return Ok(false);
        }
        if frame["type"] != "control_request" || frame["request"]["subtype"] != "hook_callback" {
            return Ok(false);
        }
        let Some(callback) = frame["request"]["callback_id"]
            .as_str()
            .and_then(|s| self.ids.get(s))
        else {
            return Ok(false);
        };
        if pending.contains_key(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate hook request id",
            ));
        }
        let id = id.to_owned();
        let input = frame["request"]["input"].take();
        let registry = self.registry.clone();
        let callback = callback.clone();
        pending.insert(
            id.clone(),
            tasks.spawn(async move {
                let response = match serde_json::from_value(input) {
                    Ok(payload) => match registry.dispatch(&callback, payload).await {
                        Some(output) => ControlResponse::success(&id, serde_json::json!(output)),
                        None => ControlResponse::error(&id, "unknown proxy callback"),
                    },
                    Err(_) => ControlResponse::error(&id, "invalid proxy hook input"),
                };
                (id, response)
            }),
        );
        Ok(true)
    }
}

fn stream_formats(args: &[OsString]) -> (bool, bool) {
    let mut input = false;
    let mut output = false;
    let mut args = args.iter().take_while(|arg| *arg != "--");
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        let (name, value) = arg
            .split_once('=')
            .map_or((arg, None), |(n, v)| (n, Some(v)));
        let target = match name {
            "--input-format" => &mut input,
            "--output-format" => &mut output,
            _ => continue,
        };
        *target = value.or_else(|| args.next()?.to_str()) == Some("stream-json");
    }
    (input, output)
}

fn check_target(binary: &Path) -> io::Result<()> {
    let this = env::current_exe()?.canonicalize()?;
    let check = |path: &Path| {
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            let exe = this.metadata()?;
            path.metadata()
                .is_ok_and(|m| (m.dev(), m.ino()) == (exe.dev(), exe.ino()))
        };
        #[cfg(not(unix))]
        let same = path.canonicalize().is_ok_and(|p| p == this);
        if same {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "recursive proxy target, set CLAUDE_PROXY_BIN to the real Claude Code executable",
            ))
        } else {
            Ok(())
        }
    };
    if binary.components().count() > 1 {
        return check(binary);
    }
    let name = binary.to_owned();
    #[cfg(windows)]
    let name = if name.extension().is_none() {
        name.with_extension("exe")
    } else {
        name
    };
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let path = dir.join(&name);
        if !path.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if path.metadata()?.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        return check(&path);
    }
    Ok(())
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}

async fn wait_child(child: &mut tokio::process::Child) -> io::Result<ExitStatus> {
    #[cfg(not(unix))]
    return child.wait().await;
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        let mut hup = signal(SignalKind::hangup())?;
        loop {
            let sig = tokio::select! {
                result = child.wait() => return result,
                _ = term.recv() => Signal::SIGTERM,
                _ = int.recv() => Signal::SIGINT,
                _ = hup.recv() => Signal::SIGHUP,
            };
            if let Some(pid) = child.id() {
                let _ = kill(Pid::from_raw(pid as i32), sig);
            }
        }
    }
}
