# `codex-agent`: a Rust SDK for Codex, beside `claude-code-agent`

Status: approved as drafted, 2026-12-25.
Date: 2026-12-25.

Evidence is in `../../codex-research/`: `protocol.md` (P), `control.md` (C), `runtime.md` (R).
A reference like "P §9" points at that section. Most claims come
from reading source at `rust-v0.179.0`; `protocol.md` also observed behaviour against a mock model.

## Intent

Support Codex with as many features as possible, on an SDK built as thoroughly as
`claude-code-agent`, sharing the process handling.

## Goals

1. Every method in the experimental schema reachable and typed. The schema leaves out three legacy
   requests and two internal notifications (P §5); those are not covered.
2. Typed, ergonomic API for chat, control, extensions, accounts and history.
3. The same process guarantees as the Claude SDK: whole tree ends on close and drop, detach and
   adopt across an `exec`.
4. Deterministic tests without a model.

## Non-goals

- Adapters in applications that use the SDK. Their design follows milestone 2, when the event shapes are proven.
- One common trait over Claude and Codex. `codex-agent` speaks Codex's own model.
- Depending on any Codex crate.
- Ports of `runtime/`, `proxy`, `my-claude`: no need for them is known.

## Anti-goals

- A closed enum that makes a newer server break decoding.
- Approving anything that no handler decided. The official Python SDK accepts command and file
  approvals by default (P §1, finding 11).
- Changing `claude-code-agent`'s public API or the serialized shape of `Detached`.

## Approaches

| Layout | Trade-off |
|---|---|
| **One repo, three crates (chosen)** | Shared process code, separate versions. Costs one extraction refactor |
| Rename and merge with feature flags | Every downstream import and the published name change; one side can break the other |
| Separate repo | Fastest start, process bugs fixed twice |

| Wire types (my call) | Trade-off |
|---|---|
| **Own small generator over the checked-in experimental schema** | Adds `Unknown` variants and `null`-versus-absent; we maintain the generator |
| `typify` plus patching | Fails on two types, closed `ThreadItem`, loses "null clears" (P §10) |
| `codex-app-server-protocol` crate | About 784 packages (estimate from manifests), closed enums, git forks (P §10) |

## Layout

```
claude-code-agent/              root package stays where it is
├── crates/agent-process/       spawn, tree, pipes, line framing, close, detach, adopt
└── crates/codex-agent/
    ├── schema/                 experimental schema of the pinned Codex, method table
    ├── src/protocol/           generated; never edited by hand
    ├── src/                    server, thread, turn, handlers, accounts, history
    └── tests/
```

## `agent-process`

Move the process code out of the Claude SDK, with its invariants (close ordering, detach ordering,
`Drop` without a Tokio runtime). Claude's request correlation and approval handling stay put;
`codex-agent` writes its own and they are merged only if the two turn out the same.

Orphan marking takes the env key as a parameter. Codex tool commands start their own session, and
on macOS close inherited descriptors, so only the env nonce works for Codex. User config
can strip the nonce; the SDK restores it through `shell_environment_policy.set` and documents that
`include_only` still removes it.

Milestone 0 also updates the maintenance bot (`scripts/codex/candidate.py` and its workflow) so it
can patch the new crates.

Done when `claude-code-agent`'s tests pass unchanged and a restart across an `exec` keeps a live Claude
session on the new revision.

## `codex-agent`

**Objects.** `Server` is one app-server process (one `CODEX_HOME`, one account) holding many
`Thread`s. The caller chooses how many servers to run (R §2). A `Turn` ends only on
`turn/completed`, transport loss, or the thread being closed, archived, deleted or unsubscribed from (Codex
can drop `turn/completed` then), and then closes every item still open (P §1).

**Three layers.**
1. Generated types plus `request(method, params)` raw escape hatch. Gives goal 1.
2. Core: connect, initialize, route by thread and turn, buffer events that arrive before the
   response naming their id, accept unknown child thread ids (subagents, C §7), answer every
   server request. Timeouts are set per method, with none where the reply waits for work to end
   (`command/exec`, `turn/interrupt`, P §7). Retries, with backoff: `-32001`, and a resume that
   loses the race with a thread unload ("is closing", R §2).
3. Typed wrappers by domain (table below).

**Defaults.** `experimentalApi: true`, with opt-out. `approvalsReviewer` always sent (`user`).
A handler answers, declines or abstains. With no handler, a server the SDK owns gets a decline;
on a shared connection (daemon, unix, ws) the SDK abstains, because the first answer wins and a
decline would beat a person answering elsewhere. Abstain exists from milestone 1. Unknown server
requests get a JSON-RPC error on an owned server. The SDK connects to a daemon; it does not start
or stop one. No automatic
resubmit of a failed turn: it may have run commands. Never set `bypass_hook_trust`.

**Versions.** One pinned Codex version per release. Parse the server version from `userAgent` and
warn outside the range. Unknown method maps to `Unsupported`. After start or resume, compare the
effective settings with those requested: a loaded thread ignores overrides silently (C §8).
A daemon and a CLI on one machine can be different versions.

**Tools.** Dynamic tools (experimental, fixed at thread start, not inherited by subagents) and
registration of an MCP server per thread (inherited by subagents, usable from hooks) (C §3-4).
The SDK registers a URL the caller already serves; it hosts no MCP server of its own, so dynamic
tools are its in-process route.

**History.** Through `thread/list` and reads, never by parsing rollout files (R §7). Threads made
this way are listed as `vscode`, so the caller keeps its own ids (P §1, finding 14).

**Safety.** `fs/*`, `process/spawn` and `thread/shellCommand` run unsandboxed (P §1, finding 13).
Their wrappers sit under an explicitly named `unsandboxed` module.

## Parity with `claude-code-agent`

| Claude capability | Codex | Milestone |
|---|---|---|
| Spawn, initialize, close, drop | same guarantees | 1 |
| Turn stream, deltas, tool calls, results | items and deltas | 1 |
| Images and content input | `UserInput` | 1 |
| `can_use_tool` | command, file and permission approvals | 1 |
| Simulator | fake app-server | 1 |
| Priority steering | `turn/steer`; "later" queue is experimental | 2 |
| Interrupt | `turn/interrupt` | 2 |
| Resume, fork, resume at message | resume, fork, revert | 2 |
| Model, effort, permission mode | model, effort, approval policy, sandbox, profiles, plan mode | 2 |
| Elicitation, user dialog | elicitation, `requestUserInput` | 2 |
| Context usage, compact | token usage notifications, `thread/compact/start` | 2 |
| In-process tools | dynamic tools, per-thread MCP | 3 |
| Hooks callbacks | **none**: only `command` and `mcp_tool` hooks (C §5) | 3, after a live check |
| Skills, plugins | same domains | 3 |
| Subagents | child threads; host cannot spawn one | 3 |
| Multi-account pool | one `Server` per `CODEX_HOME`, limits reads | 3 |
| Transcript reading | `thread/list`, `thread/read` | 3 |
| Detach and adopt | fd handoff over stdio (untested, R §5) | 4 |
| `connect_io` (remote CLI) | stdio over caller streams; unix and ws transports | 4 |
| `#[claude_tool]` | no macro; it is tied to the Claude crate | not planned |
| Auth status, login | `account/*` | 3 |
| Record and replay | record frames to JSONL | 1; replay not planned |

Codex only, wrapped in milestones 2 and 3: review, revert, goals, thread names and sections,
structured output per turn, plugin marketplace, injected items.
Typed but not wrapped: realtime voice, remote control, apps, Windows sandbox setup.

## Milestones

| # | Delivers | Verified by |
|---|---|---|
| 0 | `agent-process` | existing tests; restart with a live session |
| 1 | generator, types, core, chat with approvals, fake app-server | a real turn with `codex` and a mock model |
| 2 | control | the same harness, per feature |
| 3 | extensions, accounts, history | the same harness; two live checks |
| 4 | detach and adopt, daemon transports (they survive a host crash) | restart and kill the host during a turn |

The fake app-server's scripts also run against the real binary with a mock model, to keep the fake
honest (R §9). Each milestone is usable on its own and gets its own plan.

## Decisions on open items

1. **Live checks** (C §12) run with a scratch `CODEX_HOME` and the mock model. The two that need a
   real Codex login wait for one: `mcp_tool` hooks end to end against a real model, and the
   default approvals reviewer under a ChatGPT login.
2. **Finishing milestone 0** (push, moving downstream pins, a restart with a live
   Claude session) is decided when milestone 0 is otherwise done.
3. **No crates.io publish.** Consumers pin a git revision.

## Left to the builder

Module and type names inside `codex-agent`, the generator's implementation language (Rust unless
it costs much more), queue sizes, timeout values.
