# Codex app-server: process, transport, accounts, history

Research for the `codex-agent` Rust crate. Source: `openai/codex` at tag `rust-v0.179.0`
(a local clone).

Paths are relative to `codex-rs/` unless they start with `sdk/`. Confidence: **HIGH** = read in
source, **MEDIUM** = inferred from source or read only in docs, **LOW** = guess to verify.
Nothing here was run: every behavior claim is from reading code.

## 0. What shapes the SDK design

| Finding | Consequence |
|---|---|
| In stdio mode, stdin EOF ends the server and aborts running turns | Surviving a host crash needs the unix-socket server; surviving a re-exec needs fd handoff |
| Tool commands run in their own session | Killing the app-server's process group does not kill them |
| The unix socket speaks WebSocket, and `proxy` relays raw bytes | A JSONL codec cannot talk to the daemon |
| One account per process | Multi-account = one process per `CODEX_HOME` |
| Transport overload is `-32001` with no `data` | The Python SDK's retry helper does not match it |
| Approvals pending on a thread are re-sent on `thread/resume` | Reconnect and handoff can recover them |

## 1. Transports

| `--listen` | Framing | Clients | Source |
|---|---|---|---|
| `stdio://` (default) | one JSON per line | 1; EOF = process exit | `app-server-transport/src/transport/mod.rs:123-168`, `app-server/src/lib.rs:867` |
| `unix://[PATH]` | WebSocket over the unix socket | many | `app-server-transport/src/transport/unix_socket.rs:197`, `:239` |
| `ws://IP:PORT` | WebSocket, one JSON per text frame | many | `transport/mod.rs:159-164` |
| `off` | none | remote control only | `transport/mod.rs:155` |

All HIGH.

- Default unix path: `$CODEX_HOME/app-server-control/app-server-control.sock`, mode `0600`
  (`transport/mod.rs:56-57,67-73`; `unix_socket.rs:34`). HIGH
- WebSocket listeners reject requests with an `Origin` header and refuse a non-loopback bind
  without `--ws-auth` (`transport/websocket.rs:108`, `:168-172`). Auth modes are
  `capability-token` and `signed-bearer-token` (`websocket-auth/src/lib.rs:33-34,189-202`). HIGH
- Messages are JSON-RPC shaped but carry no `"jsonrpc": "2.0"` field
  (`app-server-protocol/src/rpc.rs:1-2`). HIGH
- A line that does not parse is logged and dropped with no reply
  (`transport/mod.rs:214-218`; `transport/stdio.rs:160-162`). HIGH. The SDK needs its own request
  timeout.
- `initialize` is once per connection: a second one fails `Already initialized`, anything before
  it fails `Not initialized` (`app-server/src/request_processors/initialize_processor.rs:63,144`;
  `app-server/src/message_processor.rs:1057`). HIGH

### Daemon and proxy

- `codex app-server daemon start|restart|update|stop|version|bootstrap|enable-remote-control|disable-remote-control`,
  each printing one JSON object. Declared experimental. State in `$CODEX_HOME/app-server-daemon/`
  (`app-server-daemon/README.md`, "Commands" and "State"). MEDIUM (docs)
- The daemon can auto-update and restart itself; a restart may interrupt turns. Grace period
  `shutdownGraceSeconds`, default 60, max 300 (same README). MEDIUM
- Shared daemon clients inherit the daemon's environment; there is no per-client environment
  (same README, "Platform support"). MEDIUM
- A daemon-managed server (unix transport **and** the hidden `--managed-daemon` flag,
  `app-server/src/lib.rs:542-543`; `app-server/src/main.rs:81-83`) saves loaded thread ids and
  interrupted turns to `app-server-daemon/loaded-threads.json` at shutdown and reloads them at
  start (`app-server/src/daemon_thread_recovery.rs`,
  `app-server-transport/src/daemon_recovery.rs`). HIGH
- `codex app-server proxy [--sock PATH]` copies bytes between stdio and the control socket
  (`cli/src/app_server_proxy.rs:14-47`; `cli/src/main.rs:1626-1636`). It does no framing, so the
  caller must do the HTTP upgrade and WebSocket frames through it. HIGH (relay), MEDIUM (conclusion)

## 2. Many threads in one process, or one process per thread

One process serves many threads; `thread/loaded/list` lists them
(`app-server-protocol/src/protocol/common.rs:955`). HIGH

| Shared by all threads of a process | Source | Conf. |
|---|---|---|
| Account and token cache (one `AuthManager`) | `app-server/src/lib.rs:609-610` | HIGH |
| `CODEX_HOME`, inherited environment | `utils/home-dir/src/lib.rs:13` | HIGH |
| Process-wide feature toggles (`experimentalFeature/enablement/set`) | `app-server/README.md:383,1265` | MEDIUM |
| Global request queues: some methods are serialized process-wide | `app-server/src/request_serialization.rs` (`RequestSerializationQueueKey::Global`) | HIGH |
| Outbound router: on stdio it awaits the writer, so a slow reader stalls every thread | `app-server/src/transport.rs:154-220` | HIGH (await), MEDIUM (stall reaches turns) |
| Crash, forced kill, update restart | follows from one process | HIGH |

Per thread: cwd, model, approval policy, sandbox, base/developer instructions and a `config`
override map are parameters of `thread/start` and `thread/resume`
(`app-server-protocol/src/protocol/v2/thread.rs:411-484`). HIGH. Per-thread environment variables
for tool commands: not checked; LOW that `config` shell-environment keys cover it.

Lifecycle of a loaded thread:

- A thread is unloaded after `thread_unload_delay_secs` (default 60) once it has no subscriber
  and is not active (`core/src/config/mod.rs:4487-4488`;
  `request_processors/thread_lifecycle.rs:75-91`). Subscribers then get `thread/closed`
  (`thread_lifecycle.rs:660-800`). HIGH
- `thread/unsubscribe` returns `notLoaded | unsubscribed | notSubscribed`
  (`request_processors/thread_processor.rs:1303-1332`). HIGH
- A resume that races the unload fails `thread <id> is closing; retry thread/resume...`
  (`thread_lifecycle.rs`, `thread_closing_for_resume`). HIGH. The SDK should retry it.
- A new thread is auto-subscribed by every initialized connection, not only its creator
  (`app-server/src/lib.rs`, `thread_created_rx` arm, excluding the message-board client). HIGH

**Across processes**: two processes on one `CODEX_HOME` cannot both write a thread. A file lock
under `thread-writer-locks/<threadId>.lock` yields `thread <id> already has an active writer`
(`rollout/src/writer_lock.rs:20,100`; `thread-store/src/local/mod.rs:416-433`). HIGH. They share
rollouts and SQLite databases, so "one process per thread" is possible but not isolated storage.

**Recommendation** (MEDIUM): make the SDK's unit a `Server` (one child, one `CODEX_HOME`) with
many `Thread` handles, and let the caller choose how many servers. One per thread buys crash and
slow-reader isolation at the cost of N copies of MCP servers, model catalog refresh, and N
processes refreshing one token.

## 3. Backpressure and overload

- Internal channels hold 128 messages (`transport/mod.rs:24`). HIGH
- Inbound queue full: a **request** gets `{"code":-32001,"message":"Server overloaded; retry later."}`
  with no `data`; if the outbound queue is also full the error is dropped and the request never
  gets an answer. Responses and notifications wait instead (`transport/mod.rs:220-259`). HIGH
- Outbound, stdio: no disconnect; the router awaits the writer (`app-server/src/transport.rs:142`,
  `:201-217`). HIGH
- Outbound, WebSocket (unix or ws): queue of 32768, and a client that fills it is
  **disconnected** (`transport/websocket.rs:56,242`; `app-server/src/transport.rs:201-212`). HIGH
- `thread/search/partial` is the one notification dropped under pressure
  (`app-server/src/transport.rs`, `optional_progress`). HIGH
- Python SDK: `is_retryable_error` requires `server_overloaded` in `data`
  (`sdk/python/src/openai_codex/errors.py:61-124`), so it misses the transport `-32001` above.
  HIGH. That `data` form is the model/turn overload. Our SDK should treat code `-32001` as
  retryable by itself.
- Turn admission during drain fails `-32600` with `data.reason = "serverShuttingDown"`
  (`app-server/src/error_code.rs`). HIGH
- The official Rust clients keep the consumer event queue **unbounded** so that unread
  notifications never block a response (`app-server-client/src/lib.rs:14-21`;
  `app-server-remote-client/src/remote.rs:270`). HIGH. Copy this property: one reader task that
  never awaits the consumer or an approval handler.

## 4. Shutdown, orphans, process trees

### Server shutdown

| Trigger | stdio | unix / ws | Source |
|---|---|---|---|
| stdin EOF | abort turns, clean up, 45 s watchdog | n/a | `transport/stdio.rs:181-189,223-237`; `lib.rs` `stdio_connection_closed` |
| SIGTERM (unix) | same as EOF | drain: wait for running turns; a second one forces | `stdio.rs:83-100`; `lib.rs:230-330` |
| SIGINT / Ctrl-C | no handler found: default kill | like SIGTERM | `lib.rs:868-869,1176` |
| SIGHUP | no handler found: default kill | drain only, never forces | `lib.rs:236-242` |
| Windows Ctrl-C | not checked for stdio | drain, second forces | `lib.rs:245-256` |

EOF and SIGTERM HIGH. "Default kill" for SIGINT/SIGHUP on stdio is MEDIUM (the signal future is
gated off in single-client mode). Thread shutdown is bounded to 10 s
(`thread_processor.rs:1588-1599`). HIGH. Tests: `app-server/tests/suite/v2/connection_handling_stdio_tests.rs`
(`stdio_shutdown_terminates_commands_and_children`) and `connection_handling_websocket_unix.rs`. HIGH

### Child processes

- Non-TTY tool commands are spawned in a new session, TTY ones call `setsid`
  (`utils/pty/src/pipe.rs:160`; `utils/pty/src/pty.rs:627`). HIGH
- Parent-death signal is Linux only (`pipe.rs:163-164`; `utils/pty/src/process_group.rs:33-56`;
  `core/src/spawn.rs:121-128`), and it is SIGTERM to the direct child. HIGH
- So on macOS, `SIGKILL` of the app-server leaves running commands alive, and `killpg` on the
  app-server's group does not reach them. Graceful shutdown does: session shutdown calls
  `terminate_all_processes` (`core/src/session/handlers.rs:560-575`). HIGH (mechanism), MEDIUM
  (end result, not reproduced).
- A closed connection terminates that connection's `command/exec` and process-exec children
  (`app-server/src/command_exec.rs:394-420`; `message_processor.rs:958-995`). HIGH
- MCP stdio servers: a process-group guard on unix, a no-breakaway Job Object on Windows
  (`rmcp-client/src/stdio_server_launcher.rs:395-520`). HIGH
- Windows: commands get a Job Object with `KILL_ON_JOB_CLOSE | BREAKAWAY_OK`, so killing the
  server closes the handle and ends members; breakaway processes and a descendant created before
  assignment can escape (`utils/pty/src/win/job.rs:70-100`; `pipe.rs:176-190`). HIGH

**SDK `close()`** (recommendation, MEDIUM): `turn/interrupt` if wanted, close stdin, wait at
least 15 s, then SIGTERM, then SIGKILL the group. The Python SDK closes stdin, immediately sends
SIGTERM, waits 2 s and kills (`sdk/python/src/openai_codex/client.py:283-297`, HIGH), which can
cut cleanup short (MEDIUM). Spawn with `process_group(0)` so a terminal Ctrl-C to the host does
not kill the server (on stdio that would orphan commands).

## 5. Handing a running app-server to a re-exec'd host

Verdict: **feasible over stdio with fd handoff** (MEDIUM: no code path forbids it, nothing tested).
The existing model is `Session::detach`/`adopt` in `claude-code-agent/src/session.rs:105-160,1112-1180`.

Why it works:

- The server only knows its pipes. While fds stay open it sees no EOF, and after `exec` it is
  still the host's child. HIGH (server side `stdio.rs:118-190`)
- The connection stays initialized with its thread subscriptions; the adopter must **not** send
  `initialize` again (`initialize_processor.rs:63`). HIGH
- While nobody reads stdout the server blocks on backpressure and does not drop or disconnect
  (`app-server/src/transport.rs:201-217`). HIGH. Turns may stall during the gap. MEDIUM
- In-flight server requests stay pending under their integer id until answered
  (`app-server/src/outgoing_message.rs:502-505,809-838`). The adopter answers with the same id. HIGH
- `thread/resume` on a running thread re-sends that thread's pending requests to the caller
  (`thread_lifecycle.rs:1411-1420`; `outgoing_message.rs:643-713`), so the adopter can rebuild
  them instead of persisting full params. HIGH. Excluded: user-verification requests, and
  requests with no thread id.

State to carry (equivalent of `Detached`):

1. pid and the three pipe fds; unread stdout bytes (raw, may end mid-UTF-8); no half-written stdin line.
2. Next client request id, continuing the counter. MEDIUM that reuse of an in-flight id is harmful.
3. Client requests still awaiting a response (their responses will reach the adopter).
4. Unanswered server requests: id, method, params.
5. `initialize` response (`userAgent`, `codexHome`, platform) and capabilities sent.
6. Per thread: id and active turn id (also recoverable from `thread/read`).

Limits:

- `account/chatgptAuthTokens/refresh` times out after 10 s and has no thread id
  (`app-server/src/external_auth.rs:18,44-60`). HIGH. Only relevant with external tokens.
- A handler that already started a `item/tool/call` (dynamic tool) would run twice if replayed.
  MEDIUM. Apply the same grace-then-carry rule as the Claude SDK.
- Windows: handles must be inherited or duplicated as in the Claude SDK; the app-server's own
  jobs live inside it, so only the SDK's job handle moves. MEDIUM
- Do not set `kill_on_drop`.

A **crash** of the host closes stdin and ends everything. The unix-socket server survives that:
reconnect, `initialize`, `thread/resume`. Disconnect does not cancel pending thread requests
(`outgoing_message.rs:434-456` clears request contexts only), and resume replays them; for items,
resume sends `item/started` for unfinished ones with text so far and the last 20000 characters of
command output, best effort (`app-server/README.md:57-66`). MEDIUM (not run). A thread waiting on
approval counts as active, so it is not unloaded. MEDIUM

## 6. CODEX_HOME, authentication, accounts

- `CODEX_HOME` if set must exist and be a directory, else `~/.codex`
  (`utils/home-dir/src/lib.rs:6-35`). HIGH
- SQLite files (`state_5.sqlite`, `logs_2.sqlite`, `goals_1.sqlite`, `memories_1.sqlite`,
  `queue_1.sqlite`, `state/src/sqlite.rs:50-54`) live in the sqlite home, which
  env/config can move (`core/src/config/mod.rs:304-306`). HIGH

### Modes

`ApiKey, Chatgpt, chatgptAuthTokens, headers, agentIdentity, personalAccessToken, bedrockApiKey,
bedrockAccessKeys` (`app-server-protocol/src/protocol/common.rs:27-64`). HIGH

`account/login/start` variants: `apiKey`, `chatgpt` (browser, returns URL), `chatgptDeviceCode`,
experimental `chatgptAuthTokens`, `amazonBedrock`, `amazonBedrockAccessKeys`
(`protocol/v2/account.rs:78-143`). HIGH. Then `account/login/completed`, `account/login/cancel`,
`account/logout`, `account/read` (returns `apiKey | chatgpt{email, planType, workspaceName} |
amazonBedrock`, plus `requiresOpenaiAuth`; `account.rs:24-44,659-667`). HIGH

Load order: `CODEX_API_KEY` env (only where enabled), in-memory external tokens,
`CODEX_ACCESS_TOKEN` env, stored auth (`login/src/auth/manager.rs:1687-1760`). HIGH.
**app-server disables `CODEX_API_KEY`** (`app-server/src/lib.rs:609-610`). HIGH.
`CODEX_ACCESS_TOKEN` is still honored.

Storage: `cli_auth_credentials_store` = `file` (default, `$CODEX_HOME/auth.json`), `keyring`,
`auto`, `ephemeral` (`config/src/types.rs:151-164`). Keyring service `Codex Auth`, key
`cli|<sha256(canonical CODEX_HOME)[..16]>` (`login/src/auth/storage.rs:425-441`), so separate
homes stay separate in the keyring too. HIGH

### Refresh

- Proactive when the access token expires within 5 minutes, or if expiry is unreadable, when the
  last refresh is over 8 days old (`manager.rs:252-253,3910-3928`). HIGH
- One refresh at a time per process; it reloads from storage first and skips if another process
  already changed the token, and refuses if the account id changed (`manager.rs:3708-3757`).
  Writes are serialized across processes with `auth.lock` (`storage.rs:204-222`). HIGH
- The network refresh itself is not shown to be under the file lock, so two processes can race
  and one gets `refresh_token_reused` (`manager.rs:1995`). MEDIUM
- With `chatgptAuthTokens` the server asks the client through
  `account/chatgptAuthTokens/refresh` `{reason, previousAccountId}` and expects
  `{accessToken, chatgptAccountId, chatgptPlanType}` within 10 s (`account.rs:337-357`). HIGH.
  Marked "OpenAI internal use only"; do not build a public feature on it.

### Multiple accounts

One `CODEX_HOME` per account, one server per home (HIGH: single `AuthManager`; no account
parameter on thread methods seen). Separate homes also separate config, MCP setup, skills and
history. To share history while separating credentials is not supported by a setting found here
(LOW); symlinking `sessions/` is a workaround and should not be an SDK feature.

`currentAccountOnly: true` on `thread/list` scopes history to the current ChatGPT login inside a
shared home (`app-server/README.md:121-131`). MEDIUM

### Limits and usage

- `account/rateLimits/read`: `ordinaryUsageAllowed`, `rateLimits`, `rateLimitsByLimitId`,
  `rateLimitResetCredits`, `accountId`, `rateLimitUpsell` (`account.rs:392-406`). Each window is
  `{usedPercent, windowDurationMins, resetsAt}` (`account.rs:950-956`). Do not infer recovery
  from percentages (`account.rs:393-395`). HIGH
- `account/rateLimits/updated` is **sparse**: merge into the last read, a null does not clear
  (`account.rs:850-855`). HIGH
- `account/usage/read`: `summary`, `dailyUsageBuckets`, optional `threadUsage`
  (`account.rs:509-516`). HIGH
- `account/rateLimitResetCredit/consume` spends a credit (`common.rs:1547`). The SDK should not
  call it implicitly.

## 7. Rollout files and history import

- Path: `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<YYYY-MM-DDTHH-MM-SS>-<threadId>.jsonl`, or
  `..._<rolloutId>.jsonl` after `thread/revert` (`rollout/src/recorder.rs:1682-1704`;
  `rollout/src/rollout_file_name.rs:41-84`). Archived: `archived_sessions/`
  (`rollout/src/lib.rs:95-96`). HIGH
- Files older than 7 days may be compressed to `.jsonl.zst` by a background worker
  (`rollout/src/compression.rs:26,372,1005`). HIGH for the code; whether the worker is enabled by
  default was not checked (LOW).
- Line: `{timestamp, ordinal?, type, payload}` (`history/src/lib.rs:701-707`); item kinds include
  SessionMeta, ResponseItem, Compacted, TurnContext, TokenUsageRecord and others
  (`history/src/lib.rs:453-470`). HIGH
- Also `session_index.jsonl` (`rollout/src/session_index.rs:23`) and `state_5.sqlite` metadata. HIGH
- Two history modes: `legacy` and `paginated`; old files default to legacy
  (`protocol/src/protocol.rs:941-962,6790`). New non-ephemeral threads default to **paginated**
  when the state DB exists (`thread_processor.rs:1770-1773`; `thread-store/src/local/mod.rs:926-928`). HIGH

**Recommendation** (MEDIUM): import through the API, never by parsing rollouts. The format mixes
model-wire items, has two modes, may be compressed, and reverts create extra files.

| Method | Use | Notes |
|---|---|---|
| `thread/list` | discovery | cursor paging, `cwd`, `archived`, `sortKey`, `searchTerm`; **`sourceKinds` omitted = interactive only**; local server rejects `originators` |
| `thread/read` | metadata, optionally all turns (`includeTurns`) | works without loading; full hydration deprecated for paginated threads |
| `thread/turns/list` | page turns | `itemsView` |
| `thread/items/list` | page items | answers `method not found` when the store cannot (legacy) |
| `thread/resume` | load and subscribe | `excludeTurns` for a cheap resume |

Sources: `protocol/v2/thread.rs:1530-1610,1887-1897,2024-2042`;
`app-server/src/filters.rs:6-15`; `thread_processor.rs:2992,4051`. HIGH. For an import: pass every
source kind explicitly; follow `nextCursor` until null; `-32603` from a list is not end of
history (`app-server/README.md:168-173`, MEDIUM); fall back to `includeTurns` on legacy threads.

## 8. How the official clients drive the server

### `sdk/python` (`sdk/python/src/openai_codex/`)

- Spawns `codex [--config k=v]... app-server --listen stdio://` from a pinned runtime package
  (`client.py:235-281`). HIGH
- `initialize` with `experimentalApi: true`, then the `initialized` notification. HIGH
- One reader thread; responses matched by UUID id; turn notifications routed per turn, with
  events that arrive before the `turn/start` response buffered (`client.py` `_start_turn`,
  `_message_router.py:145-176`). HIGH. Our SDK has the same race.
- A per-thread lock around turn start (`client.py` `_thread_start_lock`). HIGH
- Server requests are handled **synchronously on the reader thread**, and the default handler
  **accepts** command and file-change approvals (`client.py` `_reader_loop`, `:833-839`). HIGH.
  Do not copy either; default to decline and run handlers off the reader.
- stderr drained into a 400-line ring (`client.py:229`). HIGH
- Unknown notifications and ones that fail validation become `UnknownNotification`
  (`client.py` `_coerce_notification`). HIGH. Copy this.
- Public surface to match or exceed: login (api key, ChatGPT, device code), account, logout,
  thread start/list/resume/fork/archive/read/set_name/compact, turn run/steer/interrupt, models,
  goal operations, overload retry (`api.py:78-900`, `retry.py`). HIGH

### `app-server-client` and `app-server-remote-client`

- In-process variant: same protocol over channels, links the whole server
  (`app-server-client/README.md`). Not usable for us without depending on Codex crates. HIGH
- Remote variant: connect and initialize timeouts 10 s, frames up to 128 MiB, unbounded event
  queue, `Lagged` and `Disconnected` events, rejects unknown server requests, treats duplicate
  request ids as an error (`app-server-remote-client/src/remote.rs:67-69,270,288,879-1015`). HIGH
- Server replies go through a single-use handle bound to the originating connection
  (`app-server-client/src/server_request.rs`). HIGH. Good model: an approval cannot be answered
  twice or on the wrong connection.

## 9. Simulator and test double

| Building block | What it gives | Source |
|---|---|---|
| Mock Responses API (wiremock): scripted SSE sequence or repeating answer | drive the real server with no model | `app-server/tests/common/mock_model_server.rs` |
| Event builders (`ev_assistant_message`, `ev_exec_command_call`, `ev_function_call`, `sse_failed`, ...) | the SSE wire shapes | `core/tests/common/responses.rs:850-1185` |
| Gated SSE server (`StreamingSseChunk { gate, body }`) | deterministic interleaving, interrupt mid-stream | `core/tests/common/streaming_sse.rs:15-60` |
| `TestAppServer` harness: temp `CODEX_HOME`, stdio, typed helpers | reference for our harness | `app-server/tests/common/test_app_server.rs:150-320` |
| Mock provider config (`model_providers.<id>.base_url`, `wire_api = "responses"`) | point a stock binary at the mock | `app-server/tests/common/config.rs:142-147` |
| Std-only loopback Responses server | small example to port | `app-server-test-client/src/loopback_responses_server.rs` |
| Schema generation: `codex app-server generate-json-schema` | types and conformance | `cli/src/main.rs:1651-1657`, `app-server-protocol/schema/` |
| 195 files of v2 integration tests | behavior reference | `app-server/tests/suite/v2/` |

All HIGH. `--disable-plugin-startup-tasks-for-tests` and `CODEX_APP_SERVER_DISABLE_MANAGED_CONFIG`
exist only in debug builds (`app-server/src/main.rs:71-75,159-167`), so a release binary under
test can still read the machine's managed config. HIGH

Proposed two layers (MEDIUM):

1. **Fake app-server** (Rust, in this repo): speaks our protocol types over an in-memory or pipe
   transport, scripted. Deterministic for SDK logic: out-of-order responses, notifications before
   the `turn/start` response, `-32001`, half lines, EOF mid-turn, approval replay, detach/adopt.
2. **Conformance**: real `codex` binary + isolated `CODEX_HOME` + mock Responses server. Not
   fully deterministic (thread ids, timestamps, cross-thread ordering), so assert shapes and
   per-turn order. The same scripts should run against layer 1 to keep the fake honest.

## 10. Coverage and open checks

Read: transport crate (stdio, mod, unix bind/accept; websocket by search), app-server main loop,
outbound routing, server-request registry, unload logic, daemon README, parts of auth, rollout,
PTY spawn, Python client, excerpts of `app-server/README.md` (about 420 of 1477 lines plus
searches). Not read: remote control transport, exec-server, sandbox helpers on Windows and Linux,
most of the 195 test files.

To verify by running, before the design depends on it:

1. Re-exec handoff over stdio with a pending approval (section 5).
2. `kill -9` of the app-server on macOS during a long command (section 4).
3. SIGINT and SIGHUP on a stdio server (section 4).
4. Reconnect to a unix-socket server with a pending approval (section 5).
5. Two processes on one `CODEX_HOME` refreshing tokens (section 6).
6. Whether rollout compression is on by default (section 7).
