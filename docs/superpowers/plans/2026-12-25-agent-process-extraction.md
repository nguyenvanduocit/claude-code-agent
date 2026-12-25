# `agent-process` Extraction Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move process spawning, tree ownership, pipes, line framing, close, detach and adopt out of `claude-code-agent` into a new crate, `agent-process`, and let the maintenance bot patch it.

**Architecture:** `agent-process` turns a `tokio::process::Command` (or caller streams) into a `Process`, and `Process::start` splits it into a `Supervisor` (exit watch, process tree, close, detach, `Drop`), a `LineWriter` and a `LineReader`. `claude-code-agent` keeps the Claude protocol (arguments, control requests, fanout, prompts in flight, `Detached`) and drives those three.

**Tech Stack:** Rust 1.100.1 toolchain, edition 2024, MSRV 1.88, tokio, nix (Unix), win32job and windows-sys (Windows).

**Spec:** `docs/superpowers/specs/2026-12-25-codex-agent-design.md`, section `agent-process`, milestone 0.

## Global Constraints

- `claude-code-agent` compiles after every step, including between two file saves: another project builds from this checkout as it is on disk. Follow "Publishing a change" below.
- `claude-code-agent`'s public API and the serialized shape of `Detached` stay unchanged.
- This is a move. Behaviour stays as it is, including behaviour that looks wrong (see Open items).
- No TDD. One new test (Task 1); the existing tests are the gate. Tests that move with their code do not count as new.
- On battery: focused `cargo check -p` and single test targets only. The full test run happens once, at the end, on mains power.
- Work on `main`, local commits, no push. No crates.io publish.
- The repository is public: no absolute local paths, personal names or private details in any file or commit message.
- New crate: `rust-version = "1.88"`, `edition = "2024"`, `#![deny(unsafe_code)]` (only `win_handles` allows it), `#![warn(missing_docs)]`, `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`.

## Publishing a change

Tasks 2 and 3 are prepared in a copy of the workspace and copied into the checkout once they compile. All commands run from the repository root.

```bash
rm -rf target/staging && mkdir -p target/staging
cp -R Cargo.toml Cargo.lock src tests examples claude-code-agent-macros target/staging/
[ -d crates ] && cp -R crates target/staging/
```

Edit the files under `target/staging/`. Check them with a separate target directory (sharing `target/` would let cargo mistake staging artifacts for the checkout's):

```bash
cargo check --offline --manifest-path target/staging/Cargo.toml --target-dir target/staging-target <selection>
```

Then copy the listed files back in one shell command: new files first, then edited files, deletions last. Before copying, `git status --short` must show nobody else's change in those files. A build that starts during the few milliseconds of that command can fail once; nothing stays broken. Remove `target/staging` and `target/staging-target` in Task 5.

## Review Focus

The spec allows almost no new tests, so each line is a check for the reviewer of the named task.

1. All `Session` handles dropped while a tool runs, with or without a Tokio runtime: the tool groups are read before stdin closes. In `SessionInner`, `supervisor` is declared **before** `writer`, because fields drop in declaration order (Task 3).
2. All handles dropped: the reader stops and every event stream ends, even if the CLI is still alive. Today this happens because dropping the `detach` sender completes `detach.wait_for` (`src/session.rs:2804`). `LineReader::next` must keep treating a dropped sender as a stop (Task 2).
3. The CLI exits while a tool keeps stdout or stderr open: the session still ends after 100 ms of stdout silence and 500 ms of stderr linger (Task 2).
4. Detach while a turn or a permission prompt is in flight: queued stdin is drained first, waiting requests are carried ahead of the unread bytes, and nothing signals the CLI afterwards (Task 3).
5. A spawn that fails half way (bad binary, bad record path, `CLAUDE_CODE_SHELL_PREFIX` already set with `track_shell_children`): no process is left, and the error is the same `SessionError::Io` with the same message (Task 3).

---

### Task 1: Pin detach and adopt, record the baseline

No test calls `detach` or `adopt` today, and they are the riskiest code to move.

**Files:**
- Modify: `tests/fake_cli.rs` (new function, and one call in `main` after `rt.block_on(close_ends_process_tree("eof_cli"));`)

- [ ] **Step 1: Add the test**

```rust
/// A detached CLI is adopted again: same process, and `close()` still ends it.
async fn detach_then_adopt_keeps_the_cli() {
    let session = Session::spawn(opts("idle_cli", &[]), Initialize::default()).await.expect("spawn idle cli");
    let pid = session.pid().expect("cli pid");
    let (detached, pipes) = session.detach().await.expect("detach");
    assert!(matches!(session.interrupt().await, Err(SessionError::Closed)));
    drop(session);
    let json = serde_json::to_value(&detached).expect("serialize");
    let mut keys: Vec<&str> = json.as_object().expect("object").keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, [
        "cli_version", "code_mode_active", "dynamic_grants", "initialize_response", "model",
        "next_request_id", "pid", "prompts", "retire", "session_id", "stdout",
    ]);
    let detached = serde_json::from_value(json).expect("deserialize");
    let adopted = Session::adopt(detached, pipes, opts("idle_cli", &[])).await.expect("adopt");
    assert_eq!(adopted.pid(), Some(pid));
    assert!(alive(pid));
    adopted.interrupt().await.expect("the adopted CLI answers");
    adopted.close().await;
    wait_for(|| (!alive(pid)).then_some(()));
}
```

Do not assert on `prompts` or on the exit code (Open items 2 and 3).

- [ ] **Step 2: Run it on the unchanged code**

Run: `cargo test --offline --test fake_cli`
Expected: PASS. A failure here is a finding about today's code: stop and report it.

- [ ] **Step 3: Record the Windows baseline**

Run: `cargo check --offline --target x86_64-pc-windows-gnu --all-targets --features simulator`
Expected: success. If the target or a crate is missing, say so in the report; Windows code is then checked only by CI after a push.

- [ ] **Step 4: Commit**

```bash
git add tests/fake_cli.rs
git commit -m "test: detach and adopt keep the CLI"
```

---

### Task 2: Create `agent-process`

The crate is added as a dependency and not yet used, so `claude-code-agent`'s code does not change. The duplicated code lives until Task 3.

**Files:**
- Create: `crates/agent-process/Cargo.toml`
- Create: `crates/agent-process/src/lib.rs` (re-exports, `ProcessState`, `ExitInfo`)
- Create: `crates/agent-process/src/spawn.rs` (`SpawnConfig`, `spawn`, `Process`, `adopt`, stderr drain)
- Create: `crates/agent-process/src/supervisor.rs` (watchdog, close, detach, `Drop`, group and tree teardown)
- Create: `crates/agent-process/src/lines.rs` (`LossyLines` and its test, `LineWriter`, `LineReader`)
- Create: `crates/agent-process/src/process_tree.rs`, `win_handles.rs`, `win_pipe.rs` (from `src/`)
- Modify: `Cargo.toml` (member `crates/agent-process`; dependency `agent-process = { version = "0.1.0", path = "crates/agent-process" }`)
- Modify: `Cargo.lock`

**Interfaces:**
- Produces, for Task 3:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState { Running, Closing, Exited { code: Option<i32> } }   // docs as on SessionState
#[derive(Debug, Clone)]
pub struct ExitInfo { pub code: Option<i32>, pub stderr: String }

pub type StderrSink = Arc<dyn Fn(&str) + Send + Sync>;
pub struct ShellMarkerEnv { pub prefix_env: &'static str, pub path_env: &'static str, pub file_prefix: &'static str }
pub struct SpawnConfig {
    pub scope_env: &'static str,               // orphan nonce variable
    pub env_cleared: bool,                     // `Command` cannot be asked this
    pub shell_marker: Option<ShellMarkerEnv>,  // used on macOS only
    pub on_stderr: Option<StderrSink>,
}
pub fn spawn(cmd: tokio::process::Command, cfg: SpawnConfig) -> std::io::Result<Process>;

#[cfg(unix)]    pub type Handover = [std::os::fd::OwnedFd; 3];            // stdin, stdout, stderr
#[cfg(windows)] pub type Handover = [std::os::windows::io::OwnedHandle; 4]; // stdin, stdout, stderr, process

#[cfg(unix)]
pub fn adopt(pid: i32, unread: Vec<u8>, pipes: Handover, on_stderr: Option<StderrSink>) -> std::io::Result<Process>;
#[cfg(windows)]
pub fn adopt(pid: i32, unread: Vec<u8>, pipes: Handover, job: Option<OwnedHandle>,
             on_stderr: Option<StderrSink>) -> std::io::Result<Process>;

impl Process {
    /// Caller streams: `connect_io`, replay, simulator.
    pub fn from_streams<R, W, E>(stdout: R, stdin: W, exit: E) -> Self
    where R: AsyncRead + Unpin + Send + 'static, W: AsyncWrite + Unpin + Send + 'static,
          E: Future<Output = Option<i32>> + Send + 'static;
    /// The streams are served by a task here: aborting it is what a signal is to a process.
    pub fn with_task(self, task: tokio::task::AbortHandle) -> Self;
    /// Spawns the writer and watchdog tasks. Needs a Tokio runtime.
    pub fn start(self, max_line: Option<usize>, close_grace: Duration) -> (Supervisor, LineWriter, LineReader);
}

#[derive(Debug, thiserror::Error)]
pub enum SendError { #[error("closed")] Closed, #[error("json: {0}")] Json(#[from] serde_json::Error) }

impl LineWriter {
    pub async fn send<T: Serialize>(&self, msg: &T) -> Result<(), SendError>;
    pub fn downgrade(&self) -> WeakLineWriter;
}
impl WeakLineWriter {   // does not keep stdin open
    /// `None` when the `LineWriter` is gone or closed.
    pub async fn send<T: Serialize>(&self, msg: &T) -> Option<Result<(), SendError>>;
}

pub enum Next { Line(String), Eof, Detached }
impl LineReader {
    pub async fn next(&mut self) -> std::io::Result<Next>;
    /// No read bytes are waiting in the buffer (the recorder flushes then).
    pub fn is_drained(&self) -> bool;
}

pub struct OutputEnded;
impl Supervisor {
    pub fn pid(&self) -> Option<i32>;
    pub fn state(&self) -> ProcessState;
    pub fn watch_state(&self) -> watch::Receiver<ProcessState>;
    pub async fn wait_exit(&self, timeout: Duration) -> Option<ExitInfo>;
    pub async fn close(&self, stdin: &LineWriter) -> Option<ExitInfo>;
    /// `None` for caller streams, and once taken.
    pub fn take_handover(&self) -> Option<Handover>;
    #[cfg(windows)] pub fn take_job(&self) -> Option<OwnedHandle>;
    /// Drains the writer, stops the reader, disarms every signal path; returns the unread bytes.
    pub async fn detach(&self, stdin: &LineWriter, grace: Duration) -> Result<Vec<u8>, OutputEnded>;
}
// Drop for Supervisor ends the tree and needs no runtime.
```

- [ ] **Step 1: Stage and write the manifest**

`version = "0.1.0"`, `license = "MIT"`, `repository` as in the root, a one-line `description`. Dependencies, at the versions the root uses: `tokio` (`rt`, `process`, `io-util`, `sync`, `time`, `fs`, `macros`, `net`), `serde`, `serde_json`, `thiserror`, `tracing`, `uuid` (`v4`), `sysinfo` (`system`, no default features); Unix `nix` (`signal`, `user`, `process`); Windows `win32job`, `windows-sys` (same three features). No new package enters the lockfile besides `agent-process`.

- [ ] **Step 2: Move the code into the crate**

| From | To | Note |
|---|---|---|
| `src/process_tree.rs` (whole, with its test) | `process_tree.rs`, private | `install(cmd, scope_env, env_cleared, shell_marker)` replaces `&SessionOptions`. "Prefix already set" reads `cmd.as_std().get_envs()` plus, unless `env_cleared`, the host env. The error text stays `track_shell_children requires an unused <prefix_env>` |
| `src/win_handles.rs`, `src/win_pipe.rs` | same names | Reword the `Session::detach` doc link |
| `session.rs:606-613` `ExitInfo`, `615-649` `Transport` | `lib.rs`, `Process` | |
| `847-917` piped stdio, `kill_on_drop(false)`, process group, marker, job, pipe copies, stderr task, exit and tail futures | `spawn` | Arguments and env (`773-846`) stay |
| `1016-1036` writer task, watchdog | `Process::start` | Watchdog sends `Exited` before awaiting the stderr tail. Writer queue holds 256 frames |
| `2251-2289` `Outbound`, budget (64 MiB), `ByteCount`, `enqueue` | `LineWriter` | |
| `2671-2758` `LossyLines`, `3164-3189` its test | `lines.rs` | |
| `2789-2825` next line, post-exit linger (100 ms), detach stop | `LineReader::next` | A `detach` sender that is set **or dropped** yields `Detached`, after sending the unread bytes |
| `2078-2167` `close_here` escalation, `wait_exit`, `signal_group` | `Supervisor::close` | Order: mark closing, read tool groups, drop handover, close stdin, wait, signal. Waiting for `reader_done` stays in the Claude crate |
| `1160-1196` writer drain, reader stop, disarm, abort writer and watchdog, mark closing | `Supervisor::detach` | Waiting for handlers and aborting the reader task stay in the Claude crate |
| `1231-1271`, `1302-1335` pipes from fds or handles, `waitpid` thread, stderr task | `adopt` | A plain thread, not the blocking pool. Thread name `agent-process-wait` |
| `2303-2365` `Drop` | `Drop for Supervisor` | Thread name `agent-process-cleanup` |
| `158-164` `mark_closing`, `2443-2551` `blocking`, `tool_groups`, `end_groups`, `drain_stderr`, `job_for`, `kill_tree` | `supervisor.rs`, `spawn.rs` | `end_groups` grace 2 s |
| Constants `166-179` (stderr tail 40 lines, 8 KiB kept, 64 KiB read, 500 ms; stdout 100 ms) | next to their users | `CLOSE_GRACE` arrives as `close_grace` |

Line numbers are of `src/` at the commit this plan was written on. Log messages move as they are; their tracing target becomes `agent_process::…`. Public items get rustdoc that says "process", not "session" or "Claude".

- [ ] **Step 3: Check in staging**

Run, each with the staging flags:
`cargo clippy -p agent-process --all-targets`, then the same with `--target x86_64-pc-windows-gnu`, then `cargo test -p agent-process`, then `cargo check --all-targets --features simulator,multi-account`.
Expected: no warnings; 2 tests pass (`reads_proc_stat_with_odd_comm`, `long_lines_are_cut_or_refused`); `claude-code-agent` still compiles.

- [ ] **Step 4: Publish and commit**

Copy `crates/`, then `Cargo.toml` and `Cargo.lock`.

Run: `cargo check --offline`
Expected: success.

```bash
git add crates/agent-process Cargo.toml Cargo.lock
git commit -m "feat: agent-process, the process layer as its own crate"
```

---

### Task 3: Switch `claude-code-agent` to `agent-process`

One publish: these files only compile together.

**Files:**
- Modify: `src/session.rs`, `src/lifecycle.rs`, `src/replay.rs:196-214`, `src/simulator.rs:352-369`, `src/lib.rs:109-142`, `Cargo.toml`, `Cargo.lock`, `DESIGN.md` (layout tree)
- Delete: `src/process_tree.rs`, `src/win_handles.rs`, `src/win_pipe.rs`

**Interfaces:**
- Consumes: everything Task 2 produces.
- `Session::start(process: agent_process::Process, opts, record)` and `pub(crate) Session::connect(process, ...)`.

- [ ] **Step 1: Keep the public names**

In `lifecycle.rs`, replace the `SessionState` enum with `pub use agent_process::ProcessState as SessionState;`. `DETACH_GRACE`, `DEFAULT_CONTROL_TIMEOUT`, `DetachedHandles`, `Detached`, `OnStderr` and `SessionError` stay defined where they are. Do not nest a crate type in `Detached`. Map `SendError` with a private function (`Closed` to `SessionError::Closed`, `Json` to `SessionError::Json`); a `From` impl would add to the public API.

- [ ] **Step 2: Rewire `session.rs`**

- `SessionInner` loses `stdin_tx`, `state`, `exit`, `pgid`, `task`, `marker`, `group_ended`, `job`, `handles`, `fds`, `detach`, `unread`, `writer_done`, `_tasks`, and its `Drop` impl. It gains, in this order, `supervisor: Supervisor`, `writer: LineWriter`, `reader: JoinHandle<()>`.
- `Responder` holds a `WeakLineWriter` instead of the sender and the byte budget. `write` keeps its two silent cases (gone, `Closed`) and warns on the rest.
- `spawn_with_settings_delivery` builds args and env, opens the record file, then calls `agent_process::spawn` with `scope_env: "CLAUDE_CODE_AGENT_PROCESS_SCOPE"`, `env_cleared: opts.clear_env`, and on macOS with `track_shell_children` the marker `{ prefix_env: "CLAUDE_CODE_SHELL_PREFIX", path_env: "CLAUDE_CODE_AGENT_FD", file_prefix: "claude-shell-" }`.
- `connect_io` uses `Process::from_streams`; replay and simulator add `.with_task(abort)`.
- `read_loop` takes the `LineReader`. `Next::Eof` and `Next::Detached` both end the loop; keep the warning for `InvalidData`, blank-line skipping, the `client_timestamp` injection and the record tee.
- `close_here` sets `closed`, calls `supervisor.close(&writer)`, then waits up to `CLOSE_GRACE` for `reader_done`.
- `detach` checks `Running`, takes the handover (same `NotDetachable` text when `None`), then `stop_driving`. That sets `closed`, waits for handlers, collects carried lines, calls `supervisor.detach(&writer, DETACH_GRACE)` (`OutputEnded` to `NotDetachable("the CLI's output ended")`), aborts the reader, and builds `Detached`. On Windows, take the job afterwards.
- `adopt` calls `agent_process::adopt(detached.pid, std::mem::take(&mut detached.stdout), ...)`, then `adopted`.

- [ ] **Step 3: Remove what moved**

Delete the three files, their `mod` lines and the moved items and test. In `Cargo.toml` drop `win32job` and `windows-sys`; keep `nix` (the proxy uses it) and `sysinfo` (lifecycle and resources use it). Update the `unsafe` comment in `lib.rs`: the crate has none left. Process-table sampling (`lifecycle.rs`, `resources.rs`) stays: nothing else needs it yet.

- [ ] **Step 4: Check in staging**

Run, each with the staging flags:
`cargo clippy --workspace --all-targets --features simulator,multi-account`, then the same with `--target x86_64-pc-windows-gnu`.
Expected: no warnings.
Run: `cargo test --test fake_cli`, then `cargo test --features simulator --test simulator --test hibernate`, then `cargo test --test replay_test`.
Expected: PASS with no change to any test file.

- [ ] **Step 5: Publish, check the public surface, commit**

Run: `cargo check --offline --features simulator,multi-account`
Then read `git diff -U0 -- src | rg '^[-+]\s*pub '`: the only public-item change is `SessionState` becoming a re-export with the same three variants.

```bash
git add -A src Cargo.toml Cargo.lock DESIGN.md
git commit -m "refactor: sessions run on agent-process"
```

---

### Task 4: Let the maintenance bot patch the new crate, and stop publishing

**Files:**
- Modify: `scripts/codex/candidate.py`, `.github/workflows/maintain.yml` (allow-list in the `release` job), `scripts/codex/fix.md`, `scripts/codex/review.md`, `.github/workflows/release.yml`

`scripts/codex/candidate.py` also fails today: it requires two lockfile entries at the main crate's version, and `claude-code-agent-macros` is at 0.17.1 while the main crate is at 0.17.2.

- [ ] **Step 1: Paths**

`candidate.py` allows `README.md` or `(crates/agent-process/)?(src|tests)/(?:[A-Za-z0-9_]+/)*[A-Za-z0-9_]+\.rs`. "Both implementation and regression tests" means at least one match under each of `(crates/agent-process/)?src/` and `(crates/agent-process/)?tests/`. Put the same pattern in the `maintain.yml` allow-list. `fix.md` and `review.md` name `crates/agent-process/src` and `crates/agent-process/tests` beside `src/` and `tests/`.

- [ ] **Step 2: Version bump**

Bump `claude-code-agent`; bump the macros crate (and its `=` pins) only when its version equals the old main version. Expect as many lockfile entries as crates bumped. `agent-process` keeps its own version: nothing publishes it.

- [ ] **Step 3: Run the script on a scratch copy**

Keep `repo=$PWD`. Clone the repository into a new temporary directory and, inside the clone, add a comment line to `crates/agent-process/src/lib.rs` and add a file `crates/agent-process/tests/probe.rs` holding one comment, then run `python3 -I "$repo/scripts/codex/candidate.py" ../candidate` there (the script stays outside the clone, so it is not part of the candidate).
Expected: `../candidate/candidate.patch` contains both files and the version file reads the next patch version of the main crate; `Cargo.lock` changed on one entry. Delete the temporary directory.

- [ ] **Step 4: Disable the crates.io publish**

In `release.yml`, add `if: false` to the `rust-lang/crates-io-auth-action` step and to the `Publish` step, under this comment:

```yaml
      # Publishing to crates.io is off: claude-code-agent depends on agent-process, which is not
      # published, and nothing is to be published for now. To turn it back on: publish agent-process
      # once by hand with an API token, set up Trusted Publishing for it, add it to the loop below
      # (before claude-code-agent), make the maintenance bot bump it when it patches it, and delete
      # both `if: false` lines.
```

The `github-release` job still runs, so change its step name to `Publish GitHub release notes`.

- [ ] **Step 5: Commit**

```bash
git add scripts/codex .github/workflows
git commit -m "ci: the maintenance bot patches agent-process; crates.io publish is off"
```

---

### Task 5: Full gate, on mains power

- [ ] **Step 1: Confirm mains power**, else leave this task open and say so.

- [ ] **Step 2: Run what CI runs**

```bash
export RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings"
cargo clippy --workspace --all-targets --all-features
cargo test --workspace
cargo test --workspace --features multi-account
cargo test --workspace --features runtime
cargo test --workspace --all-features
cargo doc --workspace --no-deps --all-features
cargo +1.88 check --locked --workspace --all-features --all-targets   # only if 1.88 is installed
```

Expected: all pass. Report any skipped line.

- [ ] **Step 3: Clean up**

Run: `rm -rf target/staging target/staging-target`, then `git status --short` and `git log --oneline -5`.
Expected: no change of this plan left uncommitted.

---

## Open items (not for the implementer to decide)

1. **Finishing milestone 0:** push, move downstream pins (their lockfiles gain `agent-process`), and restart a program that holds a live Claude session. The spec's "done" needs this restart.
2. **`Detached.prompts` looks always empty** (read in the code, not run): the reader task returns right after handing over its unread bytes and its cleanup clears the prompts in flight (`src/session.rs:2951`), before `stop_driving` snapshots them (`src/session.rs:1212`). An adopted session then reports `is_busy() == false` during a running turn. This plan preserves it; fixing it is a separate change.
3. **Exit code after adopt in one process:** the aborted watchdog drops tokio's child handle, so tokio's orphan reaper and the `waitpid` thread can both wait for the CLI. Across an `exec` there is no such reaper. Preserved as is.
