# `codex-agent` Core Implementation Plan (Milestone 1)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A new crate `codex-agent` with generated protocol types, a core that drives `codex app-server`, chat turns with approvals, frame recording, and a fake app-server, proven by a real turn with `codex` and a mock model.

**Architecture:** A small generator turns the checked-in experimental schema into `src/protocol/`. The core is a pure message classifier and turn state machine, inside a shell that runs one reader task over `agent-process` and one task per server request. `Thread` and `Turn` are thin typed wrappers over that core.

**Tech Stack:** Rust 1.100.1 toolchain, edition 2024, MSRV 1.88, tokio, serde, `agent-process`.

**Spec:** `docs/superpowers/specs/2026-12-25-codex-agent-design.md`, milestone 1. Evidence: `docs/codex-research/` (`protocol.md` = P, `control.md` = C, `runtime.md` = R). Codex source paths below are in `openai/codex` at tag `rust-v0.179.0`, under `codex-rs/`.

## Global Constraints

- **Gate:** do not start until milestone 0's full test run has passed on mains power.
- `claude-code-agent` and `agent-process` compile after every step, including between two file saves: another project builds from this checkout. Use "Publishing a change" of the milestone 0 plan (`target/staging`) for anything that touches `agent-process`, the root `Cargo.toml` or `Cargo.lock`.
- `claude-code-agent`'s public API and the serialized shape of `Detached` stay unchanged.
- No dependency on any Codex crate.
- `rust-version = "1.88"`, `edition = "2024"`. In `[lints]`: `unsafe_code = "forbid"`; clippy `unwrap_used`, `expect_used`, `panic` = `"deny"`. This covers tests too.
- Never spend a real Codex login: every run of the real `codex` uses a scratch `CODEX_HOME` and `HOME`, a cleared environment and a mock model.
- No crates.io publish (`publish = false` on both new packages). Local commits on `main`, no push.
- The repository is public: no absolute local paths, personal names or private details in any file or commit message.
- No TDD. The only tests are the scenarios of Task 5.
- On battery: `cargo check -p` / `cargo clippy -p` only. Task 5's runs need mains power.

## Decisions

### Generator

- **Language and place:** Rust, a new package `crates/codex-schema-gen` (`publish = false`, depends on `serde_json` only). It runs by hand, never from a build script. Its output is checked in.
- **Inputs, both checked in under `crates/codex-agent/schema/`:**
  - `app-server.schema.json`: the file `codex_app_server_protocol.schemas.json` from `codex app-server generate-json-schema --experimental --out <dir>`. It holds v1 definitions at the top and v2 under `definitions.v2`; the generator flattens them (the only duplicate names, `AbsolutePathBuf` and `RequestId`, are equal apart from `$schema`).
  - `responses.json`: `{"client": {"<method>": "<ResponseType>"}, "server": {...}}`, because the schema maps a method to its params only.
  - `VERSION` (`0.179.0`) and `NOTICE` (the schema comes from openai/codex, Apache-2.0).
- **How the response table is obtained:** `codex-schema-gen table <common.rs>` reads the `client_request_definitions!` and `server_request_definitions!` blocks of `app-server-protocol/src/protocol/common.rs`. An entry is `Name => "method" { ... response: path::Type, }`; an entry without `=> "method"` takes the name with a lower-case first letter. Keep the last path segment without generics. Three aliases: `ThreadTurnsListPage` → `ThreadTurnsListResponse`, `ThreadItemsListPage` → `ThreadItemsListResponse`, `DynamicToolCallResult` → `DynamicToolCallResponse`. It fails when a schema method has no entry or names a type the schema lacks. Source methods missing from the schema are ignored.
- **Refresh without a checkout:** `scripts/codex-agent/refresh-schema.sh` needs no Codex source tree. It takes the version from `codex --version`, runs the schema export with a temporary `CODEX_HOME`, downloads that one `common.rs` with `curl -fsSL https://raw.githubusercontent.com/openai/codex/rust-v<version>/codex-rs/app-server-protocol/src/protocol/common.rs` (or reads `$CODEX_COMMON_RS`), runs `table` then `generate`, and writes `VERSION`. A build uses only the checked-in Rust.
- **Type rules.** The generator stops with an error, naming the definition, on any shape without a rule.

| Schema shape | Rust |
|---|---|
| object with `properties` | `#[non_exhaustive]` struct, `pub` fields, `#[serde(rename)]`, `pub fn new(<required fields>)`; never `deny_unknown_fields`; `additionalProperties: true` adds `#[serde(flatten)] extra` |
| object without `properties` | `BTreeMap<String, T>` when `additionalProperties` types the values, else an empty struct |
| `true` schema | `serde_json::Value` |
| `anyOf [X, null]`, `type: [t, "null"]` | nullability of X (table below), not a union |
| `allOf [$ref]` | the referenced type |
| string enum, or `oneOf` of string enums | unit variants + `Unknown(Value)` |
| unit strings mixed with one-key objects (`AskForApproval`, `CodexErrorInfo`) | externally tagged enum + `Unknown(Value)`; the `["string","object"]` branch of `CodexErrorInfo` is that `Unknown` |
| `oneOf` of objects told apart by `type`, `mode`, `kind`, `role`, `handlerType` | tagged enum of variant structs + `Unknown(Value)`; properties beside the `oneOf` are copied into every variant |
| `anyOf` of refs, primitives or distinct objects | variants tried in order + `Unknown(Value)`; a nested union that lands in its own `Unknown` counts as a miss |
| `anyOf` of objects inside one variant (`UserInput.image`/`audio`, `ThreadItem.imageGeneration`) | the alternatives' properties merged into that variant as optional |
| `DynamicToolCallResponse` | hand-written in `wire.rs` (its `anyOf` and `oneOf` overlap) |
| `RequestId` | hand-written `enum RequestId { Int(i64), Str(String) }` (JSON-RPC allows nothing else) |

- **`Unknown(raw)`:** every generated union decodes through a `Value`. An unknown tag, and also a known tag whose body does not decode, give `Unknown(raw)` and a `tracing::warn!` with the type name and serde error (never the value). It serializes back to `raw`.
- **Null versus absent:** one rule, no per-field list.

| Required | Accepts null | Field type |
|---|---|---|
| yes | no | `T` |
| yes | yes | `Option<T>`, always written |
| no | no | `Option<T>`, `None` is omitted |
| no | yes | `Nullable<T>` (`Absent` omitted, `Null` written, `Value(T)`) |

- A type that reaches itself other than through `Vec` or a map gets a `Box` on that field. Derive `Debug, Clone, PartialEq` plus serde (no `Eq`: there are floats). Rust keywords become raw identifiers. Output is sorted by name, formatted with `rustfmt`, headed `// @generated by codex-schema-gen. Do not edit.`, with `#![allow(clippy::large_enum_variant)]`.

### Timeouts and retries

- Default 60 s. 120 s: `thread/start`, `thread/resume`, `thread/fork`, `plugin/install`, `marketplace/add`, `marketplace/upgrade`. None: `command/exec`, `turn/interrupt`, `thread/sample`, `mcpServer/tool/call`, `userVerification/enroll`, `userVerification/verify`. Handshake 30 s. `close` grace 15 s (R §4).
- Code `-32001`: up to 5 attempts, waiting 100, 200, 400, 800 ms plus up to 50 % jitter. `thread/resume` whose message contains `is closing` retries on the same schedule. Nothing else is retried; a failed turn is never resubmitted.

### `Unsupported`

An error `-32600` is `Unsupported` only when its message contains ``unknown variant `<the method just sent>` ``. A bad enum value in params produces `unknown variant` too (P §9), so the bare prefix is not enough.

## Review Focus

1. A newer server sends a `turn/completed` this crate cannot decode: the turn ends with `Error::Decode`, never waits for ever (Task 4).
2. An approval request whose params do not decode, or a handler that panics: the request is declined, never accepted and never left unanswered (Task 4).
3. Every `Server`, `Thread` and `Turn` dropped while a command runs: process tree ends; `Inner` declares `supervisor` before `writer` (Task 3).
4. The server exits mid-turn: open items are reported, then `Error::Closed`; pending requests fail the same way; no stream hangs (Task 4, scenario `eof_mid_turn`).
5. A consumer that never reads `Events` or a `Turn`, or a handler that never returns: the reader task keeps draining stdout (Tasks 3 and 4).

---

## File Structure

```
crates/agent-process/src/            + spawn_scoped
crates/codex-schema-gen/src/         main.rs (commands), table.rs (common.rs -> responses.json),
                                     schema.rs (schema -> type model), emit.rs (model -> Rust)
crates/codex-agent/
  Cargo.toml
  schema/                            app-server.schema.json, responses.json, VERSION, NOTICE
  src/lib.rs                         exports
  src/protocol/                      generated: mod.rs, types.rs, methods.rs, notifications.rs, requests.rs
  src/wire.rs                        Nullable, OpenUnion, RequestId, DynamicToolCallResponse
  src/rpc.rs                         pure: classify a line, encode a frame
  src/error.rs                       Error, RpcError
  src/policy.rs                      pure: timeouts, retry, Unsupported, version, settings comparison
  src/options.rs                     ServerOptions
  src/server.rs                      Server, Events, reader task
  src/record.rs                      frames to JSONL
  src/handler.rs                     Handler, Verdict, dispatch and refusal bodies
  src/thread.rs                      Thread
  src/turn.rs                        Turn, TurnEvent, TurnOutcome, pure item tracking
  tests/scenarios.rs                 one main: scenarios against fake and real
  tests/support/{fake.rs,mock_model.rs}
scripts/codex-agent/refresh-schema.sh
```

---

### Task 1: A caller-known process nonce in `agent-process`

`spawn` makes the orphan nonce itself (`process_tree.rs`, `SessionMarker::install`) and `Command` is moved into it, so `codex-agent` cannot learn the value it must repeat in `shell_environment_policy.set`.

**Files:** Modify `crates/agent-process/src/spawn.rs`, `process_tree.rs`, `lib.rs`.

**Interfaces:**
- Produces: `pub fn spawn_scoped(cmd: tokio::process::Command, cfg: SpawnConfig, nonce: &str) -> std::io::Result<Process>`: as `spawn`, with `cfg.scope_env=nonce` as the marker. `nonce` must be new for each launch (documented). `spawn` and `SpawnConfig` are unchanged.

- [ ] **Step 1:** Stage. Move the body of `spawn` into a private `spawn_with(cmd, cfg, nonce: Option<&str>)`; give `SessionMarker::install` a `nonce: Option<&str>` parameter (`None` keeps the fresh UUID). Never take a value already present on the command: it could be a parent launch's.
- [ ] **Step 2:** `cargo check --offline -p agent-process -p claude-code-agent --all-targets` on the staging copy, then publish. Expected: success, no warnings.
- [ ] **Step 3:** Commit `feat(agent-process): spawn with a caller-known scope nonce`.

---

### Task 2: Generator, schema and generated protocol

**Files:** Create `crates/codex-schema-gen/`, `crates/codex-agent/{Cargo.toml,schema/,src/lib.rs,src/wire.rs,src/protocol/}`, `scripts/codex-agent/refresh-schema.sh`. Modify root `Cargo.toml` (two workspace members) and `Cargo.lock`.

**Interfaces (Produces):**

```rust
// wire.rs
pub enum Nullable<T> { Absent, Null, Value(T) }      // Default = Absent
impl<T> Nullable<T> { pub fn is_absent(&self) -> bool; pub fn value(&self) -> Option<&T> }
impl<T> From<T> for Nullable<T>;
pub trait OpenUnion { fn unknown(&self) -> Option<&serde_json::Value>; }
// protocol::methods
pub trait Method { type Params: serde::Serialize; type Response: serde::de::DeserializeOwned; const NAME: &'static str; }
pub struct ThreadStart;  // one per client method: "a/b_c" -> ABC
// protocol (notifications.rs, requests.rs)
pub enum ServerNotification { Error(ErrorNotification), /* ... */ Unknown { method: String, params: Value } }
pub enum ServerRequest { CommandExecutionRequestApproval(CommandExecutionRequestApprovalParams), /* ... */ Unknown { method: String, params: Value } }
impl ServerNotification { pub fn decode(method: &str, params: Value) -> Self; pub fn method(&self) -> &str; }
impl ServerRequest { pub fn decode(method: &str, params: Value) -> Self; pub fn method(&self) -> &str; }
impl ThreadItem { pub fn id(&self) -> Option<&str>; }   // also from Unknown's raw "id"
```

A method whose params schema is `null` has `Params = ()`; `anyOf [X, null]` gives `Option<X>`. Both omit `params` when they serialize to JSON `null`.

- [ ] **Step 1:** Create both packages complete (manifest and a compiling `lib.rs`/`main.rs`) before the root `Cargo.toml` names them. `codex-agent` dependencies: `agent-process` (path), `tokio`, `serde`, `serde_json`, `thiserror`, `tracing`, `uuid` (`v4`); Unix dev-dependency `nix`; dev `tokio` `full`, `anyhow`, `tempfile`.
- [ ] **Step 2:** Write `refresh-schema.sh` and `codex-schema-gen` (`table <common.rs>`, `generate`) to the rules above. There is no build script.
- [ ] **Step 3:** Run `scripts/codex-agent/refresh-schema.sh`. Expected: `responses.json` has 196 client and 10 server entries; `protocol/` is written. A second run leaves `git diff` empty.
- [ ] **Step 4:** `cargo clippy --offline -p codex-agent -p codex-schema-gen -- -D warnings`. Expected: success.
- [ ] **Step 5:** `rg -c "deny_unknown_fields" crates/codex-agent/src/protocol` prints nothing; `cargo check --offline -p claude-code-agent` succeeds. If a 1.88 toolchain is installed, `cargo +1.88 check --offline -p codex-agent`; otherwise report MSRV as unchecked.
- [ ] **Step 6:** Commit `feat(codex-agent): protocol types generated from the Codex 0.179.0 schema`.

---

### Task 3: Core: spawn, initialize, call, close, record

**Files:** Create `src/{rpc.rs,error.rs,policy.rs,options.rs,server.rs,record.rs}`.

**Interfaces:**
- Consumes: `Method`, `ServerNotification`, `agent_process::{spawn_scoped, SpawnConfig, Supervisor, LineWriter, WeakLineWriter, LineReader, Next, ExitInfo, StderrSink}`.
- Produces:

```rust
#[non_exhaustive]
pub struct ServerOptions {
    pub program: PathBuf,                   // "codex"
    pub args: Vec<OsString>,                // before `app-server`, e.g. -c overrides
    pub codex_home: Option<PathBuf>,        // None: the CLI's own default
    pub envs: Vec<(OsString, OsString)>,
    pub env_clear: bool,
    pub cwd: Option<PathBuf>,
    pub client_info: ClientInfo,            // codex-agent, crate version
    pub experimental_api: bool,             // true
    pub on_stderr: Option<agent_process::StderrSink>,
    pub record: Option<PathBuf>,
    pub close_grace: Duration,
}                                           // impl Default

pub enum Timeout { Default, After(Duration), Never }

#[derive(Clone)] pub struct Server;
impl Server {
    pub async fn spawn(options: ServerOptions) -> Result<(Server, Events), Error>;
    pub fn info(&self) -> &InitializeResponse;
    pub fn version(&self) -> Option<&str>;          // parsed from userAgent
    pub fn pid(&self) -> Option<i32>;
    pub async fn call<M: Method>(&self, params: M::Params) -> Result<M::Response, Error>;
    pub async fn call_with<M: Method>(&self, params: M::Params, timeout: Timeout) -> Result<M::Response, Error>;
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Error>;       // Null omits params
    pub async fn request_with(&self, method: &str, params: Value, timeout: Timeout) -> Result<Value, Error>;
    pub fn events(&self) -> Events;
    pub async fn close(&self) -> Option<ExitInfo>;
}
pub struct Events;  impl Events { pub async fn next(&mut self) -> Option<ServerNotification> }

#[non_exhaustive]
pub enum Error {
    Spawn(std::io::Error),
    Closed { exit: Option<ExitInfo> },
    Timeout { method: String, after: Duration },
    Unsupported { method: String },
    Rpc { method: String, error: RpcError },        // RpcError { code: i64, message: String, data: Option<Value> }
    Encode(serde_json::Error),
    Decode { method: String, source: serde_json::Error },
}
```

- [ ] **Step 1: Pure parts.** `rpc.rs`: `classify(line: &str) -> Option<Incoming>` by fields (`Response { id, result: Result<Value, RpcError> }`, `Request { id, method, params }`, `Notification { method, params }`), no `jsonrpc` field (P §2). `policy.rs`: the timeout table, retry schedule, `Unsupported` rule, `parse_version(user_agent)` (the text after the first `/`, up to a space).
- [ ] **Step 2: Spawn.** Command: `<program> <args...> -c shell_environment_policy.set.CODEX_AGENT_SCOPE="<nonce>" app-server --listen stdio://`, `CODEX_HOME` set when given; `spawn_scoped` with `scope_env = "CODEX_AGENT_SCOPE"`, `shell_marker: None`; `start(None, close_grace)` (no line limit: images arrive as base64). Document that a user's `shell_environment_policy.include_only` still removes the nonce, so macOS may then miss orphans.
- [ ] **Step 3: Reader and requests.** One reader task, holding only the shared routing state, never awaits a consumer or handler; every consumer queue is unbounded. It ends on `Eof`/`Detached`, fails pending requests with `Closed` and ends every stream. A line that does not classify is warned and skipped. Request ids are an `i64` counter; a dropped or timed-out call removes its entry.
- [ ] **Step 4: Handshake.** `initialize` with `capabilities.experimentalApi`, then the `initialized` notification. Warn when the version's `major.minor` differs from `schema/VERSION` (`include_str!`). The `Events` returned by `spawn` is subscribed before the first byte is read, so early `configWarning` is not lost.
- [ ] **Step 5: Typed calls.** `call` adds `approvalsReviewer: "user"` to `thread/start`, `thread/resume` and `thread/fork` when the field is absent. `turn/start` is left alone (it would override a thread's reviewer), and so is raw `request`.
- [ ] **Step 6: Record.** With `record` set, every frame in both directions becomes one line `{"tsMs":…,"dir":"in"|"out","frame":<object, or the raw string>}`, written by its own task, file mode 0600, flushed when its queue is empty. Document that the file holds prompts and command output. A write error warns once and stops recording.
- [ ] **Step 7:** `cargo clippy --offline -p codex-agent -- -D warnings`. Commit `feat(codex-agent): spawn, initialize, typed and raw requests, recording`.

---

### Task 4: Approvals, threads and turns

**Files:** Create `src/{handler.rs,thread.rs,turn.rs}`. Modify `server.rs`, `options.rs`, `policy.rs`.

**Interfaces (Produces):**

```rust
// ServerOptions gains: pub handler: Arc<dyn Handler>   (default declines everything)
pub enum Verdict<T> { Answer(T), Decline, Abstain }
pub type HandlerFuture<'a, T> = Pin<Box<dyn Future<Output = Verdict<T>> + Send + 'a>>;
pub trait Handler: Send + Sync + 'static {   // every method defaults to Decline
    fn command_approval(&self, id: RequestId, p: CommandExecutionRequestApprovalParams) -> HandlerFuture<'_, CommandExecutionApprovalDecision>;
    fn file_change_approval(&self, id: RequestId, p: FileChangeRequestApprovalParams) -> HandlerFuture<'_, FileChangeApprovalDecision>;
    fn permissions_approval(&self, id: RequestId, p: PermissionsRequestApprovalParams) -> HandlerFuture<'_, PermissionsRequestApprovalResponse>;
    fn other(&self, id: RequestId, request: ServerRequest) -> HandlerFuture<'_, Value>;   // the raw result
}

impl Server { pub async fn start_thread(&self, params: ThreadStartParams) -> Result<Thread, Error>; }
pub struct Thread;
impl Thread {
    pub fn id(&self) -> &str;
    pub fn settings(&self) -> &ThreadStartResponse;
    pub fn mismatches(&self) -> &[SettingMismatch];    // { field: &'static str, requested: Value, effective: Value }
    pub async fn start_turn(&self, input: Vec<UserInput>) -> Result<Turn, Error>;
    pub async fn start_turn_with(&self, params: TurnStartParams) -> Result<Turn, Error>;  // thread_id is set here
}
pub struct Turn;
impl Turn {
    pub fn id(&self) -> &str;
    pub fn thread_id(&self) -> &str;
    pub async fn next(&mut self) -> Option<Result<TurnEvent, Error>>;
    pub async fn outcome(self) -> Result<TurnOutcome, Error>;    // drains next()
}
pub enum TurnEvent { Notification(Box<ServerNotification>), Abandoned(Box<ThreadItem>), Completed(Box<TurnOutcome>) }
pub struct TurnOutcome {
    pub turn: protocol::Turn,                       // status and error
    pub items: Vec<ThreadItem>,                     // from item/*, in start order
    pub abandoned: Vec<String>,                     // ids never completed
    pub token_usage: Option<ThreadTokenUsage>,
}
impl TurnOutcome { pub fn final_text(&self) -> Option<&str> }   // last agentMessage
```

- [ ] **Step 1: Server requests.** Each runs in its own task, keyed by request id; `serverRequest/resolved` and server close abort it. Dispatch by method string. `Abstain` sends nothing (the turn waits; meant for shared connections, which arrive with milestone 4). `Decline`, a handler panic and params that do not decode all send the same refusal:

| Method | Refusal |
|---|---|
| `item/commandExecution/requestApproval`, `item/fileChange/requestApproval` | `{"decision":"decline"}` |
| `item/permissions/requestApproval` | `{"permissions":{},"scope":"turn"}` |
| `item/tool/requestUserInput` | `{"answers":{}}` |
| `mcpServer/elicitation/request` | `{"action":"decline","content":null,"_meta":null}` |
| everything else, unknown methods included | error `-32601` |

Unknown methods go to `other` too; its default declines. Every server is owned in this milestone, so "no handler" means decline.

- [ ] **Step 2: Routing.** Read `threadId` and `turnId` (or `turn.id`) from the raw params. `start_turn` subscribes to the thread **before** sending `turn/start`, so events that beat the response wait in the queue; `next` then keeps those of this turn id. Everything, including unknown child thread ids and events with no thread, also goes to `Events`. A `turn/start` during a running turn steers it (P §1 finding 6): document that the second `Turn` sees only events from then on.
- [ ] **Step 3: Turn state.** A pure tracker: `item/started` opens, `item/completed` replaces with the authoritative item, `thread/tokenUsage/updated` is kept. `turn/completed`, transport loss, or the thread being closed, archived, deleted or unsubscribed from (`Err(ThreadGone)`: Codex can drop `turn/completed` then) ends the turn (`idle` arrives earlier). At the end each open item yields `Abandoned`, then `Completed`, or `Err(Closed)` on loss. A `turn/completed` that fails to decode ends with `Err(Decode)` after the `Abandoned` events. `turn.items` from the server is ignored.
- [ ] **Step 4: Settings check.** After `thread/start`, compare the requested `model`, `approvalPolicy`, `approvalsReviewer`, `cwd` and `sandbox` (`read-only`/`workspace-write`/`danger-full-access` against `sandbox.type` `readOnly`/`workspaceWrite`/`dangerFullAccess`) with the response; warn and store differences.
- [ ] **Step 5:** `cargo clippy --offline -p codex-agent -- -D warnings`. Commit `feat(codex-agent): threads, turns and approvals`.

---

### Task 5: Scenarios against a fake app-server and the real `codex` (mains power)

**Files:** Create `tests/scenarios.rs` (`harness = false`), `tests/support/fake.rs`, `tests/support/mock_model.rs`. Modify `Cargo.toml` (`[[test]]`).

`scenarios.rs` re-runs its own executable as the fake (as the root `tests/fake_cli.rs` does): `ServerOptions.program` = `current_exe()`, the scenario name in `envs`; the fake ignores argv. With `CODEX_AGENT_REAL=1` it uses the installed `codex` and the mock model. The three shared scenarios run the **same assertion function** both ways; the fake's frames are built from the generated types wherever they can be.

| Scenario | Runs on | Asserts |
|---|---|---|
| `text_turn` | both | `Completed`, status completed, `final_text() == Some("done")`, at least one `item/agentMessage/delta`, no `Unknown` item, record file has `in` and `out` lines |
| `command_accepted` | both | a handler answering `Accept` is called once; the `commandExecution` item completes; `probe.txt` in the thread's cwd holds a non-empty nonce (real only) |
| `command_declined` | both | default handler; item status `declined`; `probe.txt` absent; turn still completes |
| `early_and_unknown` | fake | `item/started` and deltas sent before the `turn/start` response are delivered; an unknown item type and unknown method arrive as `Unknown`; a first `-32001` reply is retried; `serviceTier: Nullable::Null` arrives as `null` |
| `eof_mid_turn` | fake | fake exits after `item/started`: `Abandoned`, then `Err(Closed)`, then `None` |

**Mock model** (`std::net::TcpListener` on `127.0.0.1:0`, one thread per connection, `Connection: close`). It answers `POST …/responses` with `200`, `Content-Type: text/event-stream`, each event as `event: <type>\ndata: <json>\n\n`, and anything else with `404`. Shapes: `core/tests/common/responses.rs:850-962,1068-1078,1155-1163`.

- Command call (first request of a command scenario): `response.created {response:{id}}`; `response.output_item.done {item:{type:"function_call", call_id:"call-1", name:"exec_command", arguments:"{\"cmd\":\"printf %s \\\"$CODEX_AGENT_SCOPE\\\" > probe.txt\"}"}}`; `response.completed {response:{id, usage:{input_tokens:0, input_tokens_details:null, output_tokens:0, output_tokens_details:null, total_tokens:0}}}`.
- Text (a text scenario, or any request whose body contains `function_call_output`): `response.created`; `response.output_item.added {item:{type:"message", role:"assistant", id:"msg-1", content:[{type:"output_text", text:""}]}}`; `response.output_text.delta {delta:"done"}`; `response.output_item.done` with the same item and text `done`; `response.completed`.

**Isolation of the real run.** `env_clear = true`; `envs` = the caller's `PATH` only, plus `HOME` = a temp dir, `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` = a sink listener owned by the test, `NO_PROXY=127.0.0.1,localhost`; `codex_home` = a second temp dir. So no login, API key or access token is visible (`CODEX_ACCESS_TOKEN` would be honoured, R §6), and the keyring entry is keyed by the scratch home. `config.toml` there (shape: `app-server/tests/common/config.rs`):

```toml
model = "mock-model"
model_provider = "mock"
check_for_update_on_startup = false
cli_auth_credentials_store = "file"
[features]
plugins = false          # stops the startup git sync from github.com (P §7.12)
unified_exec = true
[analytics]
enabled = false
[otel]
metrics_exporter = "none"
[shell_environment_policy]
inherit = "core"         # drops the nonce unless the SDK restores it
[model_providers.mock]
name = "mock"
base_url = "http://127.0.0.1:<port>/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
supports_websockets = false
```

Thread params: `cwd` = a third temp dir, `approval_policy = untrusted`, `sandbox = workspace-write`. After the real run the sink must have **zero** connections, `mismatches()` is empty, and `kill -0 <pid>` fails after `close()`. The proxy sink proves this only for clients that honour proxy variables; machine-managed Codex config is still read by a release binary (R §9). State both in the report.

- [ ] **Step 1:** Write the mock model, the fake and the five scenarios. Every wait in the test has a 30 s deadline.
- [ ] **Step 2:** `cargo test --offline -p codex-agent --test scenarios`. Expected: 5 pass.
- [ ] **Step 3 (acceptance):** `CODEX_AGENT_REAL=1 cargo test --offline -p codex-agent --test scenarios -- --nocapture`. Expected: the three shared scenarios pass with `codex-cli 0.179.0`; the output prints the server version, the mock's request paths and `proxy connections: 0`. If the real server disagrees with the fake, fix the fake to match and record the difference.
- [ ] **Step 4:** `cargo clippy --offline -p codex-agent -p codex-schema-gen -p agent-process --all-targets -- -D warnings` and `cargo check --offline -p claude-code-agent --all-targets`. Expected: success.
- [ ] **Step 5:** Commit `test(codex-agent): scenarios against a fake app-server and the real binary`.

---

## Not in this milestone

Steer, interrupt, resume and fork wrappers, elicitation and user-input typing (milestone 2); extensions, accounts, history (3); detach, adopt, unix and ws transports, shared-connection default (4). All their methods are already reachable through `call`.

## Self-review against the spec

| Spec item | Where |
|---|---|
| Generator, types, `Unknown`, null versus absent | Task 2 |
| Connect, initialize, routing, buffering, child threads, answering every request, timeouts, retries | Tasks 3, 4 |
| `experimentalApi` default, reviewer sent, answer/decline/abstain, unknown request error | Tasks 3, 4 |
| Version warning, `Unsupported`, effective settings (after resume: milestone 2) | Tasks 3, 4 |
| Parity rows of milestone 1: spawn/close/drop, turn stream, content input (`UserInput`), approvals, fake app-server, record | Tasks 3, 4, 5 |
| Orphan nonce restored through `shell_environment_policy.set` | Tasks 1, 3, 5 |
