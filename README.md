# claude-code-agent

[![CI](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/claude-code-agent.svg)](https://crates.io/crates/claude-code-agent) [![docs.rs](https://docs.rs/claude-code-agent/badge.svg)](https://docs.rs/claude-code-agent)

A Rust SDK for applications that supervise Claude Code. Keep a CLI session alive across turns, serve MCP tools from your Rust process, and follow a tool call from a subagent hook to its result. Track the CLI’s process tree alongside task progress to see which programs are still running and what resources they consume.

- **Supervise sessions.** Stream turns, cancel prompts, stop background tasks, and observe process exits even when a child still holds stdout open.
- **Trace subagents and Bash.** Register handlers for 35 hook event types on current CLIs. On Bash tool hooks, read `tool_input`, `tool_use_id` and, when supplied, `agent_id()`. Use task and run IDs to distinguish resumed work.
- **Measure processes.** Sample CPU, resident memory, I/O and supported network counters by PID. A subagent can share the CLI’s process, so a PID can cover several tasks. [Platform coverage](#observing-sessions-and-their-processes)
- **Reproduce failures.** Record JSONL sessions and replay turns locally. The test suite exercises hung CLIs, merged prompts, cancellation, inherited stdout and child-process cleanup. Live tests exercised hook denial, interrupts and loopback network accounting with Claude Code 2.1.341 and 2.1.345 on macOS. [Tests](https://github.com/nguyenvanduocit/claude-code-agent/tree/main/tests)

Install [Claude Code](https://code.claude.com/docs/en/overview). The SDK launches the selected executable unchanged. A successful stream-JSON handshake opens the session. `session.cli_version()` reports the version for diagnostics.

## Install

```toml
[dependencies]
claude-code-agent = "0.19"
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

## Proxy mode

Use `claude-proxy` as the Claude Code executable in a harness that launches
a local CLI. It still needs the real Claude Code installation. The harness
keeps its command line, working directory, environment and session protocol.
The proxy sends diagnostics to stderr and returns the CLI exit code.

```sh
cargo build --features proxy --bin claude-proxy
export CLAUDE_PROXY_BIN="$(command -v claude)"
export CLAUDE_PROXY_PLUGIN="$PWD/examples/proxy_plugin.py"
"$PWD/target/debug/claude-proxy" --version
```

Set the harness's executable path to the absolute path of
`target/debug/claude-proxy` (`SessionOptions::binary` in this SDK). If the
harness only runs `claude` from PATH, set `CLAUDE_PROXY_BIN` to the real
executable **before** adding a directory with a `claude` symlink to the
proxy. Without a plugin the launcher passes through directly.

| Invocation | Plugin sees |
|---|---|
| Both formats set to `stream-json` | Both directions, including initialize, permissions, MCP and cancellation |
| Only `--output-format stream-json` | CLI output only. Claude reads stdin directly |
| Terminal, text, JSON, version and help | Direct passthrough |

### External plugin

`CLAUDE_PROXY_PLUGIN` names one trusted executable, launched without a shell.
It can read prompts and tool results and change control decisions. The
[Python example](examples/proxy_plugin.py) logs only frame types. The proxy
starts one plugin per invocation on the first JSON frame. It writes one line
like `{"direction":"to_claude","frame":{"type":"user", ...}}` to plugin stdin.
The other direction is `to_harness`. Write and flush exactly one decision
on stdout before waiting for more input. Send logs to stderr.

| Decision | Effect |
|---|---|
| `{"action":"forward"}` | Forward the original bytes |
| `{"action":"replace","frame":{...}}` | Send the supplied JSON instead |
| `{"action":"drop"}` | Suppress the frame |
| `{"action":"reply","frame":{...}}` | Answer the sender directly in duplex mode while input is open |

Preserve request IDs when answering control requests. Dropping a required
response or waiting for another frame inside the plugin can stall the session.
An invalid decision or plugin failure stops the relay. Non-JSON lines pass
through unchanged.

### Rust hooks

Build [examples/proxy.rs](examples/proxy.rs) with
`cargo build --features proxy --example proxy` and point the harness at
`target/debug/examples/proxy`. It appends an instruction at initialization
and observes tool calls. Use `Proxy::intercept` for ordered async filters
and `Proxy::hooks` for the same typed `HookRegistry` used by sessions.
The proxy appends matchers to the harness's initialize request and handles
its own callbacks privately. Typed hooks need a harness that sends initialize
and keeps stdin open for replies. Use `Proxy::relay` to connect existing
Tokio streams without launching another process.

Use `intercept_ref(|_, frame| Box::pin(async move { ... }))` to borrow JSON
across an await. An owned filter may need a copy when another filter follows
or a previous filter edited the frame. The proxy serializes the final edit once,
after installing local hooks. Unchanged frames keep their original bytes.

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
| `include_tool_use_summaries: true` | Ask Claude Code for optional labels describing earlier tool calls |
| `include_partial: true` | Also receive text and thinking as they are written, as `TextDelta`/`ThinkingDelta` pieces before each whole block |
| `extra_args` | Any other `claude` flag |

Change them mid-session with `set_model`, `set_effort` and `set_permission_mode`.

`session.set_system_prompt("Be concise").await?` retains the model selected at launch or by the latest acknowledged model change. Set `Initialize::system_prompt_snapshot` to `Some(false)` to apply changes on the next turn. Otherwise the CLI can retain its prompt snapshot until compaction. To change both values together, or recover after an interrupted model change, use `set_model_and_system_prompt`.

For a common startup prompt, pass an `Initialize` with `system_prompt` or `append_system_prompt` to `SessionPool::with_initialize(config, init)` or `AccountManager::with_initialize(options, init)`. Each new child receives that configuration, including children created by `warm`.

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
| `ToolUseSummary { summary, preceding_tool_use_ids }` | Match a label to calls by ID. New calls or text may arrive before the label |
| `System`, `Other` | Everything else the CLI reports, such as retries and rate limits |
| `Done(TurnResult)` | Finished: the answer, cost, tokens and number of turns |
| `Error(TurnError)` | Failed; `kind` says why: `MaxTurns`, `MaxBudget`, `Api`, `Cancelled`, … |

On both `ResultMessage` and `TurnResult`, `five_hour_line_reached()` identifies the five-hour limit, and `usage_limit_reached()` a turn the API refused because the account's usage limit is reached. For a failed turn, inspect `TurnError::result` when present. Use `unchecked_reason(index)` with an index into `permission_denials` to distinguish `NoCheckInSession`, `NoVerdict`, `NobodyToAsk` and `Other(&str)`. A missing reason or out-of-range index returns `None`. On a live permission request, `CanUseToolRequest::non_blocking()` tells the host whether the CLI has already moved on.

To get the answer as JSON, set `Initialize::json_schema`. The value arrives in `TurnResult::structured_output` (see `examples/structured_output.rs`).

Claude sometimes starts a new turn by itself, for example when a background command finishes. `agent.watch()` streams every turn, including those (see `examples/watch.rs`).

### Talking to Claude while it works

A message sent with `Priority::Next` during a turn is taken in at the turn's next step. Add `with_quick_reply()` and Claude also answers it straight away, in one to three sentences and without tools, as `AgentEvent::QuickReply` (`message_uuid`, `text`). That message's own `prompt` stream and every `watch` stream yield it. Check `session.supports("quick_reply_v1")` first.

`session.side_question(&SideQuestion::new("How is it going?"))` asks beside the conversation: a model call that sees the conversation but runs no tools answers it, the turn carries on, and neither the question nor the `SideAnswer` enters the conversation. A refusal is `SessionError::ControlError` with `code` `side_question_busy` or `side_question_cancelled`. See `examples/quick_reply.rs`.

### Dictating a prompt

> **Private and unsupported.** This uses the transcription service behind Claude Code's own voice dictation, with the user's claude.ai login. Anthropic does not document it for other programs. It can stop working in any release, and using it outside Claude Code may put the account at risk.

Enable the `dictation` feature. The host records the sound and sends it as 16 kHz mono signed 16-bit PCM; the SDK never opens a microphone. The result is plain text to show, correct and send as an ordinary prompt.

```rust
use claude_code_agent::SessionOptions;
use claude_code_agent::dictation::{self, DictationOptions, Transcript};

let token = SessionOptions::default().auth().access_token().await?;
let (audio, mut transcripts) = dictation::connect(&token, DictationOptions::new("vi")).await?;
// While recording, from any task:  audio.send(chunk)?;  and at the end:  audio.finish();
while let Some(transcript) = transcripts.next().await {
    match transcript? {
        Transcript::Interim(text) => show_draft(&text),  // replaces the previous draft
        Transcript::Final(text) => prompt.push_str(&text),
    }
}
```

- `access_token()` reads the login the CLI stored and never renews or changes it. If it has expired, use the CLI once.
- The language is a hint. English (`en`) and Vietnamese (`vi`) were checked; the service does not reject a code it does not know.
- Building the feature needs a C compiler, for its TLS library. It trusts the certificates installed on the system.

`examples/dictation.rs` transcribes a WAV file.

### Messages from other sessions

Another Claude Code session on the machine can message yours (`SendMessage`), and Remote Control or a loop or schedule wakeup can start a turn the host did not ask for. `agent.watch()` reports each such prompt as `AgentEvent::IncomingPrompt` before its turn's events:

```rust
AgentEvent::IncomingPrompt(p) => match &p.peer {
    Some(peer) => println!("{} ({:?}) says: {}", peer.from_name.as_deref().unwrap_or(&peer.from), peer.from_mode, peer.body),
    None => println!("started by {:?}: {}", p.wakeup_source, p.content),
},
```

`content` is the text the model sees, wrapped in the CLI's envelope and instructions; `peer.body` is what the sender wrote; `origin` keeps the frame's `origin` object. A prompt sent with `Agent::prompt` or `Session::send_prompt` is never an `IncomingPrompt`. A session in another permission mode gets the message held until its user approves; the CLI announces that as `AgentEvent::PeerMessageHold` (`state` `Held`, with `hold_id`, `cause` and `can_deliver`), and the host answers:

```rust
session.decide_held_peer_message(&hold_id, HoldDecision::Deliver, None).await?; // or HoldDecision::Drop
session.set_peer_delivery(&PeerDelivery { shows_held_messages: Some(true), ..Default::default() }).await?;
```

The hold is later reported `Released` (an `IncomingPrompt` with the same uuid follows) or `Dropped`. A `prompt` stream carries no `PeerMessageHold`; it carries an `IncomingPrompt` only when the CLI merged that message into the stream's own turn. CLIs without the feature answer both requests with an error. `SessionOptions::messaging_socket_path` names the socket the CLI listens on, so the host knows the `uds:` address others send to (`examples/peer_messages.rs`). The frames behind this are in `tests/fixtures/peer`.

### Message timestamps

Pass `UserMessage::text("hello").with_timestamp("2026-11-20T07:03:32Z")` to `Agent::prompt_message`, `Session::send_prompt` or `Session::append`. On the matching `InboundMessage::User`, `created_at()` prefers the host time and falls back to the CLI time. JSONL recordings and replay preserve both `client_timestamp` and `timestamp`. The CLI manages the timestamps in its own transcript.

## Stopping a prompt

Drop the stream to cancel its prompt. A prompt still waiting in line is removed; a running one is stopped. Other prompts keep going.

- `session.interrupt()` stops whatever is running.
- `session.interrupt_all()` also removes every waiting prompt. It fails with code `unsupported_capability` if the CLI kept the queue.
- `session.interrupt_with_receipt()` says which queued prompts survive (`still_queued`) and which were put back (`put_back`).
- A `Priority::Next` prompt that the running turn has taken in is cancelled if that turn is interrupted. Build it with `.requeue_if_interrupted(window)` to have it run in its own turn instead, when the interrupt comes within `window` of the turn taking it in.
- `session.send_queued_now(uuid)` hands a waiting prompt to the model now without stopping background work (CLIs that list `interrupt_send_now_v1`).
- `CommandLifecycle::from_frame` reads where each prompt stands: queued, started, completed or cancelled.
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
- `Config::storage` enables a locked JSON snapshot with a sibling `.journal` file. The parent directory must exist. Keep both files private and outside edited trees. They contain plaintext prompts, outputs, paths and scoped memory. Each transition appends and syncs one journal entry. Startup, clean shutdown and pruning checkpoint the retained state and clear the journal. Older snapshots load automatically. Shut down before copying the snapshot or using an older SDK. After a crash keep the snapshot and journal together. Reopening it recovers pending jobs and makes completed results available through `rt.task(id)`. Running jobs and pending temporary workspaces become `Interrupted`. Check external effects before resubmitting. Reapply policy configuration at startup.
- `Config::retain` bounds the history: by default the newest 1024 completed records are kept, each with its prompt and output, and older ones are pruned in batches. Set it to `None` to retain all history, or call `rt.prune_completed(100).await?` to prune on your own schedule. Pruning removes old IDs from lookup and preserves active work, handles already issued, metrics and budget charges. It does not delete separate CLI recordings.
- Team role definitions belong in trusted configuration. The CLI executor appends `Job::append_system_prompt` to the system prompt. Custom executors should do the same. User input and prior answers remain in `Job::prompt`.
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
| Gate a change in CI | Save an `evaluate` report as JSON, then `regressions(&baseline, &current, Tolerance::default())` lists each model whose score, completion share or cost per run got worse than the tolerance. It compares means and is not a significance test. |

### Does a change make the answers better?

`evaluate` ranks models on the same prompt. An `Experiment` answers the wider question: run the same cases the current way and a changed way, and compare case by case.

```rust,no_run
use claude_code_agent::runtime::{judge, Case, Experiment, Runtime, Strategy, Team, Variant};

async fn compare(rt: &Runtime, cases: Vec<Case>, team: Team) -> anyhow::Result<()> {
    let report = Experiment::new(cases)
        .variant(Variant::model("claude-opus-5-5"))                 // a new model
        .variant(Variant::without("no-search", &["WebSearch"]))     // a tool or skill taken away
        .variant(Variant::fork_and_combine(                         // fork in two, then combine
            "two-ways",
            &["Solve it top-down.", "Solve it from the tests."],
            "Combine the two results into the best single answer.",
        ))
        .variant(Variant::team("reviewer-swapped", team.with_model("reviewer", "claude-opus-5-5")?, Strategy::Critic))
        .runs(3)
        .run(rt, judge(rt, Some("claude-opus-5-5".into()), "A good answer is correct and complete."))
        .await?;
    for (name, versus) in &report.versus {
        println!("{name}: {:?} {:+.2} {:?}, {}W/{}L, cost x{:.1}",
            versus.verdict, versus.mean_delta, versus.interval, versus.wins, versus.losses,
            versus.cost_ratio.unwrap_or(1.0));
    }
    Ok(())
}
```

| Question | How |
| --- | --- |
| Is a new model better on work we already did? | `Experiment::from_past(rt.past(200).await?)` turns past jobs into cases. Their stored outputs are the baseline, so only the variants run. `rt.past` returns prompts and outputs: treat it like the snapshot file. |
| Is it better in one position of a pipeline? | Compare `Variant::team(name, team, strategy)` with the same team after `team.with_model(role, model)`, or write the pipeline in `Variant::custom`. |
| What do we lose without a tool or skill? | `Variant::without(name, &["Bash"])` adds to `Job::disallowed_tools`; `Job::tools` replaces the built-in tool list. An entry is a tool name or a permission rule such as `Skill(review)`. |
| Does forking and combining pay off? | `Variant::fork_and_combine` runs one branch per approach side by side and a last job that combines them. Give the case's job a `branch` checkpoint to fork from that point. Its output carries the cost of every job, so `cost_ratio` shows the price. |

Each `Paired` result has wins, losses and ties per case, the mean score difference with a 95 % interval from resampling the cases, and a verdict: `Better` or `Worse` when the whole interval is on one side of zero, otherwise `Inconclusive`. Fewer than five cases are always `Inconclusive`. The interval covers the spread between cases; raise `runs` to steady each case's own score. The scorer is an async function of the case and the output. `judge` asks a model for a grade from 0 to 10, and is billed like any other job. Variants run one job after another, each under the runtime's budgets. Forked branches share the working directory, so use read-only tools.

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

## Multi-account management

Enable the optional `multi-account` feature. Use one manager per group of accounts authorized to share a workspace, CLI settings and conversation history. Generate each OAuth token with [Claude Code's `claude setup-token`](https://code.claude.com/docs/en/authentication) and supply it through your secret store. Keep account IDs non-sensitive. The manager passes the chosen token as `CLAUDE_CODE_OAUTH_TOKEN` and inherits only basic OS paths plus explicit `SessionOptions::env` settings. Avoid conflicting authentication settings, shared recordings and untrusted CLI binaries.

```rust,no_run
use claude_code_agent::{SessionOptions, multi_account::{AccountConfig, AccountManager, Limits}};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let manager = AccountManager::new(SessionOptions::default());
    manager.add(AccountConfig::new("a", "Primary", std::env::var("CLAUDE_ACCOUNT_A")?))?;
    manager.add(AccountConfig::new("b", "Backup", std::env::var("CLAUDE_ACCOUNT_B")?))?;
    manager.set_limits("a", Limits { concurrency: 2, queue: 16 })?;

    let mut chat = manager.conversation(Some("a"));
    let reply = chat.prompt("What is the capital of France?").await;
    manager.shutdown().await;
    println!("{}", reply?.result.unwrap_or_default());
    Ok(())
}
```

Use `manager.prompt(text)` for independent requests. Keep a `Conversation` for follow-ups. It holds a live CLI until dropped, expired or shut down. `chat.switch_to("b").await?` changes accounts explicitly. The SDK writes an `update_environment_variables` frame to stdin and waits for a matching successful `control_response` before sending another prompt. This requires CLI support. If the acknowledgement fails, start a new conversation. A host that runs its own `Session` can call `session.switch_account(token).await?` for the same in-place switch.

Set `AccountConfig::max_live_sessions` before registration to cap each pool's children, including probes and idle conversations. The default is the larger of four and the initial concurrency. A switch keeps the original pool slot until the conversation ends. `set_limits` adjusts active attempts and FIFO capacity independently. A full pool returns `Error::SessionLimit`. Drop unused conversations to release their slots before removing the account. Set `AccountConfig::idle_timeout` to expire parked conversations automatically. Expiry is off by default. An expired handle returns `Error::Interrupted` so the caller can explicitly start a new conversation.

### Loading accounts on demand

You can start with zero accounts. Install an async function with `set_account_provider`. It runs when the registry has no eligible account, including after a rate limit. The host receives the conversation ID, previous account ID, IDs already tried and the reason (`Unavailable`, `RateLimited` or `AuthenticationFailed`). Return a new account with a unique ID, `Ok(None)` when exhausted, or `Err(Error::Provider)` on a secret store failure. Successful registrations stay in memory until removed or the manager is dropped. Concurrent lookups recheck the registry after waiting. A prompt can request one initial account and one additional account for recovery. The callback can be cancelled and should enforce its own I/O timeout.

```rust,ignore
manager.set_account_provider(move |request| {
    let vault = vault.clone();
    async move {
        let seat = vault.next_account(request).await.map_err(|_| Error::Provider)?;
        Ok(seat.map(|s| AccountConfig::new(s.id, s.name, s.token)))
    }
})?;
```

With `CLAUDE_ACCOUNT_A` and `CLAUDE_ACCOUNT_B` set in the host, run either [pre-registered accounts](examples/multi_account.rs) or the [lazy provider](examples/account_provider.rs).

```sh
cargo run --features multi-account --example multi_account
cargo run --features multi-account --example account_provider
```

### Streaming a turn

`chat.prompt_with(text, |event| ...)` works like `prompt` and also hands every `AgentEvent` of the turn to the callback as it arrives, so a host can render text, thinking and tool calls live. When a rejected attempt is retried on another account, the retry's events follow the rejected attempt's in the same callback.

### `my-claude`: a terminal client on the pool

The `my-claude` binary is a full-screen terminal client for Claude Code that runs one conversation on the account pool and moves to another account when the current one is rate limited or its credential fails. List accounts in `~/.my-claude/accounts.json` (or the path in `MY_CLAUDE_ACCOUNTS`), each with a `token` or a `token_env` naming the variable that holds it:

```json
{"accounts": [
  {"id": "main", "name": "Main", "token_env": "CLAUDE_TOKEN_MAIN"},
  {"id": "backup", "token_env": "CLAUDE_TOKEN_BACKUP"}
]}
```

```sh
cargo run --features proxy,multi-account,tui --bin my-claude
```

Inside, `/accounts` lists the pool, `/switch <id>` changes account, `/usage <id>` reads its quota and `/help` shows the keys.

### Routing and monitoring

- Requests prefer their current account. New conversations consider availability, load, health and reported utilization. Each account has a bounded FIFO queue. Change `set_limits`, `enable` or `disable` at runtime. Disable before removing a busy account and let active work finish.
- On a rejected rate limit the account cools down until the server reset or retry deadline (60 seconds if missing). An explicit authentication rejection disables the account. Only a quota or authentication rejection before any reply or tool activity is retried. A retry sends the original text as a **new user turn** on a different account in the same CLI. History may include the prompt twice. Each ID is attempted at most once. With no replacement the caller receives `Error::Limited` or `Error::Authentication`, depending on the rejection.
- `list()` reports per-account attempts, tokens, health, cooldown and quota windows. A missing reading means unknown. `check(id).await` asks the CLI for experimental `get_usage` data without a model prompt. Run `monitor(interval)` to probe idle accounts sequentially until shutdown. Some accounts report no windows. Incoming rate-limit events also update readings. `subscribe()` delivers bounded Tokio broadcast events. Refresh the snapshot after lag. Enable the `claude_code_agent::multi_account` tracing target to observe transitions.
- Dropping a waiting request frees its queue position. Cancelling a turn or switch in flight discards the potentially ambiguous session. `shutdown().await` stops admission, wakes waiters, drains active work and closes retained CLIs. Use an application timeout for hung turns.
- Offline tests use a fake CLI. The ignored `live_switch` test uses `ACCOUNT_TEST_A` and `ACCOUNT_TEST_B`. Set `CHECK_ONLY=1` to test usage and the switch acknowledgement without sending model prompts.

## Observing sessions and their processes

Prefer `session.close().await` to wait for cleanup. Dropping the last handle also starts shutdown. Windows uses a job object. Unix signals tool process groups and checks newly orphaned processes for the session’s unique inherited marker. On macOS set `SessionOptions::track_shell_children` to `true` to track system commands such as `nohup /bin/sleep` even when macOS hides their environment. This option reserves [CLAUDE_CODE_SHELL_PREFIX](https://code.claude.com/docs/en/env-vars) and descriptor 9 for the session. Processes that discard all ownership markers can escape cleanup. For strict containment, run the CLI in a supervisor or container that owns the entire process tree.

`session.watch_state()` returns a Tokio watch receiver with `Running`, `Closing`, or `Exited { code }`. It retains the latest state for late subscribers. `session.watch_tasks()` streams Claude's task starts, progress, updates and terminal notifications, including between turns. Use `(session_id, task_id, run_id)` to distinguish executions of a resumed task. A start frame can supply `parent_task_id` for nested work. Pass the Claude task ID to `stop_task()` or `task_output()`.

`session.watch_children(interval)` reports when an OS descendant first appears, changes scheduling state, or disappears from the sampled tree. Short-lived and reparented children may escape observation. Claude can run multiple subagents inside one PID.

For observers that may fall behind, use `let mut frames = session.subscribe_bounded(256)`. When the buffer fills, the next frame disconnects that observer. Drain with `frames.recv().await` and check `frames.lagged()` after EOF. The limit counts frames, so large payloads can still use substantial memory. `session.subscribe()` and `Agent::watch()` retain every frame until consumed or dropped.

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

Each tick of `track` or `watch_children` reads the machine's whole process table, a few milliseconds with ~600 processes. Samplers that tick within 100 ms of each other share one read, so the cost does not grow with the number of sessions. An interval of 1 s suits most uses; intervals under 100 ms return the same table again. `network` starts `nettop` (macOS) or `ss` (Linux) on every sample, so keep its interval at a second or more.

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

Tools that come and go while the server runs go in `SdkMcpServer::tool_source`, a function called on every listing and call. They are listed after the static tools, a static tool wins a name both have, and `initialize` advertises `tools.listChanged`; sending `notifications/tools/list_changed` is up to your host. Source tools are not allowed in advance: allow the server (`mcp__<server>`) or decide in `can_use_tool`.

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

Every idle session is a live `claude` process. Set `PoolConfig::idle_timeout` to close a session that has waited that long for its next checkout; by default idle sessions stay until the pool is dropped.

A session with a custom prompt or runtime MCP changes is retired before the next checkout. Dropping a reusable pooled session returns it. Before the next task gets it, its conversation is cleared and its model, effort and permission mode are reset. With `disable_slash_commands` the conversation cannot be cleared, so a used session is not handed out again.

## Sleeping conversations

Every idle `Session` is a live `claude` process. A `DurableSession` keeps the conversation and lets the process go: after `idle` without a turn it closes the CLI, and the next prompt starts a new one with `--resume`. A CLI that died is replaced the same way.

```rust
use claude_code_agent::{DurableSession, Initialize, SessionOptions};
use std::time::Duration;

let chat = DurableSession::new(SessionOptions::default(), Initialize::default(), Some(Duration::from_secs(300)));
let mut stream = chat.prompt("hello").await?;        // starts the CLI
// ... five idle minutes later the process is gone ...
let mut stream = chat.prompt("still there?").await?; // resumes the conversation
```

- Call `chat.session().await?` for each use instead of keeping the `Session`: a kept handle fails with `Closed` after the next hibernation. `hibernate()` closes the process now, and fails with `Busy` during a turn.
- The CLI's transcript carries the conversation, so `persist_session` must stay on and the new process must see the same transcript directory. With `persist_session: false`, `hibernate()` returns `SessionError::NotResumable`.
- A model, effort, permission mode or system prompt changed on the live session, and MCP servers set at runtime, do not survive a wake. Put them in the launch options with `chat.update_options(|o| ...)`. The idle timer leaves a session with a runtime system prompt or runtime MCP servers running.
- With `record`, each later process writes to its own file (`hi.jsonl`, `hi.2.jsonl`, …).

`DurableSession::with_launcher` starts each process your way. Together with `Session::connect_io(output, input, exit, options, init)`, which runs a session over streams you opened yourself, the CLI can live behind SSH, a socket or a container's exec stream while hooks, permission handlers and in-process tools stay in your program. Such a session owns no process: `close()` closes the input and waits for `exit`, and ending the remote process tree is yours to do.

## Testing without the CLI

Record a live session once, then replay it in tests with no process and no API cost:

```rust
let opts = SessionOptions { record: Some("hi.jsonl".into()), ..Default::default() };
// ... run the session ...
let session = claude_code_agent::replay::replay("hi.jsonl", SessionOptions::default()).await?;
```

A plain replay plays the recorded frames and leaves your handlers alone. To run them against the recording, use `replay_with`:

```rust
use claude_code_agent::replay::{replay_with, ReplayOptions};

let how = ReplayOptions { controls: true, verify_prompts: true };
let session = replay_with("hi.jsonl", opts_with_the_same_hooks, how).await?;
```

- `controls` sends the recorded hook callbacks, permission requests and in-process MCP calls to the session again, in the recorded order, and waits for each answer. Register the same hooks in the same order as the recorded session. Handlers run for real, so their side effects happen again. The replay runs no CLI tools and restores no files.
- `verify_prompts` fails a turn whose prompt differs from the recorded one, with an error naming both, so a test notices when the host stops following the recording.

### A scripted CLI

Enable the `simulator` feature to write the CLI's side of a session as data, including the failures a recording rarely holds:

```rust
use claude_code_agent::simulator::{Fault, Script, Simulator, Turn};
use claude_code_agent::{Agent, Initialize, SessionOptions};

let sim = Simulator::new(Script::new()
    .turn(Turn::reply("hello"))
    .turn(Turn::new()
        .request(serde_json::json!({"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}}))
        .text("half an answer")
        .fault(Fault::Exit(1))));
let session = sim.connect(SessionOptions::default(), Initialize::default()).await?;
// ... drive the session ...
assert!(sim.report().violations.is_empty());
```

A turn can emit text and raw frames, ask the host a control request and wait for the answer, pause, or fail: `Hang`, `Stall`, `Exit(code)`, `Garbage` (a line that is not UTF-8), `Partial` (a frame cut short) and `Oversize(bytes)`. `sim.report()` returns the prompts received, the host's answer to each scripted request and every protocol violation. Run `cargo run --features simulator --example simulator` for a tour.

A script is JSON, so the same file drives the `claude-sim` binary, which stands in for `claude` under a harness in any language:

```sh
cargo build --features simulator --bin claude-sim
export CLAUDE_SIM_SCRIPT="$PWD/examples/sim_script.json"
export CLAUDE_SIM_REPORT="$PWD/target/sim-report.json"
export CLAUDE_SIM_STRICT=1   # exit code 3 when the harness broke the protocol
```

Point the harness's executable path at `target/debug/claude-sim` (`SessionOptions::binary` in this SDK). The simulator plays only its script: it runs no model and no tools. [PROTOCOL.md](PROTOCOL.md) describes the protocol and the rules the simulator checks.

## More

- **Compacting:** `claude_code_agent::compaction::compact(&agent, Some("keep file paths"))` shrinks the conversation to save context.
- **Images and documents:** send them as prompt content with `UserMessage::blocks`.
- **Tracing:** spans `claude.turn`, `claude.hook` and `claude.tool` work with any `tracing` subscriber.
- **CLI output:** `on_stderr` receives every line the CLI writes to stderr, up to its first 64 KiB.
- **Code Mode.** `session.code_mode_active()` reports whether the latest turn advertises `REPL` or `Eval`. It returns `None` until a system init frame arrives. The SDK uses native tools when available and leaves CLI feature selection intact.

Runnable programs are in `examples/`. Run `cargo test --test integration_test native_session_controls -- --ignored` to exercise an installed CLI against a local model fixture without an account.

## Migration from 0.16.0

With `include_partial: true`, `Text` and `Thinking` now always carry whole blocks, and the pieces written before them arrive as the new `TextDelta` and `ThinkingDelta`; render deltas as a draft and replace it with the whole block. `TurnResult` gained `user_message_uuids`, the prompts (`UserMessage::uuid`) a turn answered, so a host can tell which of its prompts a `result` ends. `Session::switch_account` switches a host's own `Session` to another account in place. `AgentEvent` and `TurnResult` are `non_exhaustive`, so existing matches keep compiling.

## Migration from 0.15.0

`AgentEvent` gained `IncomingPrompt` and `PeerMessageHold` (it is `non_exhaustive`, so a `_` arm already covers them). A `peer_message_hold` frame is now `AgentEvent::PeerMessageHold` instead of `AgentEvent::System`, and a `prompt` stream no longer yields it. A prompt written with `Session::send` instead of `send_prompt` is not tracked and shows up in `watch()` as an `IncomingPrompt`. `SessionOptions` gained `messaging_socket_path`; build it with `..Default::default()`.

## Migration from 0.12.0

Remove the `code_mode` option and any binary patch or version error handling. Use `session.code_mode_active()` for detection and handle unsupported controls where they are called. Replace `set_system_prompt(model, prompt)` with `set_system_prompt(prompt)`.

`SessionOptions`, `PoolConfig` and `runtime::Config` gained fields (`max_frame_bytes`, `idle_timeout`, `retain`): build them with `..Default::default()`. The runtime now keeps the newest 1024 completed records by default, so `rt.task(id)` returns `Missing` for older ones; set `Config::retain` to `None` to keep all. A stdout line over 256 MiB ends the session; raise or remove `SessionOptions::max_frame_bytes` if your frames are larger. A runtime journal written by 0.13.0 cannot be read by 0.12.0.

## Development

Release: bump `version` in both `Cargo.toml` files (and the dependency on `claude-code-agent-macros`), push to `main`, then push the matching tag:

```sh
git tag -a v0.17.1 -m v0.17.1
git push origin v0.17.1
```

`.github/workflows/release.yml` runs the tests on Linux, macOS and Windows, then creates the GitHub release. Publishing to crates.io is off; the workflow says how to turn it back on.

After a Claude Code update, run `python3 -I scripts/cli-parity.py` to list new CLI flags and requests the SDK doesn't support yet. For AOT executables, pass `--sdk-types /path/to/sdk.d.ts` using the official Agent SDK declaration for the matching CLI release (e.g. SDK 0.3.345 for CLI 2.1.345). Deliberate gaps and their reasons are in `scripts/cli-parity-ignore.txt`.

Run `python3 -I scripts/upstream/audit.py 2.1.346 target/audit --compare` to compare the companion SDK declarations with the preceding published patch. Inspect `sdk.diff`, `hook-contracts.json`, `report.md` and `status` in the output directory. The audit checks startup settings, update destinations and selected result values, then runs offline CLI probes against the downloaded version. A clean report covers the checks listed in the report.

[PROTOCOL.md](PROTOCOL.md) describes the stream-JSON protocol as the SDK speaks it; `tests/simulator.rs` drives the session with random scripts (`SIM_SEEDS=2000 cargo test --features simulator --test simulator random` runs more of them).

To read the CLI's own source, run `python3 -I scripts/decompile-claude.py`. For builds containing JS source, it unpacks the installed `claude` binary into `target/claude-src/<version>/`; `DESIGN.md` cites those files as `chunk-*.js:line`.

## License

MIT

The [daily compatibility workflow](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/upstream.yml) checks npm’s stable Claude Code release at 02:23 UTC. For a new CLI version or repository revision, it extracts the native Bun package, checks flags, hook names, control requests and user-message fields against Rust, and tests hooks and session controls against a localhost API fixture. GitHub Issues records review candidates and incomplete scans. The run summary includes the extraction counts and parity results. Only the report is uploaded.

To audit an exact release locally on macOS or Linux with Python 3, zstd, npm and Rust installed, run:

```sh
python3 -I scripts/upstream/audit.py 2.1.341 target/upstream-report
```

The extractor in `scripts/decompile-claude.py` includes the Bun module-table reader and text decoders. AOT builds can retain declarations and assets with zero bytes of entry source. In that case the audit records the limitation and checks the CLI through its public interface. The current declaration lookup pairs CLI 2.1.x with Agent SDK 0.3.x at the same patch number.
