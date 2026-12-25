# Controlling and extending Codex from a host (app-server, rust-v0.179.0)

Scope: what a host can control or extend through `codex app-server`, for the Rust crate `codex-agent`.

Paths are relative to `codex-rs/` in `openai/codex`. Short forms:

- `AS/` = `app-server/src/`
- `PR/` = `app-server-protocol/src/protocol/`

Confidence: **HIGH** = read in source. **MEDIUM** = inferred from source read, not traced end to end. **LOW** = guess, verify before relying on it. Nothing here was run against a live server.

**[EXP]** = gated behind `initialize.capabilities.experimentalApi`.

---

## 0. Connection capabilities that decide what you receive

| Capability | Effect | Source | Conf. |
|---|---|---|---|
| `experimentalApi` | Without it, an experimental method or field is rejected with `<reason> requires experimentalApi capability`; experimental notifications are dropped; `additionalPermissions` is stripped from command approvals | `AS/message_processor.rs:1060`, `AS/transport.rs:126-181` | HIGH |
| `requiredHumanApproval` | Needs `experimentalApi`. Only such connections receive or answer `kind: "humanCommand"` approvals; with none connected the command is rejected | `app-server-protocol/src/protocol/v1.rs:46-57`, `AS/outgoing_message.rs:809-825`, `app-server/README.md:9-20` | HIGH |
| `requestAttestation` | Opts into `attestation/generate` | `v1.rs:58-60` | HIGH |
| `extensions` | MCP client extensions (e.g. `openai/form`); `mcpServerOpenaiFormElicitation` is the legacy flag | `v1.rs:61-73` | HIGH |
| `optOutNotificationMethods` | Suppresses notifications by exact name (never server requests) | `v1.rs:66-69`, `AS/transport.rs:132-137` | HIGH |

---

## 1. Server requests (server to host)

The full list is `server_request_definitions!` at `PR/common.rs:2012` (HIGH):

| Method | Response | Note |
|---|---|---|
| `item/commandExecution/requestApproval` | `{decision}` | 1.1 |
| `item/fileChange/requestApproval` | `{decision}` | 1.2 |
| `item/permissions/requestApproval` | `{permissions, scope, strictAutoReview?}` | 1.3 |
| `item/tool/requestUserInput` [EXP by doc comment] | `{answers}` | 1.4 |
| `mcpServer/elicitation/request` | `{action, content, _meta}` | 1.5 |
| `item/tool/call` | content items / structured / error | section 3 |
| `account/chatgptAuthTokens/refresh` | `{accessToken, chatgptAccountId, chatgptPlanType?}` | 10 s timeout, `AS/external_auth.rs:18`; `PR/v2/account.rs:326-357` |
| `attestation/generate` | `{token}` | 100 ms timeout, `AS/attestation.rs:19` |
| `applyPatchApproval`, `execCommandApproval` | v1 `ReviewDecision` | Deprecated; only for turns started through legacy v1 APIs |

### Common lifecycle (all HIGH unless noted)

- Sent to **every connection subscribed to the thread**; the first valid response takes the callback, later ones are logged and ignored (`AS/outgoing_message.rs:506-640`, `809-838`).
- **No timeout** on approvals, permission requests, user input, elicitation or dynamic tools. Core awaits the reply channel bare: command approval `core/src/session/mod.rs:3866`, patch approval `request_patch_approval` (`rx_approve.await`, same file), permissions and questions `registration.recv` (`core/src/session/prompts/pending.rs:84-110`, `session/mod.rs:4068-4082`, `4132`), elicitation `core/src/session/mcp.rs` (`rx_response.await`), dynamic tools `core/src/tools/handlers/dynamic.rs:348-352` (cancellation only). The app-server side is bare too (`app-server/src/thread_state.rs:340-361`). The turn waits until answered or cancelled. HIGH.
- Pending requests are aborted on turn start and on completion/abort of the latest turn (`AS/bespoke_event_handling.rs:154-168`, `AS/outgoing_message.rs:310-330`).
- `serverRequest/resolved {threadId, requestId}` tells clients to close the prompt (`AS/outgoing_message.rs` `resolve_server_request`).
- On rejoin, pending requests are **replayed** to the new connection (`AS/request_processors/thread_lifecycle.rs:1411-1418`).
- Thread status carries `activeFlags: waitingOnApproval | waitingOnUserInput` (`PR/v2/thread.rs:1879-1882`).
- Replying with a JSON-RPC **error** is a safe refusal for every method (per method below). A host that does not implement a method must still answer it, or the turn hangs.

### 1.1 Command approval

Params (`PR/v2/item.rs:1696-1761`, HIGH): `kind` (`command` | `humanCommand` | `writeStdin`), `threadId`, `turnId`, `itemId`, `approvalId?`, `environmentId?`, `startedAtMs`, `reason?`, `command?`, `cwd?`, `commandActions?` (`read`/`listFiles`/`search`/`unknown`), `networkApprovalContext? {host, protocol: http|https|socks5Tcp|socks5Udp}`, `additionalPermissions?` [EXP], `proposedExecpolicyAmendment?`, `proposedNetworkPolicyAmendments?`, `availableDecisions?` [EXP].

Decisions (`PR/v2/item.rs:68-90`, HIGH):

| Wire value | Effect |
|---|---|
| `"accept"` | run once |
| `"acceptForSession"` | cache for the session |
| `{"acceptWithExecpolicyAmendment":{"execpolicy_amendment":[...]}}` | persist a command-prefix rule |
| `{"applyNetworkPolicyAmendment":{"network_policy_amendment":{"host","action":"allow"|"deny"}}}` | persist a network rule |
| `"decline"` | refuse, turn continues |
| `"cancel"` | refuse and interrupt the turn |

- Exact payloads, from the generated schema `app-server-protocol/schema/typescript/v2/CommandExecutionApprovalDecision.ts`: variant names are camelCase, inner fields snake_case (`execpolicy_amendment`, `network_policy_amendment`). `ExecPolicyAmendment` is `string[]`; `NetworkPolicyAmendment` is `{host, action: "allow"|"deny"}`. HIGH.
- One `itemId` can produce several callbacks (sandbox retry, subcommands, stdin). Route by JSON-RPC id and `approvalId` (`item.rs:1708-1719`). HIGH.
- A network approval has `command`, `cwd`, `commandActions` = null (`AS/bespoke_event_handling.rs:688-820`). HIGH. Make them `Option`.
- JSON-RPC error or bad payload: the approval is failed (`AS/bespoke_event_handling.rs:2050-2120`). HIGH.

### 1.2 File change approval

Params: `threadId, turnId, itemId, startedAtMs, reason?, grantRoot?` (`item.rs:1780-1796`). The diff is **not** in the request; correlate `itemId` with the `fileChange` item. `grantRoot` is marked UNSTABLE. Decisions: `accept`, `acceptForSession`, `decline`, `cancel` (`item.rs:118-129`). Error or bad payload = denied (`AS/bespoke_event_handling.rs:2004-2048`). HIGH.

### 1.3 Permission escalation

Params: `threadId, turnId, itemId, environmentId?, startedAtMs, cwd, reason?, permissions` (`PR/v2/permissions.rs:857-872`). Response: `permissions` (granted subset, `{network?:{enabled}, fileSystem?:{entries, read?, write?}}`), `scope: "turn"|"session"` (default turn), `strictAutoReview?` (review every later command in the turn; invalid with `session`, which yields an empty grant) (`permissions.rs:874-894`, `AS/bespoke_event_handling.rs:1938-2000`). Core intersects the grant with the request. Refusal = empty `permissions`. HIGH.

The model-side `request_permissions` tool is behind feature `request_permissions_tool`, under development, off by default (`features/src/lib.rs:1740-1745`). Its handler is the only caller of the approval path (`core/src/tools/handlers/request_permissions.rs:133`), so without the feature expect none of these requests. HIGH.

### 1.4 request_user_input

Params (`item.rs:2005-2045`): `threadId, turnId, itemId, questions[{id, header, question, isOther, isSecret, options[{label, description}]?}], isBlocking (default true), autoResolutionMs? (deprecated)`. Response: `{"answers": {"<questionId>": {"answers": ["..."]}}}` (`item.rs:2049-2062`). Error or bad payload = empty answers (`AS/bespoke_event_handling.rs:1735-1790`). HIGH.

When the model can call it (HIGH):
- Plan mode only, plus Default mode when feature `default_mode_request_user_input` is on (under development) (`tools/src/tool_config.rs:6-15`).
- Root thread only (`core/src/tools/handlers/request_user_input.rs:65`; restriction computed at `core/src/session/mod.rs:1185`).
- `isBlocking` is true exactly in Plan mode (`request_user_input.rs:79`).
- The tool requires options on every question and forces `isOther = true` (`request_user_input_spec.rs:141-156`).

### 1.5 MCP elicitation

Params: `threadId, turnId?, serverName, environmentId?` plus a flattened request tagged by `mode` (`PR/v2/mcp.rs:455-475`, `825-878`):

| Variant | Fields |
|---|---|
| `form` | `message`, `requestedSchema` (typed primitive schema, `mcp.rs:482-825`) |
| `openai/form`, `openaiForm` | `message`, `requestedSchema` (raw JSON) |
| `url` | `message`, `url`, `elicitationId` |
| `openai/userVerification` [EXP] | `title, description, challenge`; one eligible connection owns it |

Response: `{action: "accept"|"decline"|"cancel", content, _meta}` (`mcp.rs:937-951`). Error or bad payload = decline; turn transition = cancel (`AS/bespoke_event_handling.rs:1847-1884`). HIGH.

**MCP tool approvals arrive here, not as command approvals.** Marker: `_meta.codex_approval_kind == "mcp_tool_call"` (`protocol/src/mcp_approval_meta.rs:4-5`), with `tool_params` / `tool_params_display` (`:44-45`). Answer `accept`; to remember, add `_meta: {"persist": "session" | "always"}` (`core/src/mcp_tool_call.rs:2762-2805`). `decline` = denied, `cancel` = abort. HIGH.

Under `approvalPolicy: never` (or granular `mcp_elicitations: false`) elicitations are auto-rejected (`codex-mcp/src/elicitation.rs:766-773`). HIGH.

---

## 2. Approval policy, sandbox, permissions, plan mode

### Approval policy (`PR/v2/shared.rs:228-249`, HIGH)

`"untrusted"`, `"on-request"`, `"never"`, or [EXP] `{"granular":{sandbox_approval, rules, skill_approval, request_permissions, mcp_elicitations}}` (booleans).

### Approvals reviewer (`shared.rs:291-307`)

`"user"` or `"auto_review"` (alias `guardian_subagent`). Approvals go to the reviewer subagent only when the policy is `on-request` or granular **and** the reviewer is `auto_review` (`ext/guardian-reviewer/src/routing.rs:64-72`); the host then sees `item/autoApprovalReview/started|completed`. HIGH. Human-required checkpoints still reach the host (`app-server/README.md:2-7`). The doc comment says eligible OpenAI sessions default to `auto_review`, while config loading defaults to `User` when unset (`core/src/config/mod.rs:4766-4778`); managed requirements can force auto review per model (`core/src/session/mod.rs:1005-1020`). **The SDK should always send `approvalsReviewer` explicitly.** HIGH.

A denied auto-review can be overridden with `thread/approveGuardianDeniedAction {threadId, event}` (`PR/v2/thread.rs:1335-1339`).

### Sandbox: two shapes (HIGH)

- Thread level `sandbox`: `"read-only" | "workspace-write" | "danger-full-access"` (`protocol/src/config_types.rs:116-126`).
- Turn level `sandboxPolicy`: tagged `type`: `dangerFullAccess`, `readOnly{networkAccess}`, `externalSandbox{networkAccess}`, `workspaceWrite{writableRoots, networkAccess, excludeTmpdirEnvVar, excludeSlashTmp}` (`PR/v2/permissions.rs:555-583`). `writableRoots` is rejected if it exceeds the selected workspace roots (`AS/request_processors/turn_processor.rs:1045-1071`).

### Permission profiles [EXP on the request fields]

- `permissions: "<id>"` on thread start/resume and `turn/start`; cannot be combined with `sandbox`/`sandboxPolicy` (`thread_processor.rs:1478`, `turn_processor.rs:984`). HIGH.
- Built-ins `:read-only`, `:workspace`, `:danger-full-access` (`protocol/src/models.rs:416-422`).
- Custom: `[permissions.<id>]` with `description, extends, workspace_roots, filesystem, network, credentials` (`config/src/permissions_toml.rs:113-120`).
- Discover with `permissionProfile/list {cwd}` returning `{id, description, allowed}` (`PR/v2/permissions.rs:405-437`).
- `thread/start` response reports `activePermissionProfile {id, extends}` [EXP] (`PR/v2/thread.rs:242-244`).

### Managed limits

`configRequirements/read` returns allowed approval policies, reviewers, sandbox modes, permission profiles, web search modes, `allowManagedHooksOnly`, etc. (`PR/v2/config.rs:416-450`). Read it before offering options. HIGH.

### Collaboration mode / plan mode [EXP]

- `collaborationMode/list` returns presets (`PR/v2/collaboration_mode.rs`).
- Set with `turn/start.collaborationMode` or `thread/settings/update`: `{"mode":"plan"|"default","settings":{"model", "reasoning_effort", "developer_instructions"}}`. Inner fields are snake_case (`protocol/src/config_types.rs:689-800`). `model` is required. HIGH.
- It **takes precedence over** `model`, `effort` and developer instructions, and is sticky (`PR/v2/turn.rs:300-307`). `developer_instructions: null` = built-in instructions for that mode (`turn_processor.rs:564-579`). HIGH.
- Plan mode is mainly **prompt-enforced** (`collaboration-mode-templates/templates/plan.md`); `update_plan` is rejected (`core/src/tools/handlers/plan.rs:86`). No use of `ModeKind::Plan` in `core/src` touches sandbox or permissions (grep of non-test files). HIGH. For a real read-only plan phase, also send a read-only sandbox.
- Plan text streams as `item/plan/delta` (`PR/common.rs` notification list). `thread/prepareApprovedPlan {threadId, markdown, attachmentPath?}` [EXP] seeds a fresh thread with an approved plan (`PR/v2/thread.rs:1993-2003`).

---

## 3. Dynamic tools [EXP]: host-served in-process tools

### Registration (`thread/start.dynamicTools` only)

`DynamicToolSpec` (`protocol/src/dynamic_tools.rs:9-60`, HIGH):

```json
{"type":"function","name":"...","description":"...","inputSchema":{},"outputSchema":{},"deferLoading":false}
{"type":"namespace","name":"...","description":"...","tools":[{"type":"function", "...": "..."}]}
```

Validation (`AS/request_processors/thread_processor.rs:419-560`, HIGH): names `^[a-zA-Z0-9_-]+$`, max 128; namespace max 64, description max 1024; `mcp` and `mcp__*` reserved; reserved namespaces include `functions`, `web`, `browser`, `computer`, `container`, `terminal`, `python`, `tool_search`, `multi_tool_use`; `deferLoading` requires a namespace; `inputSchema` must parse as a supported subset.

### Call and reply

Request `item/tool/call`: `{threadId, turnId, callId, namespace?, tool, arguments, supportedResultFormat?:"structuredContent"}` (`PR/v2/item.rs:1810-1825`). Sent after `item/started` for a `dynamicToolCall` item (`AS/bespoke_event_handling.rs:1106-1150`). HIGH.

Reply, one of (`item.rs:1884-1902`, HIGH):

```json
{"contentItems":[{"type":"inputText","text":"..."},{"type":"inputImage","imageUrl":"data:..."},{"type":"inputAudio","audioUrl":"data:..."}],"success":true}
{"structuredContent":{},"success":true}
{"errorMessage":"...","success":false}
```

Remote image URLs and non-`data:` audio URLs are replaced by a failure (`AS/dynamic_tools.rs:47-95`). A JSON-RPC error becomes "dynamic tool request failed" (`:17-45`). The handler allows parallel calls, so the SDK must dispatch concurrently (`core/src/tools/handlers/dynamic.rs` `supports_parallel_tool_calls`). HIGH.

### Lifetime traps

- Persisted in the rollout and restored on resume (`core/src/session/session.rs:1807-1815`). HIGH.
- `thread/resume` and `thread/fork` params have **no** `dynamicTools` field (grep of `PR/v2/thread.rs`). The host must still hold handlers for the old catalog. HIGH.
- Core has `replace_dynamic_tools` (`core/src/session/thread_settings.rs:27`) but **app-server exposes no method for it** (only core tests call it). The catalog is fixed for app-server clients. HIGH.
- Forks with an empty list inherit the parent's catalog (`core/src/session/mod.rs:1104-1111`). HIGH.
- **Subagents do not inherit dynamic tools** unless multi-agent v2 and feature `multi_agent_v2_dynamic_tools` (under development) (`core/src/agent/control/spawn.rs:102-112`). HIGH.
- `isolatedDynamicTools: true` [EXP]: fresh ephemeral thread with only your functions; requires `ephemeral`, `environments: []`, explicit base and developer instructions; cannot resume or review (`app-server/README.md:403-418`). HIGH.

### Alternative: MCP server inside the host process

Serve streamable HTTP MCP on loopback and register it per thread via `config` (section 4). Compared with dynamic tools (MEDIUM, design judgement):

| | dynamic tools | host MCP server |
|---|---|---|
| Stability | [EXP] | stable config |
| Set on resume | no (restored) | yes, when the thread is loaded cold |
| Subagents | gated | inherit the parent's `mcp_servers` |
| Usable from hooks | no | yes (`mcp_tool` hooks) |
| Approval | handler asks for none (`dynamic.rs:299-352`) | per-server/tool approval mode |
| Call timeout | none | `tool_timeout_sec`, default 300 s, paused during elicitation (`codex-mcp/src/rmcp_client.rs:128`, `rmcp-client/src/rmcp_client.rs:313-348`) |

---

## 4. MCP servers per thread

There is no dedicated field; use `config` on `thread/start|resume|fork`:

```json
{"config":{"mcp_servers":{"host":{"url":"http://127.0.0.1:PORT/mcp","http_headers":{"Authorization":"Bearer ..."},"default_tools_approval_mode":"approve"}}}}
```

- Keys (`config/src/mcp_types.rs:232-320`, HIGH): transport (stdio: `command, args, env, env_vars, cwd`; http: `url, bearer_token_env_var, http_headers, env_http_headers, http_headers_helper`, `:696-731`), `auth, environment_id, enabled, required, startup_readiness, supports_parallel_tool_calls, tool_input_schema_max_bytes, omit_tools_from, startup_timeout_sec, tool_timeout_sec, default_tools_approval_mode, enabled_tools, disabled_tools, scopes, oauth, oauth_resource, tools.<name>`.
- Approval modes: `auto | prompt | writes | approve` (`mcp_types.rs:27-35`).
- Request `config` keys become dotted-path overrides in the session-flags layer (`AS/config_manager.rs:948-972`, `config/src/loader/mod.rs:486-491`, `config/src/overrides.rs:9-60`). Layers merge table by table (`config/src/state.rs:844-848`, `config/src/merge.rs:90-135`), so entries are **added to** the user's servers, and a same-named entry merges field by field. Disable a user server with `enabled:false`. HIGH.
- **Subagents inherit them**: the child config is a clone of the parent's effective config (`core/src/agent/child_config.rs:139-163`), and role layers override only model, instruction, feature, skill and tier fields (`core/src/agent/role.rs:66-135`, `175-200`). HIGH.
- JSON `null` inside `config` becomes an empty string, not "unset" (`utils/json-to-toml/src/lib.rs:7`). Skip null fields when serializing. HIGH.
- `bearer_token_env_var` is read with `env::var` in the app-server process for locally launched servers (`codex-mcp/src/rmcp_client.rs:1208-1238`); unset or empty is an error. Executor-owned servers resolve it on the executor. For per-thread secrets use `http_headers`. HIGH.

Management methods (`PR/common.rs:1410-1450`, HIGH): `mcpServerStatus/list {threadId?, serverName?, detail?}`, `mcpServer/tool/call {threadId, server, tool, arguments?, _meta?}` (host calls a tool itself), `mcpServer/resource/read`, `mcpServer/oauth/login`, `config/mcpServer/reload`, `mcpServer/event/stream/start|stop` [EXP]. Notifications: `mcpServer/startupStatus/updated`, `item/mcpToolCall/progress`, `mcpServer/oauthLogin/completed`.

---

## 5. Hooks

- Events (`protocol/src/protocol.rs:1811-1826`, HIGH): `PreToolUse, PermissionRequest, PostToolUse, PreCompact, PostCompact, SessionStart, SessionEnd, UserPromptSubmit, SubagentStart, SubagentStop, Stop, Interrupt, PreModelRequest, PostModelRequest`.
- Handler types: `command` and `mcp_tool` work; `prompt` and `agent` are skipped with "not supported yet" (`hooks/src/engine/discovery.rs:860-880`). HIGH.
- **There is no host-callback hook and no hook server request.** HIGH (full list in section 1). For in-process hooks, point an `mcp_tool` hook `{server, tool, input, timeout_sec, on_failure}` at the host's MCP server (`discovery.rs:796-858`). MCP hooks are unsupported for `SessionEnd`. `on_failure: block` makes failures block (`hooks/src/engine/mod.rs:265-275`). MEDIUM that this works end to end: PoC it first.
- Exit code 2 blocks for command hooks (`hooks/src/events/pre_tool_use.rs:285`). Output schemas: `hooks/src/schema.rs:91-530`; `PreToolUse` supports `permissionDecision allow|deny|ask` and `updatedInput` (`:245-266`); `PermissionRequest` allows only `allow|deny` plus message, and fails closed on `updatedInput`/`updatedPermissions`/`interrupt` (`:200-227`). HIGH.
- Timeouts: default 10 min; `SessionEnd`/`Interrupt` 1 s default, 3 s cap (`discovery.rs:1070-1085`).

### Trust (the trap)

Non-managed hooks carry a hash and are `untrusted` / `modified` until trusted (`discovery.rs:1127-1144`). State lives in `hooks.state.<key> {enabled, trusted_hash, trusted_content_hash}` and is read **only from user and session-flag layers** (`hooks/src/config_rules.rs:8-72`). HIGH.

Options for a host:
1. `hooks/list {cwds | threadId}` returns `key, currentHash, trustStatus` (`PR/v2/plugin.rs:589-610`); then persist with `config/batchWrite` (`reloadUserConfig:true`).
2. Per thread, pass the state in `config`: key `"hooks.state"` with a nested object `{"<hookKey>":{"trusted_hash":"..."}}`. Hook keys contain dots and only the outer key is split on `.` (`config/src/overrides.rs:18-30`); session flags are an accepted state source (`hooks/src/config_rules.rs:24-31`). HIGH.
3. `config.bypass_hook_trust: true` per thread (`AS/config_manager.rs:950-957`). It also trusts whatever hooks the project ships, so it should not be an SDK default. HIGH.

Hooks can be **declared** per thread through `config.hooks`: the session-flags layer is walked by hook discovery and its TOML `hooks` table is loaded (`hooks/src/engine/discovery.rs:159-245`, `474-492`), and the session builds hooks from its own config stack (`core/src/session/mod.rs:7064-7065`). Such hooks are non-managed, so they need trust, and `allow_managed_hooks_only` drops them (`discovery.rs:118-120`). Their key is `/<session-flags>/config.toml:<event_label>:<group>:<handler>` on Unix (`discovery.rs:513-527`, `hooks/src/lib.rs:126-136`); read it from `hooks/list {threadId}` rather than building it. HIGH.

Observability: `hook/started`, `hook/completed` notifications.

---

## 6. Skills, plugins, context

Skills:
- `skills/list {cwds?, forceReload?}`, `skills/extraRoots/set {extraRoots}` (runtime registration on the server, not per thread), `skills/config/write`, `skills/changed` (`PR/v2/plugin.rs:21-48`, `PR/common.rs:1029-1037`, `1183`, `AS/request_processors/catalog_processor.rs:639-650`). HIGH. Extra roots are set on the server-wide skills service (`catalog_processor.rs:639-650`). HIGH.
- Invoke explicitly with a `UserInput` of `{type:"skill", name, path}`; `mention` is similar (`PR/v2/turn.rs:489-524`). HIGH.
- Per thread roots: `thread/start.selectedCapabilityRoots` [EXP]: `[{id, location:{type:"environment", environmentId, path}}]` (`protocol/src/capabilities.rs:13-75`). A root contributes skills (`ext/skills/src/provider/executor.rs:97`, `184`) and, if it holds a plugin manifest, that plugin's contributions including MCP (`ext/mcp/src/plugin/discovery.rs:108-135`). HIGH for shape, MEDIUM for the full set loaded.

Plugins:
- `marketplace/add|remove|upgrade`, `plugin/list|installed|read|install|uninstall|reconcile|skill/read|share/*`, `plugin/search` [EXP] (`PR/common.rs:1044-1110`, `1188-1197`). HIGH.
- Per thread: `disabledPluginIds` on `turn/start` and `thread/settings/update`, persisted across resume (`app-server/README.md:802-818`); or `config.plugins."name@market".enabled` (`:782-800`). HIGH.

Other ways to push context or work into a thread:
- `turn/start.additionalContext` / `turn/steer.additionalContext` [EXP]: keyed fragments `{value, kind: untrusted|application}` (`PR/v2/turn.rs:112-130`, `230-236`).
- `turn/start.toolOutput {name, namespace?, output, retain?}` with empty input (`turn.rs:164-174`).
- `thread/inject_items` (`PR/common.rs:1018`).
- `turn/start.outputSchema` constrains the final message (`turn.rs:295-298`).

---

## 7. Multi-agent

- Config `[agents]`: `enabled, max_concurrent_threads_per_session, max_depth (v1), default_subagent_model, default_subagent_reasoning_effort, interrupt_message`, plus roles `[agents.<name>] {description, config_file, nickname_candidates}` (`config/src/config_toml.rs:809-857`). All settable through thread `config`. HIGH for keys.
- Features: `multi_agent` (v1, deprecated key, on) and `multi_agent_v2` (stable, off); the model catalog can select v2 (`features/src/lib.rs:1874-1885`, `core/src/config/mod.rs:1897-1922`). HIGH.
- Model tools: v1 `multi_agent_v1.{spawn_agent, send_input, resume_agent, wait_agent, close_agent}`; v2 `spawn_agent, send_message, followup_task, wait_agent, list_agents, interrupt_agent` (`core/src/tools/handlers/multi_agents*/`). HIGH.
- `multiAgentMode` params are deprecated and ignored; use effort `ultra` for proactive delegation (`PR/v2/thread.rs:122-125`, `turn.rs:309-312`). HIGH.
- There is no RPC to spawn a subagent: the model does it (no such method in the client list, `PR/common.rs:551-1746`). HIGH.
- **Child threads auto-subscribe every initialized connection** (`AS/lib.rs:1323-1345`), so their notifications and approval requests arrive on the same connection with the **child `threadId`**. The SDK router must accept unknown thread ids. HIGH.
- Parent-side items: `collabAgentToolCall` and `subAgentActivity {agentThreadId, agentPath, model}` (`PR/v2/item.rs:469-501`). Thread metadata: `parentThreadId, agentNickname, agentRole`, source `subAgent` (`PR/v2/thread_data.rs:225`, `286-288`). HIGH.

---

## 8. Configuration scopes

| Scope | Mechanism | Can set | Source |
|---|---|---|---|
| Process | `-c k=v`, `--strict-config`, `--listen`, `--session-source`, `--log-dir`, env/`CODEX_HOME` | base config | `AS/main.rs:33-90` |
| Server, persistent | `config/value/write`, `config/batchWrite` (`config.toml` on disk) | any key; model/effort/tier defaults are not hot reloaded | `PR/v2/config.rs:1241-1265` |
| Server, runtime | `experimentalFeature/enablement/set` | allow-listed features only | `AS/request_processors/config_processor.rs:70` |
| Thread | `thread/start|resume|fork` | `model, modelProvider, serviceTier, cwd, approvalPolicy, approvalsReviewer, sandbox, permissions, baseInstructions, developerInstructions, config{}` | `PR/v2/thread.rs:65-186`, `thread_processor.rs:1983-2020` |
| Thread, later | `thread/settings/update` [EXP] | `cwd, approvalPolicy, approvalsReviewer, sandboxPolicy, permissions, model, serviceTier, effort, summary, collaborationMode, disabledPluginIds, environments` | `PR/v2/thread.rs:264-328` |
| Turn (sticky) | `turn/start` | same set plus `runtimeWorkspaceRoots`; **no `config`, no instructions** | `PR/v2/turn.rs:181-319` |
| Turn only | `serviceTierForTurn`, `outputSchema` | | `turn.rs:280-298` |
| Mid-turn | `turn/settings/update` [EXP] | `approvalsReviewer, environments, model, effort, summary, serviceTier`; no policy or sandbox | `turn.rs:46-99` |

- `turn/start` overrides apply to **this and subsequent turns**, not one turn (`turn.rs:244-292`). HIGH.
- `turn/steer` takes no overrides (`turn.rs:333-362`). HIGH.
- **Resume of an already loaded thread ignores overrides**, logging a warning and returning success, when another client can still observe it (`thread_processor.rs:197-315`, `5095-5118`). Compare the response values with what you asked for. HIGH.
- Process `-c` is now "Deprecated. Override a legacy configuration key": unknown keys **fail startup** against a frozen field list that is not extended for new config fields (`utils/cli/src/config_override.rs:21-25`, `39-52`, `108-125`; `utils/cli/src/legacy_fields.rs:1-4`; `AS/main.rs:108`). Thread `config` does not go through that check. HIGH. The SDK should prefer thread `config`.
- Unknown keys in thread `config` are **ignored with a startup warning** (`config/src/loader/mod.rs:585-588`, `config/src/strict_config.rs:268`). With `--strict-config` the request fails with `unknown configuration field` (`config/src/loader/mod.rs:294-297`, `736-756`). HIGH.
- `config/read {includeLayers?, cwd?}` returns `{config, origins, layers?}`, including project layers for `cwd` (`PR/v2/config.rs:392-411`). HIGH.

---

## 9. Model, effort, service tier

- `model/list {modelProvider?, includeHidden?}` returns `id, model, supportedReasoningEfforts, defaultReasoningEffort, serviceTiers[{id,name,description}], defaultServiceTier, multiAgentVersion, inputModalities, isDefault` (`PR/v2/model.rs:77-196`). HIGH.
- Effort: `none, minimal, low, medium, high, xhigh, max, ultra, persistent`, or a custom string (`protocol/src/openai_models.rs:79-110`). Keep the Rust type open. HIGH.
- **`thread/start` has no `effort` field**; use `config.model_reasoning_effort` or the first `turn/start.effort`. HIGH.
- `serviceTier`: absent = unchanged, `null` = clear, string = set; `"default"` = explicit standard routing. Legacy `fast` maps to request value `priority` (`protocol/src/config_types.rs:541-565`, `turn.rs:271-284`). Model this as `Option<Option<String>>`. HIGH.
- Reasoning summary: `auto|concise|detailed|none` (`config_types.rs:77-83`).
- Watch `model/rerouted`, `model/verification`, `model/safetyBuffering/updated`.
- `personality` is deprecated.

---

## 10. System and developer instructions

- `baseInstructions` **replaces** the model's base prompt. Order: config value, else the one stored in history, else the model catalog's (`core/src/session/mod.rs:1098-1102`). HIGH.
- `developerInstructions` adds a developer message (`session/mod.rs:5840-5844`). HIGH.
- Both are thread-level only, and ignored on a loaded-thread resume (section 8). HIGH.
- Per turn changes go through `collaborationMode.settings.developer_instructions` [EXP] or `additionalContext` [EXP].
- Related config keys: `instructions`, `developer_instructions`, `model_instructions_file`, `include_permissions_instructions`, `include_apps_instructions`, `include_collaboration_mode_instructions`, `include_environment_context` (`config/src/config_toml.rs:261-286`). HIGH.
- Managed requirements can append developer instructions (`PR/v2/config.rs` `additional_developer_instructions`).
- `thread/start` response `instructionSources` lists loaded instruction files (`PR/v2/thread.rs:230-232`).

---

## 11. What this implies for `codex-agent` (recommendations, MEDIUM)

1. One exhaustive `ServerRequest` enum plus a handler trait whose **defaults refuse** (decline / empty grant / empty answers / error). The official Python SDK's default **accepts** command and file approvals (`../sdk/python/src/openai_codex/client.py:833-840`); do not copy that.
2. Answer every request, including unknown methods (JSON-RPC error). Dispatch handlers concurrently and cancel them on `serverRequest/resolved`.
3. Route by `threadId` and tolerate child threads.
4. A tool abstraction with two backends: dynamic tools (EXP) and an in-process HTTP MCP server. The latter also carries in-process hooks.
5. Typed builders per scope (thread / turn / mid-turn), so an option that a scope cannot set is unrepresentable.
6. After start/resume, verify the returned effective settings and surface mismatches.
7. Always send `approvalsReviewer`.
8. Generate wire types from the server's JSON schema export and pin the version; verify snake_case fields noted above.

## 12. PoCs owed (need a running app-server)

Left to the SDK build work. They need a running server and scratch files, outside this source-reading pass. `codex-cli 0.179.0`, the version of the source read, is installed.

1. `mcp_tool` hook declared through thread `config`, targeting a host HTTP MCP server, trusted through `"hooks.state"`, including whether the server is ready for `SessionStart`.
2. Default reviewer under a ChatGPT login with no `approvalsReviewer` set (cloud requirements are only known at runtime).

Coverage: read the protocol definitions and the relevant app-server, core, hooks and config paths by targeted search and excerpts, not whole crates. Not covered: realtime, remote control, account/login flows, environments/exec-server, `command/exec` and `process/*`, apps/connectors, `review/start`, memory, goals, queue.
