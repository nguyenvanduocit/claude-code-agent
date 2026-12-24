//! A scripted Claude Code CLI for tests — no real CLI, no API cost.
//!
//! A [`Script`] lists the turns the simulated CLI plays, one per prompt:
//! text, raw frames, control requests it sends to the host (hooks,
//! `can_use_tool`, `mcp_message`) and faults (a hang, an exit, a line that
//! is not UTF-8, a line cut short). A script is plain JSON, so a harness in
//! any language can drive the `claude-sim` binary with the same file.
//!
//! - In process: [`Simulator::connect`] returns a [`Session`] backed by the
//!   simulator instead of a subprocess.
//! - Over any byte stream: [`Simulator::serve`] speaks the protocol on a
//!   reader and a writer (a socket, a pipe, the binary's stdin and stdout).
//!
//! The simulator also checks what the host writes against the rules in
//! `PROTOCOL.md`; [`Simulator::report`] lists each [`Violation`], with the
//! prompts and control answers it received.
//!
//! ```rust,no_run
//! use claude_code_agent::simulator::{Fault, Script, Simulator, Turn};
//! use claude_code_agent::{Agent, Initialize, SessionOptions};
//!
//! # async fn demo() -> anyhow::Result<()> {
//! let sim = Simulator::new(Script::new()
//!     .turn(Turn::reply("hello"))
//!     .turn(Turn::new().text("half an answer").fault(Fault::Exit(1))));
//! let session = sim.connect(SessionOptions::default(), Initialize::default()).await?;
//! let _stream = Agent::new(session).prompt("hi").await?;
//! assert!(sim.report().violations.is_empty());
//! # Ok(()) }
//! ```
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, watch, Notify};

use crate::protocol::Initialize;
use crate::session::{Result, Session, SessionOptions, Transport};

/// What the simulated CLI does, as data. Deserializes from JSON; every
/// field is optional.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Script {
    /// Answer to `get_binary_version`.
    pub version: String,
    /// Session id on emitted frames.
    pub session_id: String,
    /// Payload of the answer to `initialize`.
    pub initialize: Value,
    /// Payload of the answer to a host control request, by `subtype`.
    /// A subtype not listed is answered with `{}`.
    pub controls: BTreeMap<String, Value>,
    /// Host control requests answered with an error, by `subtype`.
    pub control_errors: BTreeMap<String, String>,
    /// One turn per prompt, in order. The list is consumed across
    /// connections of one [`Simulator`], as a resumed CLI continues.
    pub turns: Vec<Turn>,
    /// Played for each prompt once `turns` is used up. `None` ends such a
    /// prompt with an `error_during_execution` result.
    pub fallback: Option<Turn>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            version: "0.0.0-sim".into(),
            session_id: "sim-session".into(),
            initialize: json!({}),
            controls: BTreeMap::new(),
            control_errors: BTreeMap::new(),
            turns: vec![],
            fallback: None,
        }
    }
}

impl Script {
    /// An empty script.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the turn played for the next prompt.
    #[must_use]
    pub fn turn(mut self, turn: Turn) -> Self {
        self.turns.push(turn);
        self
    }

    /// Answer every prompt past the scripted turns with `turn`.
    #[must_use]
    pub fn fallback(mut self, turn: Turn) -> Self {
        self.fallback = Some(turn);
        self
    }

    /// Answer the host control request `subtype` with `payload`.
    #[must_use]
    pub fn control(mut self, subtype: impl Into<String>, payload: Value) -> Self {
        self.controls.insert(subtype.into(), payload);
        self
    }

    /// Parse a JSON script.
    pub fn parse(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }
}

/// The frames of one turn.
///
/// In an emitted frame a string that is exactly `$uuid`, `$session_id` or
/// `$prompt` becomes the prompt's uuid, the session id or the prompt's text.
/// In a text step `$prompt` is replaced wherever it appears.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Turn {
    /// Emit a `system`/`init` frame first, as the CLI does for each turn.
    pub init: bool,
    /// Echo the prompt (`isReplay: true`) before the steps, as the CLI does
    /// under `--replay-user-messages`.
    pub echo: bool,
    /// What the turn does, in order. A turn whose steps end without a
    /// `result` or a fault gets a successful `result`.
    pub steps: Vec<Step>,
}

impl Default for Turn {
    fn default() -> Self {
        Self { init: true, echo: true, steps: vec![] }
    }
}

impl Turn {
    /// A turn with no steps: an echo and a successful empty result.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A turn that answers with `text`.
    #[must_use]
    pub fn reply(text: impl Into<String>) -> Self {
        Self::new().text(text)
    }

    /// Add a step.
    #[must_use]
    pub fn step(mut self, step: Step) -> Self {
        self.steps.push(step);
        self
    }

    /// Emit an assistant message with one text block.
    #[must_use]
    pub fn text(self, text: impl Into<String>) -> Self {
        self.step(Step::Text(text.into()))
    }

    /// Emit a frame as written.
    #[must_use]
    pub fn emit(self, frame: Value) -> Self {
        self.step(Step::Emit(frame))
    }

    /// Send a control request with this body and wait for the host's answer.
    #[must_use]
    pub fn request(self, body: Value) -> Self {
        self.step(Step::Request(body))
    }

    /// Wait before the next step.
    #[must_use]
    pub fn delay(self, delay: Duration) -> Self {
        self.step(Step::DelayMs(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)))
    }

    /// End the turn with a `result` holding these fields over the defaults.
    #[must_use]
    pub fn result(self, fields: Value) -> Self {
        self.step(Step::Result(fields))
    }

    /// Fail in the given way.
    #[must_use]
    pub fn fault(self, fault: Fault) -> Self {
        self.step(Step::Fault(fault))
    }
}

/// One action of a turn. In JSON: `{"text": "hi"}`, `{"delay_ms": 5}`,
/// `{"fault": "hang"}`, `{"fault": {"exit": 1}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// An assistant message with one text block.
    Text(String),
    /// A frame as written.
    Emit(Value),
    /// A stdout line as written; it need not be JSON.
    Raw(String),
    /// The body of a control request sent to the host (`hook_callback`,
    /// `can_use_tool`, `mcp_message`, …). The turn waits for the answer,
    /// which [`Report::responses`] keeps.
    Request(Value),
    /// A pause in milliseconds.
    DelayMs(u64),
    /// The `result` ending the turn: these fields over a successful default.
    Result(Value),
    /// A failure.
    Fault(Fault),
}

/// A way the simulated CLI fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    /// Stop answering; exit when stdin closes.
    Hang,
    /// Stop answering and stop reading stdin, as a wedged CLI does: the
    /// pipe fills, and only a signal ends the process. In process
    /// ([`Simulator::connect`]) the signal `close()` sends ends its task.
    Stall,
    /// Exit at once with this code, without a `result`.
    Exit(i32),
    /// Write a line that is not UTF-8, then go on.
    Garbage,
    /// Write the start of a frame without its newline, then exit with code 1.
    Partial,
    /// Write one frame of at least this many bytes, then go on.
    Oversize(usize),
}

/// One start of the simulated CLI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    /// The `--resume` id it was started with.
    pub resume: Option<String>,
}

/// A host frame that breaks a rule of `PROTOCOL.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Violation {
    /// The rule's name in `PROTOCOL.md`, e.g. `initialize-first`.
    pub rule: String,
    /// Line of the host's output, from 1; 0 for a rule checked at the end.
    pub line: usize,
    /// What was wrong.
    pub detail: String,
}

/// What a [`Simulator`] has seen so far.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// Every start of the simulated CLI.
    pub launches: Vec<Launch>,
    /// Every `user` frame received, in order.
    pub prompts: Vec<Value>,
    /// The `subtype` of every host control request, in order.
    pub requests: Vec<String>,
    /// The host's answer (`response` object) to each [`Step::Request`], in
    /// the order the answers arrived.
    pub responses: Vec<Value>,
    /// Scripted turns played, the fallback not counted.
    pub turns_played: usize,
    /// Host frames that broke the protocol.
    pub violations: Vec<Violation>,
}

struct Shared {
    script: Script,
    report: Mutex<Report>,
    /// Next scripted turn.
    cursor: AtomicUsize,
    next_request: AtomicUsize,
}

/// A scripted CLI. Cheap to clone; clones share the script position and
/// the report.
#[derive(Clone)]
pub struct Simulator(Arc<Shared>);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// State of one connection.
struct Conn<W> {
    out: tokio::sync::Mutex<W>,
    queue: Mutex<VecDeque<Value>>,
    queued: Notify,
    /// Uuid of the prompt whose turn runs.
    running: Mutex<Option<String>>,
    /// Bumped to interrupt the running turn.
    interrupt: watch::Sender<u64>,
    /// Control requests sent to the host and not answered yet.
    open: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    /// Requests withdrawn with `control_cancel_request`; a late answer is fine.
    withdrawn: Mutex<HashSet<String>>,
    eof: watch::Sender<bool>,
    stall: watch::Sender<bool>,
}

enum Flow {
    Next,
    Exit(i32),
}

impl Simulator {
    /// A simulator that plays `script`.
    #[must_use]
    pub fn new(script: Script) -> Self {
        Simulator(Arc::new(Shared {
            script,
            report: Mutex::new(Report::default()),
            cursor: AtomicUsize::new(0),
            next_request: AtomicUsize::new(0),
        }))
    }

    /// What the simulator has received so far.
    #[must_use]
    pub fn report(&self) -> Report {
        lock(&self.0.report).clone()
    }

    /// Record a start of the CLI. [`Simulator::connect`] does it itself;
    /// call it before [`Simulator::serve`] to see the launch in the report.
    pub fn launch(&self, resume: Option<String>) {
        lock(&self.0.report).launches.push(Launch { resume });
    }

    /// A [`Session`] run by this simulator instead of a subprocess. Each
    /// call is one start of the CLI; `opts.resume` is recorded in
    /// [`Report::launches`]. Hooks, permission handlers, in-process MCP
    /// servers and `record` in `opts` work as with a real CLI.
    pub async fn connect(&self, opts: SessionOptions, init: Initialize) -> Result<Session> {
        self.launch(opts.resume.clone());
        let record = crate::session::open_record(&opts).await?;
        let (host, cli) = tokio::io::duplex(1 << 16);
        let (host_out, host_in) = tokio::io::split(host);
        let (cli_in, cli_out) = tokio::io::split(cli);
        let sim = self.clone();
        let task = tokio::spawn(async move { sim.serve(cli_in, cli_out).await });
        let abort = task.abort_handle();
        let transport = Transport {
            stdin: Box::new(host_in),
            stdout: Box::new(host_out),
            exit: Box::pin(async move { task.await.ok() }),
            stderr_tail: Box::pin(async { String::new() }),
            pgid: None,
            task: Some(abort),
            #[cfg(unix)]
            marker: None,
            #[cfg(unix)]
            fds: None,
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            handles: None,
        };
        Session::connect(transport, opts, init, record, None).await
    }

    /// Speak the CLI's side of the protocol: read host frames from `input`,
    /// write CLI frames to `output`. Returns the exit code once `input`
    /// ends or a fault exits.
    pub async fn serve<R, W>(&self, input: R, output: W) -> i32
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let conn = Conn {
            out: tokio::sync::Mutex::new(output),
            queue: Mutex::new(VecDeque::new()),
            queued: Notify::new(),
            running: Mutex::new(None),
            interrupt: watch::channel(0).0,
            open: Mutex::new(HashMap::new()),
            withdrawn: Mutex::new(HashSet::new()),
            eof: watch::channel(false).0,
            stall: watch::channel(false).0,
        };
        let reader = self.read(&conn, input);
        let runner = self.run(&conn);
        tokio::pin!(reader, runner);
        let mut reading = true;
        let code = loop {
            tokio::select! {
                code = &mut runner => break code,
                () = &mut reader, if reading => reading = false,
            }
        };
        let open: Vec<String> = lock(&conn.open).drain().map(|(id, _)| id).collect();
        for id in open {
            self.violation("request-answered", 0, format!("control request `{id}` was never answered"));
        }
        code
    }

    fn violation(&self, rule: &str, line: usize, detail: impl Into<String>) {
        lock(&self.0.report).violations.push(Violation { rule: rule.into(), line, detail: detail.into() });
    }

    /// Read and answer host frames until stdin ends.
    async fn read<R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send>(&self, conn: &Conn<W>, input: R) {
        let mut input = BufReader::new(input);
        let mut stall = conn.stall.subscribe();
        let mut number = 0;
        let mut initialized = false;
        let mut request_ids = HashSet::new();
        let mut prompt_ids = HashSet::new();
        let mut bytes = vec![];
        loop {
            bytes.clear();
            let read = tokio::select! {
                biased;
                () = until(&mut stall) => std::future::pending().await,
                read = input.read_until(b'\n', &mut bytes) => read,
            };
            if !matches!(read, Ok(n) if n > 0) {
                break;
            }
            let line = String::from_utf8_lossy(&bytes);
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            number += 1;
            let frame = match serde_json::from_str::<Value>(line) {
                Ok(frame) if frame.is_object() && frame["type"].is_string() => frame,
                Ok(_) => {
                    self.violation("frame-json", number, "a frame is a JSON object with a string `type`");
                    continue;
                }
                Err(e) => {
                    self.violation("frame-json", number, format!("not JSON: {e}"));
                    continue;
                }
            };
            let kind = frame["type"].as_str().unwrap_or_default();
            let is_initialize = kind == "control_request" && frame["request"]["subtype"] == "initialize";
            if number == 1 && !is_initialize {
                self.violation("initialize-first", number, format!("the first frame is `{kind}`, not an initialize request"));
            }
            match kind {
                "control_request" => {
                    let id = frame["request_id"].as_str().unwrap_or_default();
                    let subtype = frame["request"]["subtype"].as_str();
                    if id.is_empty() {
                        self.violation("request-id", number, "a control request needs a non-empty string `request_id`");
                    } else if !request_ids.insert(id.to_owned()) {
                        self.violation("request-id", number, format!("request_id `{id}` was used before"));
                    }
                    let Some(subtype) = subtype else {
                        self.violation("request-subtype", number, "a control request needs a string `request.subtype`");
                        self.answer(conn, &frame["request_id"], Err("missing subtype".into())).await;
                        continue;
                    };
                    if is_initialize && std::mem::replace(&mut initialized, true) {
                        self.violation("initialize-once", number, "initialize was sent before");
                    }
                    lock(&self.0.report).requests.push(subtype.to_owned());
                    let reply = self.control(conn, subtype, &frame["request"]);
                    self.answer(conn, &frame["request_id"], reply).await;
                }
                "control_response" => {
                    let response = &frame["response"];
                    let id = response["request_id"].as_str().unwrap_or_default();
                    if !matches!(response["subtype"].as_str(), Some("success" | "error")) {
                        self.violation("response-subtype", number, "`response.subtype` is `success` or `error`");
                    }
                    let waiter = lock(&conn.open).remove(id);
                    match waiter {
                        Some(waiter) => {
                            lock(&self.0.report).responses.push(response.clone());
                            let _ = waiter.send(response.clone());
                        }
                        None if lock(&conn.withdrawn).contains(id) => {}
                        None => self.violation(
                            "response-match",
                            number,
                            format!("no open control request has the id `{id}`"),
                        ),
                    }
                }
                "user" => {
                    let message = &frame["message"];
                    if message["role"] != "user" || !(message["content"].is_string() || message["content"].is_array()) {
                        self.violation("user-shape", number, "`message` needs role `user` and a string or array `content`");
                    }
                    match &frame["uuid"] {
                        Value::Null => {}
                        Value::String(uuid) if prompt_ids.insert(uuid.clone()) => {}
                        Value::String(uuid) => self.violation("user-uuid", number, format!("uuid `{uuid}` was used before")),
                        _ => self.violation("user-uuid", number, "`uuid` is a string"),
                    }
                    lock(&self.0.report).prompts.push(frame.clone());
                    lock(&conn.queue).push_back(frame);
                    conn.queued.notify_one();
                }
                // Top-level frame with its own acknowledgement.
                "update_environment_variables" => {
                    self.answer(conn, &frame["request_id"], Ok(json!({}))).await;
                }
                _ => {}
            }
        }
        conn.eof.send_replace(true);
        conn.queued.notify_one();
    }

    /// The answer to a host control request.
    fn control<W>(&self, conn: &Conn<W>, subtype: &str, request: &Value) -> std::result::Result<Value, String> {
        let script = &self.0.script;
        if let Some(error) = script.control_errors.get(subtype) {
            return Err(error.clone());
        }
        let scripted = script.controls.get(subtype).cloned();
        match subtype {
            "initialize" => Ok(script.initialize.clone()),
            "get_binary_version" => Ok(scripted.unwrap_or_else(|| json!({ "version": script.version }))),
            "interrupt" => {
                let running = lock(&conn.running).clone();
                let only = request["for_user_message_uuids"].as_array();
                let hit = running.is_some_and(|uuid| only.is_none_or(|ids| ids.iter().any(|id| *id == *uuid)));
                if hit {
                    conn.interrupt.send_modify(|n| *n += 1);
                }
                let mut cancelled = vec![];
                if request["cancel_queued"] == true {
                    cancelled = lock(&conn.queue).drain(..).map(|prompt| prompt["uuid"].clone()).collect();
                }
                Ok(scripted.unwrap_or_else(|| json!({ "cancelled": cancelled })))
            }
            "cancel_async_message" => {
                let mut queue = lock(&conn.queue);
                let at = queue.iter().position(|prompt| prompt["uuid"] == request["message_uuid"]);
                if let Some(at) = at {
                    queue.remove(at);
                }
                Ok(scripted.unwrap_or_else(|| json!({ "cancelled": at.is_some() })))
            }
            _ => Ok(scripted.unwrap_or_else(|| json!({}))),
        }
    }

    async fn answer<W: AsyncWrite + Unpin + Send>(
        &self, conn: &Conn<W>, request_id: &Value, reply: std::result::Result<Value, String>,
    ) {
        let response = match reply {
            Ok(payload) => json!({ "subtype": "success", "request_id": request_id, "response": payload }),
            Err(error) => json!({ "subtype": "error", "request_id": request_id, "error": error }),
        };
        write(conn, json!({ "type": "control_response", "response": response }).to_string().as_bytes(), true).await;
    }

    /// Play one turn per queued prompt until stdin ends or a fault exits.
    async fn run<W: AsyncWrite + Unpin + Send>(&self, conn: &Conn<W>) -> i32 {
        let mut eof = conn.eof.subscribe();
        loop {
            let next = lock(&conn.queue).pop_front();
            let Some(prompt) = next else {
                if *eof.borrow() {
                    return 0;
                }
                tokio::select! {
                    () = conn.queued.notified() => {}
                    _ = eof.changed() => {}
                }
                continue;
            };
            let uuid = prompt["uuid"].as_str().map(str::to_owned);
            let mut interrupt = conn.interrupt.subscribe();
            interrupt.borrow_and_update();
            *lock(&conn.running) = uuid;
            let flow = tokio::select! {
                flow = self.play(conn, &prompt) => flow,
                _ = interrupt.changed() => {
                    self.withdraw(conn).await;
                    emit(conn, &json!({
                        "type": "result", "subtype": "error_during_execution", "is_error": true,
                        "session_id": self.0.script.session_id, "user_message_uuids": [prompt["uuid"]],
                    })).await;
                    Flow::Next
                }
            };
            *lock(&conn.running) = None;
            if let Flow::Exit(code) = flow {
                return code;
            }
        }
    }

    /// Take back the control requests of an interrupted turn.
    async fn withdraw<W: AsyncWrite + Unpin + Send>(&self, conn: &Conn<W>) {
        let open: Vec<String> = lock(&conn.open).drain().map(|(id, _)| id).collect();
        for id in open {
            emit(conn, &json!({ "type": "control_cancel_request", "request_id": id })).await;
            lock(&conn.withdrawn).insert(id);
        }
    }

    async fn play<W: AsyncWrite + Unpin + Send>(&self, conn: &Conn<W>, prompt: &Value) -> Flow {
        let script = &self.0.script;
        let uuid = &prompt["uuid"];
        // A context-only message joins the conversation without a turn.
        if prompt["shouldQuery"] == false {
            emit(conn, &json!({
                "type": "result", "subtype": "success", "is_error": false, "num_turns": 0,
                "session_id": script.session_id, "user_message_uuids": [uuid],
            })).await;
            return Flow::Next;
        }
        let at = self.0.cursor.fetch_add(1, Ordering::AcqRel);
        let turn = match script.turns.get(at) {
            Some(turn) => {
                lock(&self.0.report).turns_played += 1;
                turn
            }
            None => match &script.fallback {
                Some(turn) => turn,
                None => {
                    emit(conn, &json!({ "type": "user", "isReplay": true, "uuid": uuid, "message": prompt["message"] })).await;
                    emit(conn, &json!({
                        "type": "result", "subtype": "error_during_execution", "is_error": true,
                        "errors": ["simulator: no scripted turn left"],
                        "session_id": script.session_id, "user_message_uuids": [uuid],
                    })).await;
                    return Flow::Next;
                }
            },
        };
        let text = prompt_text(prompt);
        let fill = |frame: &Value| substitute(frame, uuid, &script.session_id, &text);
        if turn.init {
            emit(conn, &json!({
                "type": "system", "subtype": "init", "session_id": script.session_id,
                "model": "simulator", "claude_code_version": script.version, "tools": [],
            })).await;
        }
        if turn.echo {
            emit(conn, &json!({
                "type": "user", "isReplay": true, "uuid": uuid, "message": prompt["message"],
                "session_id": script.session_id,
            })).await;
        }
        let mut last_text = None;
        for step in &turn.steps {
            match step {
                Step::Text(said) => {
                    let said = said.replace("$prompt", &text);
                    emit(conn, &json!({
                        "type": "assistant", "session_id": script.session_id, "parent_tool_use_id": null,
                        "message": { "role": "assistant", "content": [{ "type": "text", "text": said }] },
                    })).await;
                    last_text = Some(said);
                }
                Step::Emit(frame) => emit(conn, &fill(frame)).await,
                Step::Raw(line) => write(conn, line.as_bytes(), true).await,
                Step::Request(body) => {
                    let id = format!("sim_{}", self.0.next_request.fetch_add(1, Ordering::Relaxed));
                    let (tx, rx) = oneshot::channel();
                    lock(&conn.open).insert(id.clone(), tx);
                    emit(conn, &json!({ "type": "control_request", "request_id": id, "request": fill(body) })).await;
                    let mut eof = conn.eof.subscribe();
                    tokio::select! {
                        _ = rx => {}
                        // Nobody is left to answer.
                        () = until(&mut eof) => return Flow::Exit(0),
                    }
                }
                Step::DelayMs(ms) => tokio::time::sleep(Duration::from_millis(*ms)).await,
                Step::Result(fields) => {
                    emit(conn, &self.result(uuid, last_text.as_deref(), &fill(fields))).await;
                    return Flow::Next;
                }
                Step::Fault(Fault::Hang) => {
                    let mut eof = conn.eof.subscribe();
                    until(&mut eof).await;
                    return Flow::Exit(0);
                }
                Step::Fault(Fault::Stall) => {
                    conn.stall.send_replace(true);
                    std::future::pending::<()>().await;
                }
                Step::Fault(Fault::Exit(code)) => return Flow::Exit(*code),
                Step::Fault(Fault::Garbage) => write(conn, b"\xff\xfe not utf-8", true).await,
                Step::Fault(Fault::Partial) => {
                    write(conn, br#"{"type":"assistant","message":{"role":"assis"#, false).await;
                    return Flow::Exit(1);
                }
                Step::Fault(Fault::Oversize(bytes)) => {
                    emit(conn, &json!({ "type": "simulator_padding", "data": "x".repeat(*bytes) })).await;
                }
            }
        }
        emit(conn, &self.result(uuid, last_text.as_deref(), &json!({}))).await;
        Flow::Next
    }

    fn result(&self, uuid: &Value, text: Option<&str>, fields: &Value) -> Value {
        let mut result = json!({
            "type": "result", "subtype": "success", "is_error": false, "result": text.unwrap_or_default(),
            "num_turns": 1, "total_cost_usd": 0.0, "session_id": self.0.script.session_id,
            "user_message_uuids": [uuid],
        });
        if let (Some(result), Some(fields)) = (result.as_object_mut(), fields.as_object()) {
            for (key, value) in fields {
                result.insert(key.clone(), value.clone());
            }
        }
        result
    }
}

/// Wait until the flag is set or its sender is gone.
async fn until(flag: &mut watch::Receiver<bool>) {
    let _ = flag.wait_for(|set| *set).await;
}

async fn emit<W: AsyncWrite + Unpin + Send>(conn: &Conn<W>, frame: &Value) {
    write(conn, frame.to_string().as_bytes(), true).await;
}

/// Write one line. A failed write means the host is gone; stdin's end
/// stops the simulator then.
async fn write<W: AsyncWrite + Unpin + Send>(conn: &Conn<W>, bytes: &[u8], newline: bool) {
    let mut out = conn.out.lock().await;
    let _ = out.write_all(bytes).await;
    if newline {
        let _ = out.write_all(b"\n").await;
    }
    let _ = out.flush().await;
}

/// The prompt's text: string content, or its text blocks joined.
fn prompt_text(prompt: &Value) -> String {
    match &prompt["message"]["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn substitute(frame: &Value, uuid: &Value, session_id: &str, prompt: &str) -> Value {
    match frame {
        Value::String(s) => match s.as_str() {
            "$uuid" => uuid.clone(),
            "$session_id" => session_id.into(),
            "$prompt" => prompt.into(),
            _ => frame.clone(),
        },
        Value::Array(items) => items.iter().map(|item| substitute(item, uuid, session_id, prompt)).collect(),
        Value::Object(fields) => Value::Object(
            fields.iter().map(|(key, value)| (key.clone(), substitute(value, uuid, session_id, prompt))).collect(),
        ),
        _ => frame.clone(),
    }
}
