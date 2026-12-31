# claude-code-agent

![claude-code-agent: a Rust SDK for supervising Claude Code sessions, subagents and processes](docs/assets/social-preview.png)

[![CI](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/claude-code-agent.svg)](https://crates.io/crates/claude-code-agent) [![docs.rs](https://docs.rs/claude-code-agent/badge.svg)](https://docs.rs/claude-code-agent)

A Rust SDK for applications that run and supervise Claude Code: desktop apps, servers, bots and test harnesses. It drives the `claude` CLI you already have installed, and keeps the session, its permissions and its processes under your program's control.

- **Persistent sessions.** One CLI process serves many turns. Stream events, queue or cancel prompts, and resume a conversation after its process is gone.
- **Hooks and permissions in Rust.** Async closures approve or block tool calls, for the main thread and for subagents. All 35 hook event types are typed; [some do not reach Rust handlers](#hooks).
- **Tools in your process.** `#[claude_tool]` turns a Rust function into a tool Claude can call, with no separate MCP server to run.
- **Process telemetry.** Sample CPU, memory, I/O and network by PID for the CLI and its visible descendants, on the [platforms that support it](#platform-coverage). Closing a session also ends the processes it left running.
- **Tests without the CLI.** Replay a recorded session, or script a fake CLI that hangs, exits or sends garbage.

## Install

You need [Claude Code](https://code.claude.com/docs/en/overview) installed and Rust 1.88 or newer.

```toml
[dependencies]
claude-code-agent = { git = "https://github.com/nguyenvanduocit/claude-code-agent", tag = "v0.19.0" }
tokio = { version = "1", features = ["full"] }
tokio-stream = "0.1"
anyhow = "1"
```

This README describes 0.19. Releases after 0.17.1 are on GitHub only, so `claude-code-agent = "0.17"` from crates.io lacks some of what follows.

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

Not signed in to Claude Code yet? See [Signing in](#signing-in). The runnable programs in [examples/](https://github.com/nguyenvanduocit/claude-code-agent/tree/main/examples) start with `cargo run --example hello`.

### Which type to start from

| You want to | Use |
|---|---|
| Hold one conversation | `Session` and `Agent`, as above |
| Keep many conversations without a process for each | [`DurableSession`](#sleeping-conversations) |
| Run many independent prompts at once | [`SessionPool`](#running-many-prompts-at-once) |
| Queue jobs with budgets, retries, teams or file transactions | [`Runtime`](#agent-runtime) |
| Spread work over several accounts | [`AccountManager`](#multiple-accounts) |
| Change what an existing harness and the CLI say to each other | [`Proxy`](#proxy-mode) |

### Cargo features

All features are off by default.

| Feature | Adds |
|---|---|
| `macros` | `#[claude_tool]`, for [tools written in Rust](#tools-written-in-rust) |
| `simulator` | A [scripted CLI](#a-scripted-cli) for tests, and the `claude-sim` binary |
| `runtime` | The [agent runtime](#agent-runtime) |
| `dashboard` | `runtime` plus its read-only [HTTP monitor](#approvals-and-monitoring) |
| `multi-account` | The [account pool](#multiple-accounts) |
| `proxy` | [Proxy mode](#proxy-mode), and the `claude-proxy` binary |
| `tui` | With `proxy` and `multi-account`, the [`my-claude`](#my-claude-a-terminal-client-on-the-pool) binary |
| `dictation` | [Speech to text](#dictating-a-prompt) through a private, unsupported service |

## Contents

- **[Sessions](#sessions)**: [signing in](#signing-in) · [options](#session-options) · [changing settings mid-session](#changing-settings-mid-session) · [startup settings](#delivering-startup-settings) · [many prompts at once](#running-many-prompts-at-once) · [sleeping conversations](#sleeping-conversations) · [CLIs running elsewhere](#clis-running-elsewhere)
- **[Prompts and events](#prompts-and-events)**: [what a prompt sends back](#what-a-prompt-sends-back) · [talking to Claude while it works](#talking-to-claude-while-it-works) · [stopping a prompt](#stopping-a-prompt) · [adding to the conversation](#adding-to-the-conversation-between-prompts) · [messages from other sessions](#messages-from-other-sessions) · [timestamps](#message-timestamps) · [dictation](#dictating-a-prompt)
- **[Permissions, hooks and questions](#permissions-hooks-and-questions)**: [approving tools](#approving-tools) · [hooks](#hooks) · [questions from the CLI](#questions-from-the-cli)
- **[Tools and MCP servers](#tools-and-mcp-servers)**: [tools written in Rust](#tools-written-in-rust) · [tools that come and go](#tools-that-come-and-go) · [servers at runtime](#servers-at-runtime)
- **[Observing sessions and their processes](#observing-sessions-and-their-processes)**: [state, tasks and children](#state-tasks-and-children) · [resource usage](#resource-usage) · [platform coverage](#platform-coverage) · [cleanup](#process-cleanup)
- **[Agent runtime](#agent-runtime)**: [scheduling](#scheduling) · [budgets](#budgets) · [storage](#storage-and-recovery) · [branches and teams](#branches-teams-and-evaluation) · [experiments](#does-a-change-make-the-answers-better) · [file transactions](#file-transactions) · [approvals and monitoring](#approvals-and-monitoring)
- **[Multiple accounts](#multiple-accounts)**: [conversations and limits](#conversations-and-limits) · [loading on demand](#loading-accounts-on-demand) · [routing and failover](#routing-and-failover) · [health](#health-and-monitoring) · [`my-claude`](#my-claude-a-terminal-client-on-the-pool)
- **[Proxy mode](#proxy-mode)**: [external plugin](#external-plugin) · [Rust filters and hooks](#rust-filters-and-hooks)
- **[Testing without the CLI](#testing-without-the-cli)**: [record and replay](#record-and-replay) · [a scripted CLI](#a-scripted-cli)
- **Reference**: [other features](#other-features) · [compatibility](#compatibility) · [crates in this repository](#crates-in-this-repository) · [migration](#migration) · [development](#development)

## Sessions

`Session::spawn` starts the selected `claude` executable unchanged and completes a stream-JSON handshake with it. `Session` is cheap to clone. Call `close().await` when you are done, to wait for the CLI and [its processes](#process-cleanup) to end.

### Signing in

Run `cargo run --example login` from a terminal, or sign in with the options your sessions use:

```rust
use claude_code_agent::{Initialize, LoginMethod, Session, SessionOptions};

let options = SessionOptions::default();
let auth = options.auth();
if !auth.logged_in().await? {
    auth.login(LoginMethod::Default).await?;
}
let session = Session::spawn(options, Initialize::default()).await?;
```

- `LoginMethod` also has `ClaudeAi`, `Console` and `Sso`.
- The [CLI auth commands](https://code.claude.com/docs/en/cli-reference) handle the browser and store the credentials. The SDK reads back only whether you are signed in.
- `auth.logout().await?` signs out of the selected profile, which other sessions may share.

### Session options

Set these in `SessionOptions` before spawning:

| Option | What it does |
|---|---|
| `binary` | The `claude` executable. By default it is looked up on `PATH` |
| `model`, `fallback_model` | Which model to use, and which to fall back to |
| `effort`, `thinking` | How hard the model thinks |
| `permission_mode` | `Default`, `AcceptEdits`, `BypassPermissions`, `Plan`, `DontAsk` or `Auto` |
| `max_turns`, `max_budget_usd` | Stop a prompt after this many turns, or once the session has spent this much |
| `tools`, `allowed_tools`, `disallowed_tools` | Which built-in tools exist, which run without asking, which are removed |
| `add_dirs` | Extra folders the tools may use |
| `resume`, `fork_session`, `continue_conversation` | Continue an earlier conversation |
| `cwd`, `env`, `settings`, `setting_sources` | Working folder, environment and Claude Code settings |
| `persist_session: false` | Do not save the conversation to disk |
| `include_partial: true` | Also receive text and thinking as they are written, as `TextDelta` and `ThinkingDelta` before each whole block |
| `include_tool_use_summaries: true` | Ask Claude Code for optional labels describing earlier tool calls |
| `max_frame_bytes` | Longest line accepted from the CLI, 256 MiB by default. A longer one ends the session |
| `extra_args` | Any other `claude` flag |

`Initialize` holds what goes into the handshake: `system_prompt`, `append_system_prompt`, `json_schema`, subagent definitions, external MCP servers and more.

To give every session of a pool the same startup prompt, pass an `Initialize` to `SessionPool::with_initialize(config, init)` or `AccountManager::with_initialize(options, init)`. It also applies to the sessions `warm` starts.

### Changing settings mid-session

`set_model`, `set_effort` and `set_permission_mode` apply to a live session.

`session.set_system_prompt("Be concise").await?` replaces the system prompt and keeps the current model.

- The CLI may keep using its snapshot of the old prompt until the next compaction. Start the session with `Initialize::system_prompt_snapshot` set to `Some(false)` for changes to apply on the next turn.
- `set_model_and_system_prompt` changes both at once. Use it too after an interrupted model change, when it is unclear which model is active.

### Delivering startup settings

`Session::spawn` passes `SessionOptions::settings` on the command line, through `--settings`. With `SettingsDelivery::Initialize` the JSON goes over stdin instead and stays off the command line:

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

- This and several later examples also need `serde_json = "1"`.
- The CLI must support startup settings over stdin (tested on 2.1.346). The SDK waits for `settings_applied: true`; without it, the session closes and you get `SessionError::InitializeSettings`.
- `session.settings_applied()` returns the acknowledgement, `session.get_settings().await?` the effective configuration.
- A string in `settings` names a JSON file, relative to the session's working directory.

To write settings later, call `session.update_settings_for(source, settings).await?`. The CLI validates the destination and the values.

| Source | Accepted setting |
|---|---|
| `SettingsSource::LocalSettings` | `outputStyle` |
| `SettingsSource::UserSettings` | `effortLevel` |
| `SettingsSource::ProjectConfig` | `hasClaudeMdExternalIncludesApproved`, the user's explicit choice as the string `"true"` or `"false"` |

`update_settings(local, settings)` is a shorthand: `true` selects local settings, `false` user settings.

### Running many prompts at once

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

- **Returning.** Dropping a pooled session returns it. Before the next task gets it, its conversation is cleared and its model, effort and permission mode are reset.
- **Retiring.** A session whose system prompt or MCP servers were changed at runtime is not reused. With `disable_slash_commands` the conversation cannot be cleared, so a used session is not reused either.
- **Idle cost.** Every idle session is a live `claude` process. `PoolConfig::idle_timeout` closes one that has waited that long; by default idle sessions stay until the pool is dropped.

### Sleeping conversations

A `DurableSession` keeps the conversation and lets the process go. After `idle` without a turn it closes the CLI, and the next prompt starts a new one with `--resume`. A CLI that died is replaced the same way.

```rust
use claude_code_agent::{DurableSession, Initialize, SessionOptions};
use std::time::Duration;

let chat = DurableSession::new(SessionOptions::default(), Initialize::default(), Some(Duration::from_secs(300)));
let mut stream = chat.prompt("hello").await?;        // starts the CLI
// ... five idle minutes later the process is gone ...
let mut stream = chat.prompt("still there?").await?; // resumes the conversation
```

- **Ask for the session each time.** Call `chat.session().await?` for each use. A `Session` you kept fails with `Closed` after the next hibernation.
- **Sleep now.** `hibernate()` closes the process at once, and fails with `Busy` during a turn.
- **The transcript carries the conversation.** `persist_session` must stay on (otherwise `hibernate()` returns `SessionError::NotResumable`), and the new process must see the same transcript directory.
- **Runtime changes do not survive a wake**: model, effort, permission mode, system prompt, and MCP servers set on the live session. Put them in the launch options with `chat.update_options(|o| ...)`. The idle timer leaves a session with a runtime system prompt or runtime MCP servers running.
- **Recordings.** With `record`, each later process writes its own file: `hi.jsonl`, `hi.2.jsonl`, and so on.

### CLIs running elsewhere

`Session::connect_io(output, input, exit, options, init)` runs a session over streams you opened yourself, so the CLI can live behind SSH, a socket or a container's exec stream. Hooks, permission handlers and in-process tools stay in your program.

Such a session owns no process. `close()` closes the input and waits for `exit`; ending the remote process tree is up to you. To combine this with sleeping conversations, start each process your way with `DurableSession::with_launcher`.

`Session::detach` and `Session::adopt` hand a local CLI over without ending it, for a host that restarts itself with `exec` in the middle of a turn. The adopting process must be the CLI's parent and register the same hooks in the same order.

## Prompts and events

### What a prompt sends back

`agent.prompt(...)` returns a stream of `AgentEvent`s for that prompt. The ones most hosts handle:

| Event | Meaning |
|---|---|
| `Text`, `Thinking` | What Claude writes and thinks, in whole blocks |
| `TextDelta`, `ThinkingDelta` | The pieces of a block as it is written, with `include_partial` |
| `ToolUse` | Claude calls a tool |
| `ToolResult` | The tool's result. `structured` holds the full output when the CLI reports it, such as Bash's stdout and stderr |
| `ToolUseSummary` | A label for earlier calls. Match it by `preceding_tool_use_ids`, since new calls or text may arrive before it |
| `Subagent` | An event from a subagent Claude started |
| `System`, `Other` | Everything else the CLI reports, such as retries and rate limits |
| `Done(TurnResult)` | Finished: the answer, cost, tokens and number of turns |
| `Error(TurnError)` | Failed. `kind` says why: `MaxTurns`, `MaxBudget`, `Api`, `Cancelled` and others |

**Structured output.** Set `Initialize::json_schema` to get the answer as JSON in `TurnResult::structured_output` ([example](examples/structured_output.rs)).

**Turns you did not start.** Claude sometimes starts a turn by itself, for example when a background command finishes. `agent.watch()` streams every turn, including those ([example](examples/watch.rs)).

**Usage limits.** `ResultMessage` and `TurnResult` have two checks. For a failed turn, look at `TurnError::result` when it is present.

- `five_hour_line_reached()`: the CLI ended the turn at the five-hour limit.
- `usage_limit_reached()`: the API refused the turn because the account's usage limit is reached.

**Unchecked denials.** `unchecked_reason(index)`, with an index into `permission_denials`, says why a denied call had no automatic verdict: `NoCheckInSession`, `NoVerdict`, `NobodyToAsk` or `Other(&str)`. It returns `None` when no reason was given or the index is out of range.

### Talking to Claude while it works

**Steer the turn.** A message sent with `Priority::Next` during a turn is taken in at the turn's next step.

**Get a quick reply.** Add `with_quick_reply()` and Claude also answers that message straight away, briefly and without tools.

- The answer arrives as `AgentEvent::QuickReply` (`message_uuid`, `text`), on that message's own `prompt` stream and on every `watch` stream.
- Check `session.supports("quick_reply_v1")` first. Only messages a person typed, without a slash command, get one.

**Ask on the side.** `session.side_question(&SideQuestion::new("How is it going?"))` asks beside the conversation. A model call that sees the conversation but runs no tools answers it. The turn carries on, and neither the question nor the `SideAnswer` enters the conversation. A refusal is a `SessionError::ControlError` with `code` `side_question_busy` or `side_question_cancelled`.

See [examples/quick_reply.rs](examples/quick_reply.rs).

### Stopping a prompt

Drop the stream to cancel its prompt. A prompt still waiting in line is removed; a running one is stopped. Other prompts keep going.

| Call | Effect |
|---|---|
| `session.interrupt()` | Stops whatever is running. Queued prompts still run |
| `session.interrupt_all()` | Also removes every waiting prompt. Fails with code `unsupported_capability` if the CLI kept the queue |
| `session.interrupt_with_receipt()` | Says which queued prompts survive (`still_queued`) and which were put back (`put_back`) |
| `session.send_queued_now(Some(uuid))` | Hands a waiting prompt to the model now, without stopping background work. Needs a CLI that lists `interrupt_send_now_v1` |
| `UserMessage::with_priority(Priority::Now)` | Stops the running prompt and starts yours right away |

- If a turn that has taken in a `Priority::Next` prompt is interrupted, that prompt is cancelled with it. Build the message with `.requeue_if_interrupted(window)` to run it in its own turn instead, when the interrupt comes within `window` of the turn taking it in.
- `CommandLifecycle::from_frame` reads where each prompt stands: queued, started, completed or cancelled.

### Adding to the conversation between prompts

Something the host did outside a prompt can go into the conversation without starting a turn. The model sees it on the next prompt, and a resumed session keeps it.

```rust
use claude_code_agent::{ToolCall, UserMessage};

// A tool call the host made itself, recorded as if the model had made it.
let call = ToolCall::new("toolu_page_1", "open_form", serde_json::json!({ "id": 7 }), r#"{"form":{"title":"Connect"}}"#);
session.append_tool_call(&call).await?;
// Any other message.
session.append(UserMessage::text("The merchant opened the connect form.")).await?;
```

- Both wait until the CLI has taken the message in, and fail with `SessionError::Busy` while a turn runs.
- Give every call an id unique in the conversation. The CLI drops a `tool_result` whose id matches no `tool_use`, without an error.
- The CLI ends each appended message with an empty `result`, which an `Agent::watch` stream reports as `AgentEvent::Done`.

### Messages from other sessions

Another Claude Code session on the machine can message yours with `SendMessage`. Remote Control, a loop or a schedule wakeup can also start a turn the host did not ask for. `agent.watch()` reports each such prompt as `AgentEvent::IncomingPrompt`, before its turn's events:

```rust
use claude_code_agent::AgentEvent;
use tokio_stream::StreamExt;

let mut turns = agent.watch();
while let Some(event) = turns.next().await {
    if let AgentEvent::IncomingPrompt(p) = event {
        match &p.peer {
            Some(peer) => println!("{} ({:?}) says: {}", peer.from_name.as_deref().unwrap_or(&peer.from), peer.from_mode, peer.body),
            None => println!("started by {:?}: {}", p.wakeup_source, p.content),
        }
    }
}
```

- `peer.body` is what the sender wrote. `content` is the text the model sees, wrapped in the CLI's envelope and instructions. `origin` keeps the frame's `origin` object.
- A prompt sent with `Agent::prompt` or `Session::send_prompt` is never an `IncomingPrompt`.
- A `prompt` stream carries an `IncomingPrompt` only when the CLI merged that message into the stream's own turn.

**Held messages.** The CLI holds a message from a session in another permission mode until your user approves it. `watch` streams (never `prompt` streams) report it as `AgentEvent::PeerMessageHold`, with `state` `Held`, `hold_id`, `cause` and `can_deliver`. The host answers:

```rust
use claude_code_agent::{HoldDecision, PeerDelivery};

session.decide_held_peer_message(&hold_id, HoldDecision::Deliver, None).await?; // or HoldDecision::Drop
session.set_peer_delivery(&PeerDelivery { shows_held_messages: Some(true), ..Default::default() }).await?;
```

The hold is later reported as `Released`, followed by an `IncomingPrompt` with the same uuid, or as `Dropped`. CLIs without the feature answer both requests with an error.

`SessionOptions::messaging_socket_path` names the socket the CLI listens on, so the host knows the `uds:` address others send to. See [examples/peer_messages.rs](examples/peer_messages.rs), and [tests/fixtures/peer](tests/fixtures/peer) for the frames behind this.

### Message timestamps

Pass `UserMessage::text("hello").with_timestamp("2026-11-20T07:03:32Z")` to `Agent::prompt_message`, `Session::send_prompt` or `Session::append` to record when the message was written.

On the matching `InboundMessage::User`, `created_at()` prefers the host time and falls back to the CLI time. JSONL recordings and replay keep both, as `client_timestamp` and `timestamp`. The CLI manages the timestamps in its own transcript.

### Dictating a prompt

> **Private and unsupported.** This uses the transcription service behind Claude Code's own voice dictation, with the user's claude.ai login. Anthropic does not document it for other programs. It can stop working in any release, and using it outside Claude Code may put the account at risk.

Needs the `dictation` feature. The host records the sound and sends it as 16 kHz mono signed 16-bit little-endian PCM; the SDK never opens a microphone. The result is plain text to show, correct and send as an ordinary prompt.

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

- `access_token()` reads the login the CLI stored and never renews or changes it. If it has expired, use the CLI once. On macOS the system may ask the user to allow keychain access, and a `CLAUDE_CONFIG_DIR` profile is not supported there: pass its token to `AccessToken::new`.
- The language is a hint. English (`en`) and Vietnamese (`vi`) were checked. The service does not reject a code it does not know.
- Building the feature needs a C compiler, for its TLS library. It trusts the certificates installed on the system.

[examples/dictation.rs](examples/dictation.rs) transcribes a WAV file.

## Permissions, hooks and questions

Permission handlers, hooks and dialog handlers are all set in `SessionOptions` before spawning, because the CLI learns about them in the handshake.

### Approving tools

`can_use_tool` is called whenever Claude Code would ask for permission:

```rust
use claude_code_agent::protocol::ToolDecision;
use claude_code_agent::{CanUseTool, SessionOptions};

let opts = SessionOptions {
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

Calls the CLI would not ask about, such as read-only commands, do not reach this handler; use a `PreToolUse` hook to see every call. On a live request, `CanUseToolRequest::non_blocking()` says whether the CLI can carry on while you show the prompt.

### Hooks

Hooks react to what Claude does, and some can block it:

```rust
use claude_code_agent::protocol::{HookEventKind, HookOutput};
use claude_code_agent::{HookRegistry, SessionOptions};

let mut hooks = HookRegistry::new();

// Block every Bash command
hooks.on(HookEventKind::PreToolUse, Some("Bash"), |_| async move {
    HookOutput::block("Bash is disabled")
});

// Give every subagent extra instructions
hooks.on(HookEventKind::SubagentStart, None, |_| async move {
    HookOutput::with_context(HookEventKind::SubagentStart, "Use at most 5 tool calls.")
});

let opts = SessionOptions { hooks, ..Default::default() };
```

The second argument matches the tool name on tool events, as a regular expression such as `"Bash|Edit"`. To follow a call through a subagent, read `tool_input`, `tool_use_id` and, when the CLI supplies it, `agent_id()` from the payload.

`HookEventKind` covers the 35 hook events known through Claude Code 2.1.345. You can register for any of them, but the CLI does not send all of them to Rust:

| Events | Where they fire |
|---|---|
| `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PostToolBatch`, `UserPromptSubmit`, `SessionStart`, `Stop`, `SubagentStart`, `SubagentStop`, `PreCompact`, `PostCompact`, `MessageDisplay` | Rust handlers |
| `Interrupt`, `PreSkillShellCommand` | Rust handlers, on newer CLIs (2.1.341 and 2.1.345 deliver them) |
| `CwdChanged`, `FileChanged` | Only shell hooks in your settings |

For the others, run `cargo run --example hook_coverage` to see which events reach Rust on your CLI.

- `Interrupt` matches `user`, `session` or `system`.
- `PreSkillShellCommand` matches the shell tool; inspect `command_name()`, and return `HookOutput::deny_skill_shell_command(reason)` to refuse an inline shell command.
- `model()` and `context_window_size()` return values when the CLI supplies them, as 2.1.345 does.

### Questions from the CLI

Sometimes Claude Code needs a decision from your user before it can go on. Without a handler it does not ask, and picks a safe default. To ask your user yourself, list the questions your app can show and answer them in `on_user_dialog`:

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

## Tools and MCP servers

### Tools written in Rust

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

- Claude sees the tool as `mcp__files__search_files`. The doc comment becomes its description, and the arguments are read with serde.
- An `Err` is shown to Claude as a failed call.
- Tools registered this way run without asking for permission.
- This example also uses the `glob` crate.

Without the macro, build a tool from a `ToolDef` and a closure with `SdkTool::new`.

### Tools that come and go

`SdkMcpServer::tool_source` takes a function that is called on every listing and call, for tools that change while the server runs.

- Source tools are listed after the static ones. When both have a name, the static tool wins.
- `initialize` advertises `tools.listChanged`. Sending `notifications/tools/list_changed` is up to your host.
- Source tools are not allowed in advance. Allow the server (`mcp__<server>`) or decide in `can_use_tool`.

### Servers at runtime

Put stdio, HTTP and SSE servers in `Initialize::mcp_servers`. Replace the servers added at runtime with `session.set_mcp_servers(...)`. To approve specific tools as you register them, start the session with `SessionOptions::dynamic_mcp_permissions` and pass their exact names:

```rust
use claude_code_agent::SdkMcpServer;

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

- Each replacement revokes the previous list of approved tools.
- An explicit `can_use_tool` handler takes precedence. CLI denials, and prompts that require a person, still apply.
- `mcp_call` and `mcp_read_resource` work with in-process and external servers, without starting a turn.
- For a direct in-process call, `McpCall::check_permissions` requires a host handler and honors its input edits. External calls use the CLI's permission path.

## Observing sessions and their processes

### State, tasks and children

| Call | Reports |
|---|---|
| `session.watch_state()` | A Tokio watch receiver with `Running`, `Closing` or `Exited { code }`. It keeps the latest state for late subscribers |
| `session.watch_tasks()` | Claude's task starts, progress, updates and terminal notifications, also between turns |
| `session.watch_children(interval)` | When an OS descendant first appears, changes scheduling state, or leaves the sampled tree |
| `session.subscribe()`, `Agent::watch()` | Every frame or event, kept until consumed or dropped |
| `session.subscribe_bounded(256)` | The same frames, for observers that may fall behind |

- **Tasks.** Use `(session_id, task_id, run_id)` to tell executions of a resumed task apart. A start frame can supply `parent_task_id` for nested work. Pass the task ID to `stop_task()` or `task_output()`.
- **Children.** Short-lived and reparented children may escape observation. Claude can run several subagents inside one PID, so a PID can cover several tasks.
- **Bounded observers.** When the buffer fills, the next frame disconnects that observer. Drain it with `frames.recv().await`, and check `frames.lagged()` after the end. The limit counts frames, so large payloads can still use a lot of memory.

Observers can outlive the session, and do not keep Claude alive.

### Resource usage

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

For a single snapshot, call `monitor.sample().await?` on a `mut` monitor. It returns `None` once the CLI has exited, and for a replay.

- **Scope.** A sample covers the CLI and its visible descendants. Memory and I/O are in bytes. CPU, memory and disk are on by default, network is off, and each can be switched.
- **CPU.** CPU time is there from the first sample. The percentage needs two samples at least `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` apart, and can exceed 100% on several cores.
- **Cost.** Each tick of `track` or `watch_children` reads the machine's whole process table, a few milliseconds with about 600 processes. Samplers that tick within 100 ms of each other share one read, so the cost does not grow with the number of sessions.
- **Interval.** 1 s suits most uses. Under 100 ms you get the same table again. `network` starts `nettop` or `ss` on every sample, so keep it at a second or more.
- **Stopping.** Dropping the stream ends its sampling.

### Platform coverage

| Platform | Process I/O | Per-process network |
|---|---|---|
| macOS | Disk reads and writes | TCP and UDP totals reported by `nettop` |
| Linux | Disk reads and writes | `ss` (iproute2) counters for visible, uniquely owned active TCP sockets. Totals can fall when a socket closes |
| Windows | All process I/O | None: `network_error` says so, and the other counters go on |

A process with no network row has `network: None`.

### Process cleanup

Prefer `session.close().await`, which waits for cleanup. Dropping the last handle also starts shutdown. An exit is noticed even when a child still holds stdout open.

- **Windows** uses a job object.
- **Unix** signals the tools' process groups, and checks newly orphaned processes for a marker the session's processes inherit.
- **macOS** can hide the environment of system commands such as `nohup /bin/sleep`. Set `SessionOptions::track_shell_children` to `true` to track those too. The option exists only on macOS, and reserves [`CLAUDE_CODE_SHELL_PREFIX`](https://code.claude.com/docs/en/env-vars) and file descriptor 9 for the session.

A process that discards every ownership marker can escape cleanup. For strict containment, run the CLI in a supervisor or container that owns the whole process tree.

## Agent runtime

The `runtime` feature adds a scheduler with budgets, teams, checkpoints, experiments and staged file edits. `Runtime::start` runs a fresh CLI per job.

```sh
cargo run --features dashboard --example runtime_dashboard  # offline demo, prints a loopback URL, runs 60 seconds
cargo run --features runtime --example runtime              # sends three real prompts through your CLI
```

```rust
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

### Scheduling

- Higher priorities run first, equal priorities first in, first out.
- A job's `timeout` includes its `delay` and its time in the queue.
- `run(job)` cancels the job when dropped. A `submit`ted task outlives its handle, and has an explicit `cancel()`.
- `pause(true)` suspends dispatch.
- `shutdown()` rejects new jobs, cancels queued ones and lets running ones finish.
- `Router` picks a model tier from the prompt length and the budget left. `Job::complexity` gives it a hint, `Job::model` pins a model.
- `run_checked` retries a rejected answer once, one tier higher. Use it for read-only tasks.
- `Job::loop_limit` stops a job after that many identical tool calls in a row. It acts when the CLI reports the calls, so it cannot undo them.

**Your own backend.** `Runtime::with_executor` accepts an async function. It must honor the routed model, the working directory and the cap, append `Job::append_system_prompt` to the system prompt, and report the cost of each attempt.

### Budgets

Amounts are in micro-USD: one dollar is 1,000,000.

1. Before dispatch, the scheduler reserves `Job::cap` against the total, owner and UTC-day limits, and passes the cap to Claude Code.
2. Afterwards it settles the cost the CLI reported, rounded up.
3. When the cost is missing, or a started attempt failed or was interrupted or cancelled, the whole reservation stays charged. A job that never started costs nothing.

Reported costs can exceed estimates. These controls do not replace your provider's billing limits.

### Storage and recovery

`Config::storage` names a locked JSON snapshot, with a `.journal` file beside it.

- **Keep both files private and outside edited trees.** They hold plaintext prompts, outputs, paths and memory. The parent directory must exist.
- **Writes.** Each transition appends and syncs one journal entry. Startup, clean shutdown, pruning and a large journal write a new snapshot and clear the journal.
- **After a crash**, keep the snapshot and journal together. Reopening recovers pending jobs, and completed results are available through `rt.task(id)`. Running jobs, and pending jobs in temporary workspaces, end as `Interrupted`; check their external effects before resubmitting.
- **Configuration is not stored.** Apply your policy again at startup.
- **Versions.** Older snapshots load automatically. Shut down before copying the snapshot or using an older SDK.
- **History.** `Config::retain` keeps the newest 1024 completed records by default and prunes older ones in batches. `None` keeps everything, and `rt.prune_completed(100).await?` prunes when you choose. Pruned IDs can no longer be looked up. Active work, handles you hold, metrics and budget charges stay, and separate CLI recordings are not deleted.
- **Memory.** `remember(scope, key, value)` and `recall(scope)` keep explicit project memory. It is never added to prompts automatically.

### Branches, teams and evaluation

| Goal | API |
|---|---|
| Fork without a Git worktree | `Job::new(text).branch(output.checkpoint()?)` or `Checkpoint::fork`. Forks share files, so use read-only tools for parallel exploration |
| Revisit a turn | Load `Output::recording` with `replay::Recording::load`. Then use zero-based `at_turn(i)`, `replay_from(i, false)` or `checkpoint(i)`. The last needs an assistant UUID |
| Preserve context | `ContextPolicy::maintain` checks the CLI's context usage and, at the threshold, compacts with your retention instructions. Set `job.context` to check before a resumed prompt |
| Transfer a task | `Handoff::from_output` packages the objective, result and next steps. `resume(false)` starts from that package; `resume(true)` also forks the saved transcript |
| Coordinate roles | Add named roles to a `Team` and run `Sequential`, `Parallel`, `Race`, `Debate`, `Consensus`, `Supervisor`, `Critic`, `MapReduce` or `Tournament`. Every role and round is a separately budgeted job |
| Exchange typed messages | Register a receiver per name with `Mailbox<T>`. `send` waits for capacity and returns an acknowledgement receiver; the worker calls `Letter::acknowledge` |
| Select a result | `rt.best_of(job, n, score)` keeps the highest finite score, the earlier one on a tie. Use `best_proposal` for file edits |
| Compare models | `rt.evaluate(&cases, &models, runs, score)` reports mean score, completions, cost, execution time and tokens. A failure scores zero |
| Gate a change in CI | Save an `evaluate` report as JSON. `regressions(&baseline, &current, Tolerance::default())` lists each model whose score or completion share got worse than the tolerance, or that is missing. Set `Tolerance::cost` to compare cost per run too. It compares means and is not a significance test |

Limits to know about:

- Replaying a JSONL recording does not run tools.
- A live fork needs the original persisted CLI transcript, in the same project.
- A checkpoint without a message UUID follows the tip of the transcript.
- Moving through a transcript does not restore files. Use a snapshot or a reversible patch for that.
- Role definitions in a `Team` go into the system prompt, so they belong in trusted configuration. User input and earlier answers stay in `Job::prompt`.

### Does a change make the answers better?

`evaluate` ranks models on the same prompts. An `Experiment` answers the wider question: it runs the same cases the current way and a changed way, and compares them case by case ([example](examples/experiment.rs)).

```rust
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
|---|---|
| Is a new model better on work we already did? | `Experiment::from_past(rt.past(200).await?)` turns past jobs into cases. Their stored outputs are the baseline, so only the variants run. `rt.past` returns prompts and outputs: treat it like the snapshot file |
| Is it better in one position of a pipeline? | Compare `Variant::team(name, team, strategy)` with the same team after `team.with_model(role, model)`, or write the pipeline in `Variant::custom` |
| What do we lose without a tool or skill? | `Variant::without(name, &["Bash"])` adds to `Job::disallowed_tools`; `Job::tools` replaces the built-in tool list. An entry is a tool name or a permission rule such as `Skill(review)` |
| Does forking and combining pay off? | `Variant::fork_and_combine` runs one branch per approach side by side, and a last job that combines them. Give the case's job a `branch` checkpoint to fork from that point. The output carries the cost of every job, so `cost_ratio` shows the price |

**Reading the result.** Each `Paired` has wins, losses and ties per case, the mean score difference with a 95% interval from resampling the cases, and a verdict:

- `Better` or `Worse` when the whole interval is on one side of zero, otherwise `Inconclusive`. Fewer than five cases are always `Inconclusive`.
- The interval covers the spread between cases. Raise `runs` to steady each case's own score.

**Scoring and running.** The scorer is an async function of the case and the output. `judge` asks a model for a grade from 0 to 10 (returned as 0 to 1), and is billed like any other job. Variants run one after another under the runtime's budgets. Forked branches share the working directory, so use read-only tools.

### File transactions

`propose` runs a job on a copy of a folder, validates the result and hands you the patch:

```rust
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

| API | Does |
|---|---|
| `transaction` | Validates and commits directly |
| `best_proposal` | Validates independent copies and returns only the winning proposal |
| `Snapshot::diff` | Compares two snapshots, by bytes and permissions |
| `Patch::merge` | Accepts disjoint or identical edits, and rejects competing edits to the same file |

- **Commit** checks the baseline, replaces files one by one and tries to roll back on an error. A commit of several files is not crash-atomic. Keep other writers away while it runs.
- **What is copied.** Regular files only, without `.git`, `target` and `node_modules`. Symlinks and special files are rejected. Empty directories and what the validation commands write are not part of the patch.
- **This is not a sandbox.** Validation commands run without a shell, but absolute paths, external services, installed hooks and child processes can have effects beyond the copy.

### Approvals and monitoring

**Approvals.** `ApprovalQueue::new` gives the host a bounded inbox for an operator. A dropped or expired approval counts as a refusal. Use it in three places:

- `run_approved`, before a job is dispatched.
- `Proposal::approve`, before a commit.
- `tool_handler()`, for the CLI's tool permission prompts. The CLI asks only about tools that need permission under its own rules.

**Events.** `subscribe()` broadcasts task events. After a lag, refresh with `metrics()` and `history()`.

**Dashboard.** With the `dashboard` feature, keep the handle from `rt.dashboard("127.0.0.1:0".parse()?).await?` alive. Only loopback addresses are accepted, and the page polls `/metrics` every two seconds. Local processes can see task IDs, phases, total usage and charges. Prompts, outputs and task controls are not exposed.

## Multiple accounts

The `multi-account` feature routes turns over a group of accounts that may share a workspace, CLI settings and conversation history. Use one manager per such group.

```rust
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

- Generate each OAuth token with [`claude setup-token`](https://code.claude.com/docs/en/authentication) and supply it from your secret store.
- Account IDs appear in events and logs, so keep them non-sensitive.
- The CLI gets the chosen token as `CLAUDE_CODE_OAUTH_TOKEN`. Beyond that it inherits only basic OS paths and what you put in `SessionOptions::env`.
- Avoid conflicting authentication settings, shared recordings and untrusted CLI binaries.

With `CLAUDE_ACCOUNT_A` and `CLAUDE_ACCOUNT_B` set, run the example with [accounts registered up front](examples/multi_account.rs) or with a [lazy provider](examples/account_provider.rs):

```sh
cargo run --features multi-account --example multi_account
cargo run --features multi-account --example account_provider
```

### Conversations and limits

- `manager.prompt(text)` runs an independent request. Keep a `Conversation` for follow-ups; it holds a live CLI until it is dropped, expires or is shut down.
- `chat.prompt_with(text, |event| ...)` works like `prompt` and also hands every `AgentEvent` to the callback as it arrives. When a rejected attempt is retried on another account, the retry's events follow in the same callback.
- `chat.switch_to("b").await?` changes accounts explicitly. The switch happens inside the running CLI, which must support it: the SDK writes an `update_environment_variables` frame and waits for the acknowledgement before the next prompt. If that fails, start a new conversation.
- A host that runs its own `Session` can switch in place too, with `session.switch_account(token).await?`.

| Limit | Meaning |
|---|---|
| `Limits::concurrency`, `Limits::queue` | Active attempts, and how many more may wait in line. Change them at any time with `set_limits` |
| `AccountConfig::max_live_sessions` | Most CLI processes per account, including probes and idle conversations. Set it before registering. The default is four, or the initial concurrency if larger. A full pool returns `Error::SessionLimit` |
| `AccountConfig::idle_timeout` | Closes idle conversations. Off by default. An expired handle returns `Error::Interrupted`, so the caller can start a new conversation |

A conversation keeps its slot in the original account's pool even after a switch. Drop unused conversations before removing an account.

### Loading accounts on demand

You can start with no accounts and install an async function that supplies them:

```rust
manager.set_account_provider(move |request| {
    let vault = vault.clone();
    async move {
        let seat = vault.next_account(request).await.map_err(|_| Error::Provider)?;
        Ok(seat.map(|s| AccountConfig::new(s.id, s.name, s.token)))
    }
})?;
```

- **When it runs:** when no registered account is eligible, including after a rate limit. One prompt can ask for one initial account and one more for recovery.
- **What it gets:** the conversation ID, the previous account ID, the IDs already tried and the reason (`Unavailable`, `RateLimited` or `AuthenticationFailed`).
- **What it returns:** a new account with a unique ID, `Ok(None)` when there are no more, or `Err(Error::Provider)` when the secret store failed.

Accounts it supplies stay in memory until they are removed or the manager is dropped. Concurrent lookups check the registry again after waiting. The function can be cancelled, and should set its own I/O timeout.

### Routing and failover

- **Choice.** A conversation stays on its account while it can. New ones consider availability, load, health and reported utilization.
- **Rate limits.** A rejected account cools down until the server's reset or retry time, or for 60 seconds if none was given.
- **Failed credentials.** An explicit authentication rejection disables the account.
- **Retries.** Only a quota or authentication rejection that comes before any reply or tool activity is retried. The retry sends the original text as a **new user turn** on another account in the same CLI, so the history may hold the prompt twice. Each account is tried at most once per prompt.
- **Nothing left.** Without a replacement account you get `Error::Limited` or `Error::Authentication`.

Change `set_limits`, `enable` and `disable` at any time. Before removing a busy account, disable it and let active work finish.

Dropping a waiting request frees its place in line. Cancelling a turn or a switch in flight discards the session, because its state is unknown. `shutdown().await` stops admission, wakes waiters, drains active work and closes the CLIs it kept. Use a timeout of your own for turns that hang.

### Health and monitoring

- `list()` reports attempts, tokens, health, cooldown and quota windows per account. A missing reading means unknown.
- `check(id).await` asks the CLI for its experimental `get_usage` data without a model prompt. Some accounts report no windows. Incoming rate-limit events also update the readings.
- `monitor(interval)` probes idle accounts one after another until shutdown.
- `subscribe()` delivers events over a bounded Tokio broadcast channel. After a lag, call `list()` again.
- The `tracing` target `claude_code_agent::multi_account` logs every event.

### `my-claude`: a terminal client on the pool

`my-claude` is a full-screen terminal client that runs one conversation on the account pool, and moves to another account when the current one is rate limited or its credential fails.

List the accounts in `~/.my-claude/accounts.json`, or in the file `MY_CLAUDE_ACCOUNTS` names. Each has a `token`, or a `token_env` naming the variable that holds it:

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

## Proxy mode

`claude-proxy` stands in for the `claude` executable in a harness that launches a local CLI, and lets you read and change the frames between the two. The harness keeps its command line, working directory, environment and session protocol. The proxy sends its diagnostics to stderr and returns the CLI's exit code. You still need the real Claude Code installed.

```sh
cargo build --features proxy --bin claude-proxy
export CLAUDE_PROXY_BIN="$(command -v claude)"
export CLAUDE_PROXY_PLUGIN="$PWD/examples/proxy_plugin.py"
"$PWD/target/debug/claude-proxy" --version
```

Point the harness's executable setting at the absolute path of `target/debug/claude-proxy` (in this SDK, `SessionOptions::binary`). If the harness only runs `claude` from `PATH`, set `CLAUDE_PROXY_BIN` to the real executable **before** you add a directory with a `claude` symlink to the proxy.

What the plugin sees depends on how the harness starts the CLI:

| Invocation | Plugin sees |
|---|---|
| Both formats set to `stream-json` | Both directions, including initialize, permissions, MCP and cancellation |
| Only `--output-format stream-json` | CLI output only. Claude reads stdin directly |
| Terminal, text, JSON, version and help | Nothing: direct passthrough |

Without a plugin, everything passes straight through.

### External plugin

`CLAUDE_PROXY_PLUGIN` names one trusted executable, launched without a shell. It can read prompts and tool results, and change control decisions. The [Python example](examples/proxy_plugin.py) logs only frame types.

The proxy starts one plugin per invocation, on the first JSON frame, and writes one line per frame to its stdin: `{"direction":"to_claude","frame":{"type":"user", ...}}`. The other direction is `to_harness`. For each line, the plugin writes and flushes exactly one decision on stdout before it waits for more input:

| Decision | Effect |
|---|---|
| `{"action":"forward"}` | Forward the original bytes |
| `{"action":"replace","frame":{...}}` | Send the supplied JSON instead |
| `{"action":"drop"}` | Suppress the frame |
| `{"action":"reply","frame":{...}}` | Answer the sender directly, in duplex mode while input is open |

- Send logs to stderr.
- Keep the request ID when you answer a control request. Dropping a required response, or waiting for another frame inside the plugin, can stall the session.
- An invalid decision or a plugin failure stops the relay. Lines that are not JSON pass through unchanged.

### Rust filters and hooks

Build [examples/proxy.rs](examples/proxy.rs) with `cargo build --features proxy --example proxy` and point the harness at `target/debug/examples/proxy`. It appends an instruction at initialization and observes tool calls.

| API | Use |
|---|---|
| `Proxy::intercept` | Ordered async filters that own each frame |
| `Proxy::intercept_ref` | The same with a borrowed frame: `intercept_ref(\|_, frame\| Box::pin(async move { ... }))` |
| `Proxy::hooks` | The typed `HookRegistry` that sessions use |
| `Proxy::relay` | Connect existing Tokio streams without launching a process |

- The proxy appends its hook matchers to the harness's initialize request and handles its own callbacks privately. Typed hooks need a harness that sends initialize and keeps stdin open for replies.
- An owned filter may cost a copy of the frame, when another filter follows it or an earlier one edited the frame.
- The final edit is serialized once, after local hooks are installed. Unchanged frames keep their original bytes.

## Testing without the CLI

### Record and replay

Record a live session once, then replay it in tests with no process and no API cost:

```rust
use claude_code_agent::SessionOptions;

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

- `controls` sends the recorded hook callbacks, permission requests and in-process MCP calls to the session again, in the recorded order, and waits for each answer. Register the same hooks in the same order as the recorded session. Handlers run for real, so their side effects happen again.
- `verify_prompts` fails a turn whose prompt differs from the recorded one, with an error naming both. A test then notices when the host stops following the recording.
- Set `include_partial` as it was when recording. A replay runs no CLI tools and restores no files.

### A scripted CLI

The `simulator` feature lets you write the CLI's side of a session as data, including failures a recording rarely holds:

```rust
use claude_code_agent::simulator::{Fault, Script, Simulator, Turn};
use claude_code_agent::{Initialize, SessionOptions};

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

A turn can emit text and raw frames, ask the host a control request and wait for the answer, pause, or fail in one of these ways:

| Fault | What the fake CLI does |
|---|---|
| `Hang` | Stops answering; exits when stdin closes |
| `Stall` | Stops answering and stops reading stdin |
| `Exit(code)` | Exits at once |
| `Garbage` | Writes a line that is not UTF-8, then goes on |
| `Partial` | Writes the start of a frame, then exits |
| `Oversize(bytes)` | Writes one frame of at least that size, then goes on |

`sim.report()` returns the prompts received, the host's answer to each scripted request and every protocol violation. For a tour, run `cargo run --features simulator --example simulator`.

**From any language.** A script is JSON, so the same file drives the `claude-sim` binary, which stands in for `claude` under any harness:

```sh
cargo build --features simulator --bin claude-sim
export CLAUDE_SIM_SCRIPT="$PWD/examples/sim_script.json"
export CLAUDE_SIM_REPORT="$PWD/target/sim-report.json"
export CLAUDE_SIM_STRICT=1   # exit code 3 when the harness broke the protocol
```

Point the harness's executable path at `target/debug/claude-sim` (in this SDK, `SessionOptions::binary`). The simulator plays only its script: it runs no model and no tools. [PROTOCOL.md](PROTOCOL.md) describes the protocol and the rules the simulator checks.

## Other features

- **Compacting.** `claude_code_agent::compaction::compact(&agent, Some("keep file paths"))` shrinks the conversation to save context.
- **Images and documents.** Send them as prompt content with `UserMessage::blocks`.
- **Tracing.** The spans `claude.turn`, `claude.hook` and `claude.tool` work with any `tracing` subscriber.
- **CLI output.** `on_stderr` receives every line the CLI writes to stderr, up to its first 64 KiB.
- **Code Mode.** `session.code_mode_active()` reports whether the latest turn advertises `REPL` or `Eval`, and returns `None` until a system init frame arrives. The SDK uses native tools when available and leaves the CLI's feature selection alone.

## Compatibility

A completed handshake decides whether a CLI works with the SDK; the version is informational. `session.cli_version()` reports it for diagnostics, and `session.supports(capability)` says whether the CLI listed a capability.

Some features were checked against specific Claude Code versions:

| Feature | Checked on |
|---|---|
| Hook denial, interrupts and loopback network counters, live on macOS | 2.1.341 and 2.1.345 |
| Startup settings over stdin | 2.1.346 |
| Messages from other sessions | 2.1.347 |
| Putting an interrupted prompt back in the queue | 2.1.358 |

CI runs the [test suite](https://github.com/nguyenvanduocit/claude-code-agent/tree/main/tests) on Linux, macOS and Windows. It uses fake CLIs to cover hung CLIs, merged prompts, cancellation, inherited stdout and child-process cleanup. A [daily workflow](https://github.com/nguyenvanduocit/claude-code-agent/actions/workflows/upstream.yml) checks each new Claude Code release, as described under [Following Claude Code releases](#following-claude-code-releases).

## Crates in this repository

| Crate | Purpose |
|---|---|
| `claude-code-agent` | This SDK |
| [`claude-code-agent-macros`](claude-code-agent-macros) | `#[claude_tool]`. Use it through the `macros` feature |
| [`agent-process`](crates/agent-process) | Spawning, process tree, pipes and handover for CLIs that speak JSON lines |
| [`codex-agent`](crates/codex-agent) | A separate SDK for the Codex app-server. Not published to crates.io |
| [`codex-schema-gen`](crates/codex-schema-gen) | Generates the protocol types of `codex-agent` |

## Migration

Build `SessionOptions`, `PoolConfig` and `runtime::Config` with `..Default::default()`, because releases add fields to them. `AgentEvent` and `TurnResult` are `non_exhaustive`, so new events and fields do not break existing matches.

### From 0.17

- `Session::interrupt_all` fails with code `unsupported_capability` when the CLI interrupted the turn but kept the queue.

### From 0.16.0

- With `include_partial: true`, `Text` and `Thinking` always carry whole blocks. The pieces written before them arrive as the new `TextDelta` and `ThinkingDelta`. Render deltas as a draft and replace it with the whole block.
- `TurnResult` gained `user_message_uuids`, the prompts (`UserMessage::uuid`) a turn answered, so a host can tell which of its prompts a `result` ends.
- `Session::switch_account` switches a host's own `Session` to another account in place.

### From 0.15.0

- `AgentEvent` gained `IncomingPrompt` and `PeerMessageHold`.
- A `peer_message_hold` frame is now `AgentEvent::PeerMessageHold` instead of `AgentEvent::System`, and a `prompt` stream no longer yields it.
- A prompt written with `Session::send` instead of `send_prompt` is not tracked, and shows up in `watch()` as an `IncomingPrompt`.
- `SessionOptions` gained `messaging_socket_path`.

### From 0.12.0

- Remove the `code_mode` option and any binary patch or version error handling. Use `session.code_mode_active()` for detection, and handle unsupported controls where they are called.
- Replace `set_system_prompt(model, prompt)` with `set_system_prompt(prompt)`.
- `SessionOptions` gained `max_frame_bytes`, `PoolConfig` gained `idle_timeout` and `runtime::Config` gained `retain`.
- The runtime keeps the newest 1024 completed records by default, so `rt.task(id)` returns `Missing` for older ones. Set `Config::retain` to `None` to keep all.
- A stdout line over 256 MiB ends the session. Raise or remove `SessionOptions::max_frame_bytes` if your frames are larger.
- A runtime journal written by 0.13.0 cannot be read by 0.12.0.

## Development

[DESIGN.md](https://github.com/nguyenvanduocit/claude-code-agent/blob/main/DESIGN.md) explains how the SDK is built, and [PROTOCOL.md](PROTOCOL.md) describes the stream-JSON protocol as it speaks it.

### Tests

```sh
cargo test --workspace --all-features

# Session controls of the installed CLI, against a local model fixture, without an account
cargo test --test integration_test native_session_controls -- --ignored

# More random scripts through the simulator
SIM_SEEDS=2000 cargo test --features simulator --test simulator random
```

The ignored `live_switch` test in `tests/multi_account.rs` switches between two real accounts, given in `ACCOUNT_TEST_A` and `ACCOUNT_TEST_B`. Set `CHECK_ONLY=1` to test usage and the switch acknowledgement without sending model prompts.

### Releasing

1. Bump `version` in `Cargo.toml`, and the `tag` under [Install](#install).
2. If `claude-code-agent-macros` changed, bump its version too, along with both `=` requirements on it in `Cargo.toml`.
3. Push to `main`, then push the matching tag:

```sh
git tag -a v0.19.0 -m v0.19.0
git push origin v0.19.0
```

`.github/workflows/release.yml` runs the tests on Linux, macOS and Windows, then creates the GitHub release. Publishing to crates.io is off; the workflow says how to turn it back on.

### Following Claude Code releases

The scripts need Python 3. The audit runs on macOS or Linux, and also needs zstd, npm and Rust.

| Command | Does |
|---|---|
| `python3 -I scripts/cli-parity.py` | Lists CLI flags and requests the SDK does not support yet, after a Claude Code update |
| `python3 -I scripts/upstream/audit.py 2.1.346 target/audit` | Audits one exact release |
| `python3 -I scripts/decompile-claude.py` | Unpacks the installed `claude` binary into `target/claude-src/<version>/`, for builds that contain JS source. `DESIGN.md` cites those files as `chunk-*.js:line` |

- **`cli-parity.py`.** For AOT executables, pass `--sdk-types /path/to/sdk.d.ts`, the official Agent SDK declaration for the matching CLI release (SDK 0.3.345 for CLI 2.1.345, for example). Deliberate gaps and their reasons are in `scripts/cli-parity-ignore.txt`.
- **`audit.py`.** It checks startup settings, update destinations and selected result values, then runs offline CLI probes against the downloaded version. Look at `report.md`, `status` and `hook-contracts.json` in the output directory. Add `--compare` to compare the SDK declarations with the preceding published patch, in `sdk.diff`. A clean report covers only the checks it lists.
- **`decompile-claude.py`.** It includes the Bun module-table reader and text decoders. AOT builds can keep declarations and assets with no entry source. The audit then records the limitation and checks the CLI through its public interface. The declaration lookup pairs CLI 2.1.x with Agent SDK 0.3.x at the same patch number.

**The daily workflow** checks npm's stable Claude Code release at 02:23 UTC. For a new CLI version or repository revision, it:

1. extracts the native Bun package;
2. checks flags, hook names, control requests and user-message fields against the Rust code;
3. tests hooks and session controls against a localhost API fixture.

GitHub Issues record review candidates and incomplete scans. The run summary has the extraction counts and parity results, and only the report is uploaded.

## License

[MIT](LICENSE)
