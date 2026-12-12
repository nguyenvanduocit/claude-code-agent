# claude-code-agent

[![CI](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/claude-code-agent.svg)](https://crates.io/crates/claude-code-agent) [![docs.rs](https://docs.rs/claude-code-agent/badge.svg)](https://docs.rs/claude-code-agent)

A Rust SDK for applications that supervise Claude Code. Keep a CLI session alive across turns, serve MCP tools from your Rust process, and follow a tool call from a subagent hook to its result. Track the CLI’s process tree alongside task progress to see which programs are still running and what resources they consume.

- **Supervise sessions.** Stream turns, cancel prompts, stop background tasks, and observe process exits even when a child still holds stdout open.
- **Trace subagents and Bash.** Register handlers for 35 hook event types on current CLIs. On Bash tool hooks, read `tool_input`, `tool_use_id` and, when supplied, `agent_id()`. Use task and run IDs to distinguish resumed work.
- **Measure processes.** Sample CPU, resident memory, I/O and supported network counters by PID. A subagent can share the CLI’s process, so a PID can cover several tasks. [Platform coverage](#observing-sessions-and-their-processes)
- **Reproduce failures.** Record JSONL sessions and replay turns locally. The test suite exercises hung CLIs, merged prompts, cancellation, inherited stdout and child-process cleanup. Live tests exercised hook denial, interrupts and loopback network accounting with Claude Code 2.1.341 and 2.1.345 on macOS. [Tests](https://github.com/nguyenvanduocit/claude-code-agent/tree/main/tests)

Install [Claude Code](https://code.claude.com/docs/en/overview). The SDK launches the selected executable unchanged. A successful stream-JSON handshake opens the session. `session.cli_version()` reports the version for diagnostics.

The API changes below are on `main` and postdate 0.12.0. To try them from Cargo, use `claude-code-agent = { git = "https://github.com/nguyenvanduocit/claude-code-agent", branch = "main" }`.

## Install

```toml
[dependencies]
claude-code-agent = "0.12.0"
tokio = { version = "1", features = ["full"] }
tokio-stream = "0.1"
```

Add `features = ["macros"]` to turn Rust functions into tools with `#[claude_tool]`.

## Quick start

```rust
use claude_code_agent::{Agent, AgentEvent, Initialize, Session, SessionOptions};
use tokio_stream::StreamExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let session = Session::spawn(SessionOptions::default(), Initialize::default()).await?;
    let agent = Agent::new(session.clone());

    let mut stream = agent.prompt("What files are in this directory?").await?;
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::Text(text) => print!("{text}"),
            AgentEvent::Done(result) => {
                println!("\ncost: ${:.4}", result.total_cost_usd.unwrap_or(0.0));
                break;
            }
            AgentEvent::Error(error) => anyhow::bail!(error),
            _ => {}
        }
    }
    session.close().await;
    Ok(())
}
```

`close()` waits for CLI shutdown and process cleanup. See [process supervision](#observing-sessions-and-their-processes).

## Signing in

Run `cargo run --example login` from a terminal or use the same options for sign-in and session startup.

```rust
use claude_code_agent::{Initialize, LoginMethod, Session, SessionOptions};

let options = SessionOptions::default();
let auth = options.auth();
if !auth.logged_in().await? {
    auth.login(LoginMethod::Default).await?;
}
let session = Session::spawn(options, Initialize::default()).await?;
```

`LoginMethod` also supports `ClaudeAi`, `Console` and `Sso`. The [CLI auth commands](https://code.claude.com/docs/en/cli-reference) handle the browser and credential storage. Status exposes only a boolean. Call `auth.logout().await?` explicitly to sign out of the selected profile, which may be shared by other sessions.

## Choosing the model and limits

Set these in `SessionOptions` before spawning:

| Option | What it does |
|---|---|
| `model`, `fallback_model` | Which model to use, and which to fall back to |
| `effort`, `thinking` | How hard the model thinks |
| `permission_mode` | `Default`, `AcceptEdits`, `BypassPermissions`, `Plan`, `DontAsk` or `Auto` |
| `max_turns`, `max_budget_usd` | Stop a prompt after this many turns or this much spend |
| `tools`, `allowed_tools`, `disallowed_tools`, `add_dirs` | Which tools Claude has and which folders it may use |
| `resume`, `fork_session`, `continue_conversation` | Continue an earlier conversation |
| `cwd`, `env`, `settings`, `setting_sources` | Working folder, environment and Claude Code settings |
| `persist_session: false` | Don't save the conversation to disk |
| `include_partial: true` | Receive text as it is typed, in small pieces |
| `extra_args` | Any other `claude` flag |

Change them mid-session with `set_model`, `set_effort` and `set_permission_mode`.

`session.set_system_prompt("Be concise").await?` retains the model selected at launch or by the latest acknowledged model change. Set `Initialize::system_prompt_snapshot` to `Some(false)` to apply changes on the next turn. Otherwise the CLI can retain its prompt snapshot until compaction. To change both values together, or recover after an interrupted model change, use `set_model_and_system_prompt`.

## Delivering startup settings

`Session::spawn` passes settings through `--settings`. On a CLI that supports startup settings over stdin (tested on 2.1.346), choose `SettingsDelivery::Initialize` to keep the inline JSON off the initial command line. A string in `SessionOptions::settings` names a JSON file relative to the session working directory.

```rust
use claude_code_agent::{Initialize, Session, SessionError, SessionOptions, SettingsDelivery};

async fn start() -> Result<Session, SessionError> {
    let opts = SessionOptions {
        settings: Some(serde_json::json!({"outputStyle": "concise"})),
        ..Default::default()
    };
    Session::spawn_with_settings_delivery(opts, Initialize::default(), SettingsDelivery::Initialize).await
}
```

The example uses `serde_json = "1"`. When the SDK sends startup settings through this handshake, it waits for `settings_applied: true`. A missing or negative acknowledgement closes the session and returns `SessionError::InitializeSettings`. Check `session.settings_applied()` for the acknowledgement and `session.get_settings().await?` for the effective configuration.

For later writes, call `session.update_settings_for(source, settings).await?`. The CLI validates the destination and values.

| Source | Accepted setting |
|---|---|
| `SettingsSource::LocalSettings` | `outputStyle` |
| `SettingsSource::UserSettings` | `effortLevel` |
| `SettingsSource::ProjectConfig` | `hasClaudeMdExternalIncludesApproved`, the user's explicit choice as the string `"true"` or `"false"` |

The existing `update_settings(local, settings)` selects local settings for `true` and user settings for `false`.

## What a prompt sends back

`agent.prompt(...)` returns a stream of `AgentEvent`s for that prompt:

| Event | Meaning |
|---|---|
| `Text`, `Thinking` | What Claude writes and thinks |
| `ToolUse` | Claude calls a tool |
| `ToolResult` | The tool's result; `structured` holds the full output, such as Bash's stdout and stderr |
| `Subagent` | An event from a subagent Claude started |
| `System`, `Other` | Everything else the CLI reports, such as retries and rate limits |
| `Done(TurnResult)` | Finished: the answer, cost, tokens and number of turns |
| `Error(TurnError)` | Failed; `kind` says why: `MaxTurns`, `MaxBudget`, `Api`, `Cancelled`, … |

On both `ResultMessage` and `TurnResult`, `five_hour_line_reached()` identifies the five-hour limit. For a failed turn, inspect `TurnError::result` when present. Use `unchecked_reason(index)` with an index into `permission_denials` to distinguish `NoCheckInSession`, `NoVerdict`, `NobodyToAsk` and `Other(&str)`. A missing reason or out-of-range index returns `None`. On a live permission request, `CanUseToolRequest::non_blocking()` tells the host whether the CLI has already moved on.

To get the answer as JSON, set `Initialize::json_schema`. The value arrives in `TurnResult::structured_output` (see `examples/structured_output.rs`).

Claude sometimes starts a new turn by itself, for example when a background command finishes. `agent.watch()` streams every turn, including those (see `examples/watch.rs`).

### Message timestamps

Pass `UserMessage::text("hello").with_timestamp("2026-11-20T07:03:32Z")` to `Agent::prompt_message`, `Session::send_prompt` or `Session::append`. On the matching `InboundMessage::User`, `created_at()` prefers the host time and falls back to the CLI time. JSONL recordings and replay preserve both `client_timestamp` and `timestamp`. The CLI manages the timestamps in its own transcript.

## Stopping a prompt

Drop the stream to cancel its prompt. A prompt still waiting in line is removed; a running one is stopped. Other prompts keep going.

- `session.interrupt()` stops whatever is running.
- `session.interrupt_all()` also removes every waiting prompt.
- `UserMessage::with_priority(Priority::Now)` stops the running prompt and starts yours right away.

## Adding to the conversation between prompts

Something the host did outside a prompt can go into the conversation without starting a turn. The model sees it on the next prompt, and a resumed session keeps it.

```rust
use claude_code_agent::{ToolCall, UserMessage};

// A tool call the host made itself, recorded as if the model had made it.
let call = ToolCall::new("toolu_page_1", "open_form", serde_json::json!({ "id": 7 }), r#"{"form":{"title":"Connect"}}"#);
session.append_tool_call(&call).await?;
// Any other message.
session.append(UserMessage::text("The merchant opened the connect form.")).await?;
```

Both wait until the CLI has taken the message in, and fail with `SessionError::Busy` while a turn runs. Give every call an id unique in the conversation: the CLI drops a `tool_result` whose id matches no `tool_use`, without an error. The CLI ends each appended message with an empty `result`, which an `Agent::watch` stream reports as `AgentEvent::Done`.

## Approving tools and hooks

Decide which tools Claude may use with `can_use_tool`, and react to what Claude does with hooks. Both are set before spawning:

```rust
use claude_code_agent::protocol::{HookEventKind, HookOutput, ToolDecision};
use claude_code_agent::{CanUseTool, HookRegistry, SessionOptions};

let mut hooks = HookRegistry::new();

// Block every Bash command
hooks.on(HookEventKind::PreToolUse, Some("Bash"), |_| async move {
    HookOutput::block("Bash is disabled")
});

// Give every subagent extra instructions
hooks.on(HookEventKind::SubagentStart, None, |_| async move {
    HookOutput::with_context(HookEventKind::SubagentStart, "Use at most 5 tool calls.")
});

let opts = SessionOptions {
    hooks,
    // Called whenever Claude Code would ask for permission
    can_use_tool: Some(CanUseTool::new(|req| async move {
        if req.tool_name == "Read" {
            ToolDecision::allow()
        } else {
            ToolDecision::deny(format!("{} is not allowed", req.tool_name))
        }
    })),
    ..Default::default()
};
```

`HookEventKind` has every Claude Code hook. These fire for Rust hooks: `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PostToolBatch`, `UserPromptSubmit`, `SessionStart`, `Stop`, `SubagentStart`, `SubagentStop`, `PreCompact`, `PostCompact` and `MessageDisplay`. Newer CLIs also deliver `Interrupt` (match `user`, `session`, or `system`) and `PreSkillShellCommand` (match the shell tool, then inspect `command_name()`). Return `HookOutput::deny_skill_shell_command(reason)` to refuse an inline shell command. On 2.1.345, callbacks can also read `model()` and `context_window_size()` when present. `CwdChanged` and `FileChanged` only reach shell hooks in your settings.

## Agent runtime

Enable `runtime` for scheduling, budgets, teams, checkpoints and staged edits. Enable `dashboard` to include the runtime and its read-only HTTP monitor. Both are off by default. The [offline dashboard demo](examples/runtime_dashboard.rs) prints a loopback URL and runs for 60 seconds. The [branching example](examples/runtime.rs) sends three real prompts through your authenticated CLI.

```sh
cargo run --features dashboard --example runtime_dashboard
cargo run --features runtime --example runtime
```

```rust,no_run
use claude_code_agent::{SessionOptions, runtime::{Budget, Config, Job, Runtime}};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config {
        concurrency: 2,
        capacity: 32,
        storage: Some("runtime.json".into()),
        budget: Budget { daily: Some(10_000_000), ..Default::default() },
        ..Default::default()
    };
    let options = SessionOptions {
        tools: Some(vec![]),
        record: Some("trace.jsonl".into()),
        ..Default::default()
    };
    let rt = Runtime::start(config, options).await?;
    let mut job = Job::new("Suggest three ways to test a bounded queue.");
    job.owner = "project-a".into();
    job.priority = 10;
    job.timeout = Duration::from_secs(120);
    job.cap = 500_000;
    let task = rt.submit(job).await?;
    println!("Task {}", task.id());
    let answer = task.join().await;
    rt.shutdown().await?;
    println!("{}", answer?.text);
    Ok(())
}
```

### Scheduling, budgets and recovery

- A single scheduler admits higher priorities first and equal priorities FIFO. A job's timeout includes `delay` and time in the queue. Use `pause(true)` to suspend dispatch. `run(job)` cancels on drop. A submitted task outlives its handle and supports explicit `cancel()`. Shutdown rejects new jobs, cancels queued work and drains running jobs.
- One dollar is 1,000,000 micro-USD. The scheduler reserves `Job::cap` before dispatch against the total, owner and UTC-day limits. It passes the cap to Claude Code and settles the CLI's reported cost, rounded up. A missing cost or failed, interrupted or cancelled active attempt conservatively retains the reservation. An unstarted job costs nothing. Reported costs can exceed estimates. These controls do not replace provider billing limits.
- `Router` picks a tier using the prompt length and budget headroom. Set `Job::complexity` to provide a hint or `Job::model` to pin a model. `run_checked` retries a rejected answer once with escalation. Use it for read-only tasks. Set `loop_limit` to stop consecutive identical tool calls. Detection occurs when the CLI reports the calls, so it cannot undo previous operations.
- `Config::storage` enables an exclusively locked JSON snapshot. The parent directory must exist. The file contains plaintext prompts, outputs, paths and scoped memory. Keep it private and outside any edited tree. Each transition rewrites the complete retained history. This backend suits bounded local workloads. Reopening it recovers pending jobs and makes completed results available through `rt.task(id)`. Running jobs and pending temporary workspaces become `Interrupted`. Check external effects before resubmitting. Reapply policy configuration at startup.
- Use `remember(scope, key, value)` and `recall(scope)` for explicit project memory. The host chooses which entries to put in prompts. `Runtime::with_executor` accepts an async function for a custom backend. Honor the routed model, working directory and cap, and report per-attempt cost. `Runtime::start` runs a fresh CLI per job.

### Sessions, teams and evaluation

| Goal | API |
| --- | --- |
| Fork without a Git worktree | `Job::new(text).branch(output.checkpoint()?)` or `Checkpoint::fork`. Forks share files. Use read-only tools for parallel exploration. |
| Revisit a turn | Load `Output::recording` using `replay::Recording::load`. Use zero-based `at_turn(i)`, `replay_from(i, false)` or `checkpoint(i)`. The latter needs an assistant UUID. |
| Preserve context | `ContextPolicy::maintain` checks CLI context usage and runs a compact turn with retention instructions at the threshold. Set `job.context` for automatic checks before a resumed prompt. |
| Transfer a task | `Handoff::from_output` packages the objective, result and next steps. `resume(false)` starts from that package. `resume(true)` also forks the saved transcript. |
| Coordinate roles | Add named roles to `Team` and run `Sequential`, `Parallel`, `Race`, `Debate`, `Consensus`, `Supervisor`, `Critic`, `MapReduce` or `Tournament`. Each role and round consumes a job reservation. |
| Exchange typed messages | Register a receiver per name with `Mailbox<T>`. `send` awaits capacity and returns an acknowledgement receiver. The consuming worker calls `Letter::acknowledge`. |
| Select a result | `rt.best_of(job, n, score)` selects the highest finite score, breaking ties by candidate order. Use `best_proposal` for file edits. |
| Compare models | `rt.evaluate(&cases, &models, runs, score)` reports mean score, completion count, cost, execution time and tokens. Failures contribute zero to the score. |

JSONL replay does not run tools. A live fork also requires the original persisted CLI transcript in the same project. A checkpoint without a message UUID follows the transcript tip. Transcript navigation does not restore files. Use a snapshot or reversible patch separately.

### Transactions, approvals and monitoring

```rust,no_run
use claude_code_agent::runtime::{Job, Runtime, Validation};
use std::time::Duration;

async fn reviewed_change(rt: &Runtime) -> anyhow::Result<()> {
    let tests = Validation {
        program: "cargo".into(),
        args: vec!["test".into(), "--locked".into()],
        timeout: Duration::from_secs(120),
    };
    let proposal = rt.propose("./project", Job::new("Fix the failing parser test"), &[tests]).await?;
    for change in proposal.patch.changes() {
        println!("{}", change.path.display());
    }
    // Commit only after host review. Dropping the proposal discards it.
    let committed = proposal.commit().await?;
    let _undo = committed.patch.inverse();
    Ok(())
}
```

`transaction` validates and commits directly. `best_proposal` validates independent copies and returns only the winning proposal. `Snapshot::diff` tracks bytes and permissions. `Patch::merge` accepts disjoint or identical edits and rejects competing edits to the same file. Commit checks the baseline, replaces individual files and attempts rollback on error. Multi-file commits are not crash-atomic. Exclude concurrent external writers during commit.

Staging copies regular files into a temporary directory and skips `.git`, `target` and `node_modules`. Symlinks and special files are rejected. Empty directories and validation artifacts are not included. Validation commands run without a shell. The working directory provides no sandbox. Absolute paths, external services, installed hooks and child processes can have effects beyond the copy.

`ApprovalQueue::new` gives the host a bounded operator inbox. Use `run_approved` before dispatch, `Proposal::approve` before commit, or `tool_handler()` for CLI tool permission prompts. A dropped or expired approval fails closed. The CLI only asks about tools requiring permission under its own rules.

`subscribe()` broadcasts task events. Use `metrics()` and `history()` to refresh after lag. With the dashboard feature, keep the handle returned by `rt.dashboard("127.0.0.1:0".parse()?).await?` alive. The page polls `/metrics` every two seconds. Local processes can see task IDs, phases, aggregate usage and charges. There are no prompts, outputs or task controls in the HTTP response.

## Observing sessions and their processes

Prefer `session.close().await` to wait for cleanup. Dropping the last handle also starts shutdown. Windows uses a job object. Unix signals tool process groups and checks newly orphaned processes for the session’s unique inherited marker. On macOS set `SessionOptions::track_shell_children` to `true` to track system commands such as `nohup /bin/sleep` even when macOS hides their environment. This option reserves [CLAUDE_CODE_SHELL_PREFIX](https://code.claude.com/docs/en/env-vars) and descriptor 9 for the session. Processes that discard all ownership markers can escape cleanup. For strict containment, run the CLI in a supervisor or container that owns the entire process tree.

`session.watch_state()` returns a Tokio watch receiver with `Running`, `Closing`, or `Exited { code }`. It retains the latest state for late subscribers. `session.watch_tasks()` streams Claude's task starts, progress, updates and terminal notifications, including between turns. Use `(session_id, task_id, run_id)` to distinguish executions of a resumed task. A start frame can supply `parent_task_id` for nested work. Pass the Claude task ID to `stop_task()` or `task_output()`.

`session.watch_children(interval)` reports when an OS descendant first appears, changes scheduling state, or disappears from the sampled tree. Short-lived and reparented children may escape observation. Claude can run multiple subagents inside one PID.

For a current resource snapshot, call `monitor.sample().await?`. For periodic updates:

```rust
use claude_code_agent::resources::ResourceOptions;
use std::time::Duration;
use tokio_stream::StreamExt;

let monitor = session.process_monitor(ResourceOptions { network: true, ..Default::default() });
let mut samples = Box::pin(monitor.track(Duration::from_secs(1))?);
while let Some(sample) = samples.next().await {
    let sample = sample?;
    if let Some(reason) = &sample.network_error { eprintln!("{reason}"); }
    for row in sample.processes {
        println!("{} {} cpu={:?}% rss={:?} disk={:?} net={:?}",
            row.process.pid, row.process.name, row.cpu_percent, row.memory_bytes, row.disk, row.network);
    }
}
```

The sampler includes the CLI PID and its visible descendants. Each counter can be switched off. CPU time is available on the first sample. CPU percentage requires two samples spaced at least `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` apart and can exceed 100% on multiple cores. Memory and I/O counters use bytes.

| Platform | Process I/O | Per-process network |
|---|---|---|
| macOS | Disk reads and writes | TCP and UDP totals reported by `nettop` |
| Linux | Disk reads and writes | `ss` (iproute2) counters for visible, uniquely owned active TCP sockets. Totals can fall when a socket closes |
| Windows | All process I/O | Sampling returns a network diagnostic and continues collecting the other counters |

A missing network row yields `None`. Network collection starts only when selected. Dropping a stream ends its sampling, and observers can outlive the session without keeping Claude alive.

## Tools written in Rust

With the `macros` feature, a Rust function becomes a tool Claude can call. It runs inside your program:

```rust
use claude_code_agent::{claude_tool, SdkMcpServer, SessionOptions};

/// Search files matching a glob pattern
#[claude_tool]
async fn search_files(pattern: String, max_results: u64) -> anyhow::Result<Vec<String>> {
    let found = glob::glob(&pattern)?.flatten().take(max_results as usize);
    Ok(found.map(|p| p.display().to_string()).collect())
}

let opts = SessionOptions {
    mcp_servers: vec![SdkMcpServer::new("files").tool(search_files_tool())],
    ..Default::default()
};
```

Claude sees the tool as `mcp__files__search_files`. The doc comment becomes its description, and the arguments are read from the call with serde. An `Err` is shown to Claude as a failed call. Your tools are allowed to run without asking.

Other MCP servers (stdio, HTTP or SSE) go in `Initialize::mcp_servers`. Replace runtime servers with `session.set_mcp_servers(...)`. To approve specific tools at registration, enable `SessionOptions::dynamic_mcp_permissions` and pass exact names.

```rust
let server = SdkMcpServer::new("docs")
    .resource("ui://docs/help", "text/plain", "Welcome")
    .tool(search_files_tool());
session.set_mcp_servers_with_permissions(
    vec![server], Default::default(), vec!["mcp__docs__search_files".into()],
).await?;
let result = session.mcp_call(
    "mcp__docs__search_files", serde_json::json!({"pattern": "src/*.rs", "max_results": 3}), Default::default(),
).await?;
let help = session.mcp_read_resource("docs", "ui://docs/help").await?;
```

Each replacement revokes the previous list. An explicit `can_use_tool` handler takes precedence. CLI denials and prompts requiring human interaction still apply. Direct host calls work with in-process and external servers without starting a turn. For a direct in-process call, `McpCall::check_permissions` requires a host handler and honors its input edits. External calls use the CLI’s permission path.

## Questions from the CLI

Sometimes Claude Code needs a decision from your user before it can go on. Without a handler it doesn't ask and picks a safe default. To ask your user yourself, list the questions your app can show and answer them in `on_user_dialog`:

```rust
use claude_code_agent::{Initialize, OnUserDialog, SessionOptions, UserDialogResponse};

let opts = SessionOptions {
    fallback_model: Some("claude-opus-4-8".into()),
    on_user_dialog: Some(OnUserDialog::new(|question| async move {
        match question.dialog_kind.as_str() {
            // Ask your user here; this example always retries
            "refusal_fallback_prompt" => UserDialogResponse::completed("retry_fallback"),
            _ => UserDialogResponse::cancelled(),
        }
    })),
    ..Default::default()
};
let init = Initialize {
    supported_dialog_kinds: Some(vec!["refusal_fallback_prompt".into()]),
    ..Default::default()
};
```

| Question | When Claude Code asks | Answers | With no handler |
|---|---|---|---|
| `refusal_fallback_prompt` | The model refused and `fallback_model` is set | `"retry_fallback"` tries the fallback model; `"edit_prompt"` stops | The prompt ends with the refusal |
| `auto_mode_server_fallback` | In auto mode, checking tool calls starts to cost extra API requests | `"continue"` pays and goes on; `"interrupt"` blocks the tool call | The checks run and are billed |
| `fable_overage_consent_prompt` | Your plan reached its Fable usage limit | See `question.payload`; an answer can turn on overage billing | Not asked |

`UserDialogResponse::cancelled()` means your user closed the question without choosing.

## Running many prompts at once

A `SessionPool` keeps `claude` processes warm and hands them out:

```rust
use claude_code_agent::{Agent, Checkout, PoolConfig, SessionPool};

let pool = SessionPool::new(PoolConfig { max_sessions: 4, ..Default::default() });
pool.warm(2).await; // start 2 processes now

let session = pool.acquire().await?; // waits while all 4 are in use
let mut stream = Agent::new(session.session.clone()).prompt("task one").await?;

// A session with its own model
let fast = pool.acquire_with(Checkout { model: Some("haiku".into()), ..Default::default() }).await?;
```

A session with a custom prompt or runtime MCP changes is retired before the next checkout. Dropping a reusable pooled session returns it. Before the next task gets it, its conversation is cleared and its model, effort and permission mode are reset. With `disable_slash_commands` the conversation cannot be cleared, so a used session is not handed out again.

## Testing without the CLI

Record a live session once, then replay it in tests with no process and no API cost:

```rust
let opts = SessionOptions { record: Some("hi.jsonl".into()), ..Default::default() };
// ... run the session ...
let session = claude_code_agent::replay::replay("hi.jsonl", SessionOptions::default()).await?;
```

## More

- **Compacting:** `claude_code_agent::compaction::compact(&agent, Some("keep file paths"))` shrinks the conversation to save context.
- **Images and documents:** send them as prompt content with `UserMessage::blocks`.
- **Tracing:** spans `claude.turn`, `claude.hook` and `claude.tool` work with any `tracing` subscriber.
- **CLI output:** `on_stderr` receives every line the CLI writes to stderr.
- **Code Mode.** `session.code_mode_active()` reports whether the latest turn advertises `REPL` or `Eval`. It returns `None` until a system init frame arrives. The SDK uses native tools when available and leaves CLI feature selection intact.

Runnable programs are in `examples/`. Run `cargo test --test integration_test native_session_controls -- --ignored` to exercise an installed CLI against a local model fixture without an account.

## Migration from 0.12.0

Remove the `code_mode` option and any binary patch or version error handling. Use `session.code_mode_active()` for detection and handle unsupported controls where they are called. Replace `set_system_prompt(model, prompt)` with `set_system_prompt(prompt)`.

## Development

Release: bump `version` in both `Cargo.toml` files (and the dependency on `claude-code-agent-macros`), push to `main`, then push the matching tag:

```sh
git tag -a v0.12.0 -m v0.12.0
git push origin v0.12.0
```

`.github/workflows/release.yml` runs the tests on Linux, macOS and Windows, then publishes both crates to crates.io. No token is stored; crates.io trusts the workflow directly.

After a Claude Code update, run `python3 -I scripts/cli-parity.py` to list new CLI flags and requests the SDK doesn't support yet. For AOT executables, pass `--sdk-types /path/to/sdk.d.ts` using the official Agent SDK declaration for the matching CLI release (e.g. SDK 0.3.345 for CLI 2.1.345). Deliberate gaps and their reasons are in `scripts/cli-parity-ignore.txt`.

Run `python3 -I scripts/upstream/audit.py 2.1.346 target/audit --compare` to compare the companion SDK declarations with the preceding published patch. Inspect `sdk.diff`, `hook-contracts.json`, `report.md` and `status` in the output directory. The audit checks startup settings, update destinations and selected result values, then runs offline CLI probes against the downloaded version. A clean report covers the checks listed in the report.

To read the CLI's own source, run `python3 -I scripts/decompile-claude.py`. For builds containing JS source, it unpacks the installed `claude` binary into `target/claude-src/<version>/`; `DESIGN.md` cites those files as `chunk-*.js:line`.

## License

MIT

The [daily compatibility workflow](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/upstream.yml) checks npm’s stable Claude Code release at 02:23 UTC. For a new CLI version or repository revision, it extracts the native Bun package, checks flags, hook names, control requests and user-message fields against Rust, and tests hooks and session controls against a localhost API fixture. GitHub Issues records review candidates and incomplete scans. The run summary includes the extraction counts and parity results. Only the report is uploaded.

To audit an exact release locally on macOS or Linux with Python 3, zstd, npm and Rust installed, run:

```sh
python3 -I scripts/upstream/audit.py 2.1.341 target/upstream-report
```

The extractor in `scripts/decompile-claude.py` includes the Bun module-table reader and text decoders. AOT builds can retain declarations and assets with zero bytes of entry source. In that case the audit records the limitation and checks the CLI through its public interface. The current declaration lookup pairs CLI 2.1.x with Agent SDK 0.3.x at the same patch number.
