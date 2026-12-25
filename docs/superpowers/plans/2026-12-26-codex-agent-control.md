# `codex-agent` Control Implementation Plan (Milestone 2)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A caller of `codex-agent` can stop and steer a running turn, answer the model's questions and MCP elicitations, resume, fork and revert threads, change settings, compact and review.

**Architecture:** Typed wrappers over the milestone 1 core. No new task, transport or routing: a cloneable `TurnControl` acts on a turn while another task reads it, and thread operations return the same `Thread` and `Turn` types.

**Tech Stack:** as milestone 1.

**Spec:** `docs/superpowers/specs/2026-12-25-codex-agent-design.md`, milestone 2. Evidence: `docs/codex-research/` (`protocol.md` = P, `control.md` = C).

## Global Constraints

- Those of `2026-12-25-codex-agent-core.md`: lints, MSRV 1.88, no Codex crate, scratch homes and a mock model for every real run, no publish, no push, public repository, no TDD, the only tests are scenarios.
- Edit the main checkout; the workspace compiles after every commit.
- One compile at a time (`CARGO_BUILD_JOBS=4`).
- Generated files change only through `scripts/codex-agent/refresh-schema.sh`; this milestone should not change them.

## Decisions

- **Settings of a thread.** Start, resume and fork return different response types. `Thread::settings()` returns one `Settings { model, model_provider, cwd, approval_policy, approvals_reviewer, sandbox, reasoning_effort, service_tier }`, filled from whichever replied. It is what the server reported then; later changes arrive as `thread/settings/updated`.
- **Outcomes, not errors, for races.** A turn can end between a check and a call. Interrupting or steering an ended turn is a normal result (P §7.3, §7.4).
- **History is not fetched.** Resume and fork send `excludeTurns: true` unless the caller set it (P §7.5). Listing and reading turns is milestone 3.
- **Attaching to a turn that is already running** (resume from another connection) belongs to the shared-server transports, milestone 4. Pending approvals replayed by resume already reach the `Handler`.
- **Not wrapped:** model and permission-profile lists, plan mode and structured output are params of calls that already work (`call::<ModelList>`, `collaboration_mode`, `output_schema`). Goals, thread names and sections, marketplace and injected items move to milestone 3 with history and extensions.

## Already in the code

Built ahead of the rest, because a first chat client needs them: `TurnControl::interrupt` (Task 2), `Settings` and `Server::resume_thread` (Task 3), and the `interrupt_at_approval` and `resume` scenarios (Task 5), run on the fake and on `codex` 0.179.0.

## Review Focus

1. Interrupt while an approval is waiting: the handler's task is dropped, the item ends `declined`, the turn ends `Interrupted`, and nothing hangs (Task 5, `interrupt_at_approval`).
2. Steer or interrupt after the turn ended: an outcome, never an error or a wait (Task 2).
3. Revert or fork while a turn is running: the old `Turn` ends (`Interrupted` for revert, unaffected for fork); it never waits for ever (Task 3).
4. Resume with settings the loaded thread ignores: reported in `mismatches()` (Task 3).
5. Compact or review that never sends `turn/started`: `Error::Timeout`, and no subscription left behind (Task 4).

---

## File Structure

```
crates/codex-agent/src/
  handler.rs     + user_input, elicitation
  control.rs     new: TurnControl, InterruptOutcome, SteerOutcome
  turn.rs        + control(), review ids
  thread.rs      + resume, fork, revert, unsubscribe, update_settings, compact, review
  settings.rs    new: Settings, built from the three responses (pure)
  policy.rs      + what a turn/interrupt or turn/steer error means (pure)
  tests/scenarios.rs, tests/support/fake.rs   + scenarios
```

### Task 1: Questions and elicitations

**Files:** Modify `handler.rs`, `lib.rs`.

**Interfaces (Produces):** two `Handler` methods, each declining by default:

```rust
fn user_input(&self, id: RequestId, p: ToolRequestUserInputParams) -> HandlerFuture<'_, ToolRequestUserInputResponse>;
fn elicitation(&self, id: RequestId, p: McpServerElicitationRequestParams) -> HandlerFuture<'_, McpServerElicitationRequestResponse>;
```

These two requests stop reaching `other`. Refusals stay those of `policy::refusal`.

- [ ] **Step 1:** Add the methods and their two dispatch arms. Document that an MCP tool approval arrives as an elicitation whose `_meta.codex_approval_kind` is `mcp_tool_call`, and that `_meta.persist` = `session` or `always` remembers it (C §1.5).
- [ ] **Step 2:** `cargo clippy --offline -p codex-agent -- -D warnings`. Commit `feat(codex-agent): answer questions and elicitations`.

### Task 2: Interrupt, steer, mid-turn settings

**Files:** Create `control.rs`. Modify `turn.rs`, `policy.rs`, `lib.rs`.

**Interfaces (Produces):**

```rust
impl Turn { pub fn control(&self) -> TurnControl; }
#[derive(Clone)] pub struct TurnControl;
impl TurnControl {
    pub async fn interrupt(&self) -> Result<InterruptOutcome, Error>;
    pub async fn steer(&self, input: Vec<UserInput>) -> Result<SteerOutcome, Error>;
    pub async fn update_settings(&self, params: TurnSettingsUpdateParams) -> Result<TurnSettingsUpdateResponse, Error>; // ids set here
}
pub enum InterruptOutcome { Interrupted, AlreadyEnded }
pub enum SteerOutcome { Steered, AlreadyEnded, NotSteerable }
```

- [ ] **Step 1: Meanings (pure).** `-32600` `no active turn to interrupt` / `no active turn to steer` → `AlreadyEnded`. ``expected active turn id `A` but found `B` `` → `AlreadyEnded` for a normal turn (another turn is running; never act on it). `cannot steer a review turn` / `compact turn` → `NotSteerable`. Anything else stays `Error::Rpc`.
- [ ] **Step 2: Calls.** `interrupt` waits for the turn to abort (no timeout, already the policy). For a review turn only, the mismatch error names the id to use: retry once with `B` (P §1, finding 3).
- [ ] **Step 3:** Clippy. Commit `feat(codex-agent): interrupt and steer a running turn`.

### Task 3: Resume, fork, revert, settings

**Files:** Create `settings.rs`. Modify `thread.rs`, `policy.rs`, `lib.rs`.

**Interfaces (Produces):**

```rust
impl Server { pub async fn resume_thread(&self, params: ThreadResumeParams) -> Result<Thread, Error>; }
impl Thread {
    pub fn settings(&self) -> &Settings;
    pub async fn fork(&self, params: ThreadForkParams) -> Result<Thread, Error>;          // thread_id set here
    pub async fn revert(&self, before_turn_id: String) -> Result<(), Error>;             // history only; files stay
    pub async fn update_settings(&self, params: ThreadSettingsUpdateParams) -> Result<(), Error>;
    pub async fn unsubscribe(self) -> Result<(), Error>;
}
```

- [ ] **Step 1:** `Settings` and the three conversions. `start_thread`, `resume_thread` and `fork` share one path: snapshot the params, add `approvalsReviewer` (and `excludeTurns` for resume and fork) when absent, call, compare with `policy::mismatches`.
- [ ] **Step 2:** `revert`, `update_settings`, `unsubscribe`. Document that revert ends a running turn and leaves files as they are (P §7.7), and that `update_settings` is experimental.
- [ ] **Step 3:** Clippy. Commit `feat(codex-agent): resume, fork and revert threads`.

### Task 4: Compact and review

Both start a turn without `turn/start`.

**Files:** Modify `thread.rs`, `turn.rs`.

**Interfaces (Produces):**

```rust
impl Thread {
    pub async fn compact(&self) -> Result<Turn, Error>;
    pub async fn review(&self, target: ReviewTarget) -> Result<Turn, Error>;   // inline delivery
}
```

- [ ] **Step 1:** `compact`: subscribe, call, then wait up to the default timeout for `turn/started` and return the `Turn` with that id. Document: do not call during a turn, Codex aborts it (P §7.8).
- [ ] **Step 2:** `review`: the `Turn` follows the id in the response; mark it as a review so `interrupt` may retry (Task 2). Items that start and never complete inside a review are `Abandoned` (P §7.9).
- [ ] **Step 3:** Clippy. Commit `feat(codex-agent): compact and review`.

### Task 5: Scenarios

**Files:** Modify `tests/scenarios.rs`, `tests/support/{fake.rs,mock_model.rs}`.

| Scenario | Runs on | Asserts |
|---|---|---|
| `interrupt_at_approval` | both | handler never answers; `interrupt` = `Interrupted`; item `declined`; turn `Interrupted`; a second interrupt = `AlreadyEnded` |
| `steer` | both | while an approval waits, `steer` = `Steered`; after accepting, a second `userMessage` item is in the same turn; steer after the end = `AlreadyEnded` |
| `resume` | both | after `close`, a new server on the same `CODEX_HOME` resumes the thread and completes a second turn; `mismatches()` empty |
| `fork_and_revert` | both | fork has another id and completes a turn; revert of the original's turn succeeds and a new turn completes |
| `compact` | both | the turn holds a `contextCompaction` item and completes |
| `questions` | fake | `user_input` and `elicitation` answers reach the server in the wire shape; a default handler declines both |

Review is run on the real binary only if its mock-model script is short; otherwise report it as covered by the fake alone.

- [ ] **Step 1:** Add the fake's replies and the scenarios.
- [ ] **Step 2:** `cargo test --offline -p codex-agent --test scenarios`. Expected: all pass.
- [ ] **Step 3:** `CODEX_AGENT_REAL=1 …` on mains power. Expected: the shared scenarios pass, `proxy connections: 0`. Where the server disagrees with the fake, fix the fake and record the difference.
- [ ] **Step 4:** Clippy on all targets, `cargo check -p claude-code-agent --all-targets`. Commit `test(codex-agent): control scenarios`.

## Not in this milestone

Extensions, accounts, history, goals, names, marketplace (3); detach, adopt, shared-server transports and attaching to a running turn (4).

## Self-review against the spec

| Spec row | Task |
|---|---|
| Priority steering, interrupt | 2 |
| Resume, fork, resume at message (revert, or fork with `lastTurnId`) | 3 |
| Model, effort, approval policy, sandbox, profiles, plan mode | params of `start_turn_with`, `update_settings` (2, 3) |
| Elicitation, user dialog | 1 |
| Context usage, compact | token usage already in `TurnOutcome`; 4 |
| Review, revert | 3, 4 |
| Goals, names, sections, injected items | moved to milestone 3 |
