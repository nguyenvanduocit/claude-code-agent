# claude-code-agent: design notes

> Source: the Claude Code binary (bundled JS chunks cited as `chunk-*.js:line` are from 2.1.328; the SDK is verified against 2.1.329), the official Python SDK (claude_agent_sdk 0.1.48), and live runs.
> Claims carry a citation and a confidence label (HIGH/MEDIUM/LOW).

---

## Why a New SDK

Existing community Rust SDKs (e.g. `claude-rs`, `anthropic-sdk-rust`) expose 4–6 message types and spawn/kill a child process per request. Claude Code's internal TypeScript SDK (`chunk-f89nsf5q.query.js`) uses a **persistent subprocess** and the stream-json control protocol (hooks, permissions, in-process MCP, control requests). This SDK brings that model to Rust.

---

## Transport: Persistent Subprocess (HIGH)

Source: `chunk-f89nsf5q.query.js:614, 915–949`

```
claude --output-format stream-json \
       --verbose \
       --input-format stream-json \
       --await-initialize \
       --replay-user-messages
```

- One long-lived process per session. Stdin/stdout are newline-delimited JSON.
- Send a query by writing `{"type":"user","message":{"role":"user","content":[...]},"uuid":"…"}` + `\n`; the `uuid` marks the turn (see Turn boundaries).
- `--await-initialize` makes the CLI wait for the `initialize` control request before anything else.
- `Session` is `Arc<SessionInner>` with three tasks: writer (stdin), reader (stdout → subscribers, answers control requests), watchdog (waits for the CLI process to exit, then reports the stderr tail). See Lifecycle.

---

## Protocol Messages (HIGH)

Source: `chunk-20bv8pca.js` (Zod schema file, 20 000+ lines)

### Outbound (host → CLI)

| Type | Schema location | Description |
|---|---|---|
| `initialize` | line 17716–17891 `qfo` | Session init; 30+ fields |
| `user` | — | A turn prompt (`message`, `uuid`, `parent_tool_use_id`) |
| `control_response` to `hook_callback` | line 19959–19979 | Hook output (approve/block/context) |
| `control_response` to `can_use_tool` | — | Allow (with `updatedInput`) or deny a tool call |
| `background_tasks` control | line 20970–20995 | Programmatically background an agent |
| `interrupt`, `set_model`, `set_permission_mode`, `stop_task`, `get_context_usage` controls | binary control schemas | `Session` methods |

### Inbound (CLI → host)

Top-level `type`s (`protocol::InboundMessage`):

| Type | Notes |
|---|---|
| `system` | `subtype` selects the frame, see below |
| `user` | Prompt echo (`isReplay: true`, carries the prompt's `uuid`) or tool results |
| `assistant` | Complete message; content blocks `text`, `thinking`, `tool_use` |
| `stream_event` | Partial content (needs `--include-partial-messages`) |
| `result` | Turn complete: `success`, or `error_*` (line 14425–14913) |
| `control_request` | CLI asks the host: `hook_callback` (line 19959–19979), `can_use_tool`, `mcp_message` |
| `control_response` | Answer to a host control request (initialize, interrupt, …) |
| `keep_alive` | Process keepalive |

`system` subtypes:

| Subtype | Schema location | Notes |
|---|---|---|
| `init` | `chunk-hp1k7mph.js:202` | Per-turn metadata (tools, model, …) |
| `background_tasks_changed` | line 16351 | Level signal (replace semantics) |
| `thinking_tokens` | line 16902 | Extended thinking partial |
| `compact_boundary` | line 15408 | Context-compaction checkpoint |
| `model_fallback` | line 15898 | Model switched |
| `model_refusal_no_fallback` | line 15892 | Model refused, no fallback |
| `peer_message_hold` | line 15972 | Multi-session coordination; see [Peer messages](#peer-messages-high) |
| `task_started`, `task_updated`, `task_notification`, `hook_started`, `hook_response` | — | Task and hook progress |

---

## Initialize Message (HIGH)

Source: initialize zod schema in the 2.1.328 binary; claude_agent_sdk 0.1.48 `_internal/query.py:128–160`.

The first stdin line (required by `--await-initialize`) is a control request:

```json
{"type":"control_request","request_id":"req_0_…","request":{
  "subtype":"initialize",
  "hooks":{"PreToolUse":[{"matcher":"Bash","hookCallbackIds":["hook_0"],"timeout":30}]},
  "systemPrompt":"…","appendSystemPrompt":"…","agents":{…},"jsonSchema":{…}}}
```

The CLI answers `{"type":"control_response","response":{"subtype":"success","request_id":"req_0_…","response":{commands, models, account, …}}}`.
`system/init` arrives only with the first user turn.

Other top-level fields in the schema: `sdkMcpServers`, `sdkMcpServerConfigs`, `sdkMcpServerManifests`, `systemPromptSnapshot`, `planModeInstructions`, `appendSubagentSystemPrompt`, `toolAliases`, `codeRunningMcpTools`, `excludeDynamicSections`, `title`, `skills`, `promptSuggestions`, `agentProgressSummaries`, `forwardSubagentText`, `supportedDialogKinds`.
cwd, model, permission mode and resume are process-level: cwd of the child, `--model`, `--permission-mode`, `--resume`.

---

## Hook types

Claude Code 2.1.328 declares the first 33 events. Both 2.1.341 and 2.1.345 also deliver `Interrupt` and `PreSkillShellCommand` over stdio.

```
PreToolUse  PostToolUse  PostToolUseFailure  PostToolBatch  Notification
UserPromptSubmit  UserPromptExpansion  SessionStart  SessionEnd  Stop  StopFailure
SubagentStart  SubagentStop  PreCompact  PostCompact  PreModelSwitch  PostModelSwitch
PermissionRequest  PermissionDenied  Setup  TeammateIdle  TaskCreated  TaskCompleted
Elicitation  ElicitationResult  ConfigChange  WorktreeCreate  WorktreeRemove
InstructionsLoaded  CwdChanged  FileChanged  DirectoryAdded  MessageDisplay
Interrupt  PreSkillShellCommand
```

### Hook Timeouts (HIGH)

Source: `chunk-0f728242.js:432–448`

| Hook(s) | Timeout |
|---|---|
| `PreToolUse` / `PostToolUse` / `PostToolUseFailure` / `PostToolBatch` | 15 s |
| `UserPromptSubmit` / `UserPromptExpansion` | 30 s |
| `Stop` / `StopFailure` / `SubagentStop` | 120 s |
| All others | not listed in that source |

### Hook Callback IPC (HIGH)

Source: binary hook_callback + hook-output schemas; `query.py:285–300, :325–345`. Verified end-to-end by `tests/integration_test.rs`.

CLI → host: `{"type":"control_request","request_id":"…","request":{"subtype":"hook_callback","callback_id":"hook_0","input":{hook_event_name, tool_name, tool_input, …},"tool_use_id":"…"}}`

Host → CLI: `{"type":"control_response","response":{"subtype":"success","request_id":"…","response":<hook output>}}`, where the hook output is the shell-hook JSON:
`continue`, `suppressOutput`, `stopReason`, `decision` (`approve`|`block`), `systemMessage`, `reason`, `hookSpecificOutput` (`{hookEventName, additionalContext | watchPaths | …}`).

`can_use_tool` (only with `--permission-prompt-tool stdio`) uses the same envelope; the answer is `{"behavior":"allow","updatedInput":{…}}` or `{"behavior":"deny","message":"…","interrupt"?}`.

---

## CLI compatibility

The SDK starts the selected executable unchanged. Initialization and individual
control responses determine support. Version strings are diagnostic metadata.
Each turn advertises its tools in the system init frame. Code Mode detection
uses that list and requires no cached binary or CLI source matching.

## Workflow / Background Tasks (HIGH)

Source: `chunk-20bv8pca.js:16351–16369` (`M6` schema, `background_tasks_changed`), `chunk-20bv8pca.js:16307–16311` (`task_type`, `workflow_name` fields), `chunk-20bv8pca.js:20970–20978` (`fl` schema, `background_tasks` control request)

**`background_tasks_changed`** is a **level signal** (replace semantics — entire list replaces prior). Fields include `parent_task_id` for the full agent tree.

**`background_tasks` control request** (`chunk-20bv8pca.js:20970–20978`): with `tool_use_id` → backgrounds one specific task; without it → backgrounds all foreground tasks (Ctrl+B semantics). The description says: *"Each blocking tool call returns immediately with a 'running in the background' tool_result and the turn continues."*

**Workflow task type**: `task_type: "local_workflow"` in `background_tasks_changed` events (`chunk-20bv8pca.js:16307–16311`). `workflow_name` carries `meta.name` from the workflow script.

`protocol::BackgroundTask` fields: `task_id`, `run_id`, `task_type` (e.g. `"local_bash"`, `"local_workflow"`), `subagent_type`, `description`, `parent_task_id`, `ambient`, `awaited`, `off_host`. `background::TaskTree` builds the tree from `parent_task_id`.

---

## Tool Search (HIGH)

Source: search for `ENABLE_TOOL_SEARCH` in source; beta `tool-search-tool-2025-10-19` appears in `system/init.betas[]`.

Set `ENABLE_TOOL_SEARCH=1` in subprocess env to activate. Distinct from Code Mode.

---

## Architecture

```
claude-code-agent/
├── crates/agent-process/  # spawn, process tree, pipes, line framing, close, detach, adopt
├── src/
│   ├── lib.rs
│   ├── auth.rs          # interactive CLI login and status
│   ├── protocol.rs      # wire types (control envelopes, frames, hook I/O)
│   ├── session.rs       # Claude protocol over agent-process: reader loop, control requests
│   ├── agent.rs         # one prompt → AgentEvent stream, tracing span per turn
│   ├── hooks.rs         # HookRegistry: async closures → initialize `hooks` + hook_callback
│   ├── mcp.rs           # in-process MCP servers (SdkMcpServer, SdkTool) via mcp_message
│   ├── pool.rs          # SessionPool: pre-warmed sessions, idle reuse
│   ├── replay.rs        # record stdout to JSONL, replay without a process (optionally re-asking control requests)
│   ├── simulator.rs     # scripted CLI with faults and a host-side protocol checker (feature `simulator`)
│   ├── hibernate.rs     # DurableSession: close the idle process, resume it on demand
│   ├── compaction.rs    # /compact with custom instructions
│   ├── background.rs    # TaskTree over background_tasks_changed snapshots
│   ├── fs_events.rs     # FsEvent decoded from FileChanged/CwdChanged/DirectoryAdded
│   └── middleware.rs    # ready-made hook policies (ToolAllowList)
├── claude-code-agent-macros/   # #[claude_tool] → <fn>_tool_def() + <fn>_tool()
├── PROTOCOL.md          # the stream-JSON protocol and the rules the simulator checks
├── scripts/             # cli-parity.py: SDK coverage of the installed CLI's flags and requests
└── tests/               # integration_test.rs (live CLI, --ignored), replay_test.rs, macro_usage.rs,
                         # fake_cli.rs (session behaviour against a fake CLI; runs on every CI OS)
```

## Observability

The SDK emits `tracing` spans: `claude.turn` (cost_usd, input/output tokens, ttft_ms, error),
`claude.hook` (callback_id, event, tool, blocked), `claude.tool` (server, method, tool).
Export them with any subscriber, e.g. `tracing-opentelemetry` for OTLP.

## Frame shapes (verified against the 2.1.328 binary and live output)

`compact_boundary`, `model_fallback`, `background_tasks_changed`, `task_started`,
`task_updated`, `task_notification`, `thinking_tokens`, `model_refusal_no_fallback`
and `peer_message_hold` are all `{"type":"system","subtype":…}` frames.
A `result` with an `origin` field (e.g. `{"kind":"task-notification"}`) closes a turn
the CLI started itself; prompted turns have no `origin`.

## Turn boundaries

The CLI runs turns one after another; each ends with a `result`. The session runs with
`--replay-user-messages`, and every prompt carries a `uuid`, which the CLI echoes
(`isReplay: true`) inside that prompt's turn — first for a normal prompt, last for a
slash command (`/compact` echoes after `compact_boundary`). A prompt's stream therefore
holds frames since the previous `result` until its own echo arrives; a `result` before
the echo closes another turn (a queued prompt, or one the CLI started itself after a
background task finished) and the held frames are dropped.

A prompt the CLI refuses before running it (for example over `max_budget_usd`) gets a
`result` but no echo; that `result` lists the prompt in `user_message_uuids`, which also
ends its stream. A prompt cancelled while queued gets neither: the CLI sends
`command_lifecycle` with state `cancelled`, and the stream ends with
`TurnErrorKind::Cancelled`. Dropping a stream before its end cancels its prompt
(`cancel_async_message` if queued, otherwise `interrupt` for that prompt only).

## Peer messages (HIGH)

Checked live on Claude Code 2.1.347 (`tests/fixtures/peer`). The schema text in the
2.1.337 binary said the replay echo has no `origin`; the live frame has one.

- A message another session sends (`SendMessage`, over the CLI's socket; lane `socket`)
  is echoed as a `user` frame with `isReplay: true`, `isSynthetic: true`, `uuid` = the
  message's id, a string `content` holding the wrapped text, and
  `origin: {kind:"peer", from, name, fromMode, body, msg_id, verifiedLocal, verifiedPeerPid}`.
  The turn's `result` carries the same `origin`. The wrapped text is a preface, the
  `<cross-session-message from= from-name= from-mode=>` envelope and trailing
  instructions. `IncomingPrompt::peer` is read from `origin`, falling back to the envelope.
- Sender and receiver in different permission modes: the CLI first sends
  `system/peer_message_hold` with `state: held` (`cause: mode-mismatch`, `hold_id`,
  `can_deliver`, `always_scope`, plus `session_class` and `verified_pid`). No
  `command_lifecycle` is sent until it is let through. `decide_held_peer_message`
  `deliver` answers `{outcome: delivered}`; the CLI then sends `peer_message_hold`
  `released`, `command_lifecycle` `queued`, `started`, the echo, and the `result`.
  `drop` answers `{outcome: denied}` and sends `peer_message_hold` `dropped` with
  `outcome: denied`. An unknown `hold_id` answers `{outcome: gone}`.
- Same mode: no hold. The frames are `command_lifecycle` `started` (no `queued`, the
  session was idle), the echo and the `result`.
- Every `command_lifecycle` for the message uses its `uuid` as `command_uuid`.
- `set_peer_delivery` answers `{always_deliver: {session, account}}`.

How the SDK classifies a prompt: the reader looks up each `isReplay` echo's `uuid` among
the prompts the host has in flight, *before* the turn's `result` removes them, and sets
`InboundUserMessage::host_sent`. Deciding later, from a subscriber, would race with the
`result`. A prompt written with `Session::send` instead of `send_prompt` is not tracked and
so counts as foreign.

Prompt streams: `prompt()` still skips a foreign turn, so a prompt's stream is its own
turn. Two changes keep it consistent: a `peer_message_hold` is never yielded (it is about
the session and can arrive at any time; before, it surfaced as `AgentEvent::System` only
when it fell inside the turn), and an `IncomingPrompt` is yielded when the CLI merged the
message into the stream's own turn, because the model answers it there. `watch()` yields
both.

## Lifecycle

The CLI runs in its own process group (`process_group(0)`); children it starts plainly
(MCP servers, background tasks) share it. Hooks and Bash tools do not: the CLI starts
each with Node's `detached: true`, in a process group of its own (verified live: a
foreground Bash tool survived a group-only kill). While the CLI runs they are its
descendants, so `close()` reads the process table (`/proc` on Linux, `ps` elsewhere;
`crates/agent-process/src/process_tree.rs`) and collects the groups of every descendant: before closing stdin,
since an exited CLI's tools lose their parent link, and again before each signal.

`close()` closes stdin and waits up to 5 s for the CLI to exit; a CLI kept alive by
background tasks then gets SIGTERM, then SIGKILL, sent to its group. Then the CLI's
group and the collected tool groups get SIGTERM, and SIGKILL after 2 s if still there.
The CLI's group is signalled even when the CLI already died, for the children it left
(MCP servers). The process table is not read for a CLI that was already reaped: its
pid may belong to another process by then. `close()` runs in a task of its own, so it
completes when its caller is dropped, as a hook or tool handler calling it is once the
CLI exits. After `close()`, requests fail with `Closed`, not `ProcessExited`.

Dropping the last Session clone without `close()` reads the process table and sends
SIGTERM to the CLI's group and its tool groups on the dropping thread (no Tokio runtime
needed), then a cleanup thread sends SIGKILL to what is left after the grace periods.
For a CLI that already died only its own group is signalled. Reading the table blocks
the dropping thread (`ps` on macOS, about 60 ms); it cannot move to another thread,
because the CLI must not get SIGTERM before its tools are found, and a host that exits
right after the drop would end that thread first.

On Windows the CLI runs in a job object (`win32job`, `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)
and every process it starts joins it. `close()` ends the job after the grace period,
whether or not the CLI exited by itself; dropping the session closes the job, which
ends what is in it. If the job cannot be set up, `taskkill /T /F` on the CLI's process
tree is the fallback, which misses processes the CLI left behind once it exited.

A random per-launch environment marker identifies orphaned processes reparented
to PID 1. The SDK considers processes of the same user started since launch,
checks the marker again before escalation and signals only matching PIDs.
On macOS, `track_shell_children` uses the CLI shell prefix to keep a private
file open on fd 9. The SDK checks the file and descriptor using lsof before
each signal. This covers system binaries whose environment macOS hides.
Processes that close the descriptor and clear the marker can escape cleanup.
Replay creates no marker and performs no orphan scans.

Exit is detected from the process, not from stderr or stdout EOF: a tool the CLI
started can inherit either pipe and hold it open after the CLI is gone. `is_alive()`
turns false at the exit. stderr drains in its own task and gets 500 ms after the exit
to deliver its last lines; a panicking `on_stderr` is logged and the drain continues.
After the exit is recorded the reader keeps reading stdout only while lines keep
coming (100 ms each), then ends as at EOF.

When stdout ends, the CLI exits, or the reader task panics, a drop guard ends every
subscriber stream, fails every pending control request, and aborts the handlers still
running for the CLI's control requests (a `can_use_tool` waiting on a UI has no CLI
left to answer). Handlers are owned by the session, so one that captures a `Session`
keeps it alive forever; handlers capture `Session::downgrade()` instead.

Every control request, its stdin write included, is bounded by `control_timeout`: a
hung CLI stops reading stdin and the pipe fills. The prompts in flight (`is_busy()`,
the pool's reuse check) are tracked by uuid. A `result` ends every prompt it lists in
`user_message_uuids` (several when the CLI merged prompts sent close together into one
turn); a `result` that lists none and has no `origin` ends the oldest. A
`command_lifecycle` "cancelled" frame, and the replies of `interrupt_all` /
`cancel_prompt` (handled in their own task), end prompts withdrawn from the queue. A
prompt future dropped before its write removes its prompt.

Each session gets its own copy of every `SdkMcpServer`'s cancel registry: each CLI
numbers its JSON-RPC requests from 0, so one registry shared by pooled sessions let a
cancel from one session stop another's call. Every control request runs in a task of
its own, so a `tools/call` is registered for cancellation by the reader before its task
starts: a `notifications/cancelled` on a later line always finds it. Entries are tagged
per call, so a finished call never unregisters a newer one that reused its id (a
reconnected MCP client numbers from 0 again). `set_mcp_servers` keeps the registry of
every server the CLI keeps, so calls running on it stay cancellable; while the CLI
switches, old and new servers both answer, and the old list comes back if the CLI
refuses.

## Event fanout

The reader gives each lossless subscriber an unbounded channel.
Optional observers created with `subscribe_bounded(capacity)` have a separate
bounded queue. The reader disconnects a full observer and marks it as lagged
without blocking other subscribers. No frame is dropped for a slow consumer: a lost echo or `result` would hang
the turn. The cost is memory: a subscriber that is never polled buffers every frame,
so `subscribe()` and `Agent::watch()` streams are polled or dropped. A frame of a
known type that fails to decode is delivered as `InboundMessage::Other` with its raw
JSON; an undecodable `result` still ends its turn, keeping its `user_message_uuids`. A
stdout or stderr line that is not UTF-8 is decoded lossily rather than ending the
stream. When stdout ends, all subscriber channels close and in-flight streams end
with `Error`. Frames with `parent_tool_use_id` belong to a subagent: their events reach
the parent turn's stream wrapped in `AgentEvent::Subagent`.

## Tool aliasing


`chunk-hp1k7mph.js:69–70`: `gt = "Agent"`, `sf = "Task"` (`chunk-6r0zxzh1.js:3,15`). The init frame lists the tool `"Agent"` as `"Task"`. Custom aliases are set with `Initialize::tool_aliases`.

---

## Protocol notes (not implemented by the SDK)

Found in the binary; the SDK does not use them yet.

### `sdkMcpServerManifests` (HIGH)

Source: `chunk-20bv8pca.js:17732–17752` (schema + docstring), `chunk-20bv8pca.js:18054` (response field `sdk_mcp_manifests_parked`)

Pre-load MCP server handshake results in the `initialize` message to skip N×2 round-trips at startup. The docstring at 17747 says: *"MCP handshake results the host already obtained from its in-process servers by delivering initialize + notifications/initialized (+ tools/list) to them itself before writing this request. For each such server the CLI answers its own MCP client's initialize and first tools/list from these results and skips the notifications/initialized round trip."*

Response field `sdk_mcp_manifests_parked` reports per-entry outcome: `"parked"` | `"already_connected"` | `"protocol_version_mismatch"` | `"malformed"` | `"not_honoured"` (`chunk-20bv8pca.js:18054`).


### Semantic compaction via `PreCompact` (LOW: not verified)

Source: `chunk-20bv8pca.js` hook list; `compact_boundary` schema line 15408

When context nears the limit, the CLI fires a `PreCompact` hook before compacting. A host might steer or replace the summary from that hook; this is unverified. `compaction::compact` covers the verified path: `/compact <instructions>`.

### Device hook registration (HIGH)

Source: `chunk-zhqawkqb.createDeviceHooksWorker.js`

Protocol: `register_device_hooks` with `instance_id`, `hooks[]`, `templates[]`, `worker_epoch`.
Lease: 300 s. Response: `status`, `lease_s`, `lease_expires_at`, `accepted`, `ignored`, `ignored_ids`, `replaced_owner`.
