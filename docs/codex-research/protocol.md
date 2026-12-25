# Codex app-server: protocol and conversation lifecycle

Research for the Rust crate `codex-agent`, which drives `codex app-server`.

## How to read this

- Source: a local clone of `openai/codex`, tag `rust-v0.179.0` (commit `def35dcf1e`). Paths below are relative to its `codex-rs/` directory.
- Path aliases: `proto/` = `app-server-protocol/src/protocol/`, `srv/` = `app-server/src/`, `rp/` = `app-server/src/request_processors/`, `tr/` = `app-server-transport/src/transport/`.
- **[PROBE]** means observed on the installed `codex-cli 0.179.0` with a temporary `CODEX_HOME`. The lifecycle probes used a local mock Responses API (`wire_api="responses"`, `supports_websockets=false`, SSE) as the model provider. No real model was called. Event orders seen once are evidence of what happens, not a guarantee.
- Confidence: **HIGH** = read in source or observed. **MEDIUM** = inferred from source, or an ordering observed without a code guarantee. **LOW** = not verified.

## 1. What will bite the SDK

| # | Finding | Evidence | Conf. |
|---|---|---|---|
| 1 | An `item/started` may never get an `item/completed`. After an interrupt, a steer, or inside a review, the partial `agentMessage` is abandoned. `turn/completed` must close all open items. | [PROBE] interrupt, steer and review runs | HIGH |
| 2 | A steer preempts the model response in flight and samples again. The preempted text is not completed. This comes from feature `instant_interrupt`, on by default although marked under development. | [PROBE] plus `codex features list`; `features/src/lib.rs:304-305,1556` | HIGH (behaviour), MEDIUM (that the feature is the cause) |
| 3 | A review has two turn ids. `review/start` returns A, and items and `turn/completed` carry A. `turn/started` carries B. `turn/interrupt` with A fails: `expected active turn id A but found B`. | [PROBE]; `rp/turn_processor.rs:1865-1878` maps the delegate id back to the outer one | HIGH |
| 4 | In a review, `enteredReviewMode` items arrive **before** `turn/started`. | [PROBE] | HIGH |
| 5 | `thread/status/changed` to `idle` arrives **before** `turn/completed`. Only `turn/completed` ends a turn. | [PROBE] all turn runs | HIGH (observed), MEDIUM (guarantee) |
| 6 | `turn/start` during an active turn does not queue or fail: it steers, returns the same turn id, and applies the settings overrides to the running session. | `rp/turn_processor.rs:842-857`; `core/src/session/turn_input.rs:490-580`; [PROBE] | HIGH |
| 7 | `turn/start` during a review or compaction fails with `-32603` and a Rust debug string (`ActiveTurnNotSteerable { turn_kind: Compact }`). `turn/steer` gives the structured `-32600` form. | `rp/turn_processor.rs:860`; [PROBE] | HIGH |
| 8 | Unknown request fields are silently ignored. An older server accepts a newer option and does nothing with it. | [PROBE] `bogusField`; `srv/message_processor.rs:128-133` | HIGH |
| 9 | An unknown method returns `-32600` (`Invalid request: unknown variant ...`), not `-32601`. | [PROBE]; `srv/message_processor.rs:128-133` | HIGH |
| 10 | Stable (non-experimental) connections still receive experimental response fields (`environments`, `extra`, `historyMode`, `attachedToThreadId`). Gating of fields in outputs is partial. | [PROBE] `thread/start` without the capability; `srv/transport.rs:113-185` filters notifications and one request only | HIGH |
| 11 | The official Python SDK auto-**accepts** command and file approvals when the caller sets no handler. Do not copy this. | `sdk/python/src/openai_codex/client.py` `_default_approval_handler` (about line 832) | HIGH |
| 12 | One command can ask for approval twice: same `itemId`, new request id, `approvalId: "sandbox-retry:..."`, reason `command failed; retry without sandbox?`. It did not happen on every run. Answer by request id and expect zero or one retry. | [PROBE] section 7.14 | HIGH (observed), LOW (why it varies) |
| 13 | `fs/*`, `process/spawn` and `thread/shellCommand` run with no Codex sandbox; `command/exec` is sandboxed by default. Whoever reaches the socket has the user's filesystem, whatever the thread's policy says. | [PROBE] section 7.15; `srv/request_processors/fs_processor.rs:75-201` | HIGH |
| 14 | Threads made through `codex app-server` are recorded with source `vscode`, so they mix with the user's interactive sessions and `sourceKinds: ["appServer"]` returns none of them. Keep your own list of thread ids. | [PROBE] section 7.15; `cli/src/main.rs:1471` | HIGH |
| 15 | A managed daemon restart continues the interrupted turn by itself, as a new turn with no `userMessage`. | [PROBE] section 7.14; `srv/request_processors/daemon_continuation.rs:80-110` | HIGH |

## 2. Wire format

| Claim | Evidence | Conf. |
|---|---|---|
| Default transport is stdio: one JSON object per line, `\n` terminated. Also `unix://`, `ws://IP:PORT`, `off`. | `tr/stdio.rs:55-78,139-160`; `codex app-server --help` | HIGH |
| JSON-RPC 2.0 shapes **without** `"jsonrpc":"2.0"`. Sending the field is tolerated. | `app-server-protocol/src/rpc.rs:1-2`; [PROBE] | HIGH |
| `id` is a string or an i64, echoed unchanged. Server request ids start at 0 and are a separate id space from client ids. | `rpc.rs:14-19`; [PROBE] | HIGH |
| Message kinds are told apart by fields: `method`+`id` = request, `method` = notification, `id`+`result` = response, `id`+`error` = error. | `rpc.rs` `JSONRPCMessage` (untagged) | HIGH |
| Notifications carry an extra top-level `emittedAtMs` (optional, absent on old servers). | `proto/common.rs:2295-2312`; [PROBE] | HIGH |
| Requests may carry `trace` (W3C trace context). | `rpc.rs:46-58` | HIGH |
| `params` is required for methods whose params are a struct, even when all fields are optional (`thread/loaded/list` without it fails: `missing field params`). | [PROBE] | HIGH |
| A line that does not parse is logged and dropped with no reply. The SDK will see a hang, so every request needs a timeout. | `tr/mod.rs:214-218`; [PROBE] | HIGH |
| Responses are not in request order. Requests are serialized per scope (thread id, thread path, `config`, `account-auth`, process id and so on); others run concurrently. | `proto/common.rs:132-213` | HIGH |
| Inbound queue holds 128. A **request** that does not fit gets `-32001 "Server overloaded; retry later."`; notifications and responses wait instead. A rejected request was not processed, so retrying it is safe. | `tr/mod.rs:24,220-259` | HIGH |
| On stdio a slow reader blocks the server (backpressure). On connections with a disconnect token (WebSocket) a full outbound queue disconnects the client. The SDK must drain stdout on its own task, independent of consumer speed. | `srv/transport.rs:183-215` | HIGH |
| Drain stderr as well. | `tr/stdio.rs:184-190` (the server guards against blocked stderr at shutdown) | MEDIUM |
| Closing stdin is the shutdown signal. SIGTERM also works. A 45 s watchdog bounds teardown. | `tr/stdio.rs:54-76,160-196` | HIGH |
| `ws://` and `unix://` both use a WebSocket upgrade, one JSON message per text frame, same handshake and messages as stdio. Two successive WebSocket connections to one server each initialized on their own. [PROBE] | HIGH |
| WebSocket upgrades carrying an `Origin` header are rejected (`403` [PROBE]); non-loopback listeners need auth. | `tr/websocket.rs:36,77-105` | HIGH |
| User text is limited to 1,048,576 characters. The error has `data.max_chars` (code string `input_too_large`). | `protocol/src/user_input.rs:11`; `rp/turn_processor.rs:636-647`; `srv/error_code.rs` | HIGH |

## 3. Initialize handshake

Order: `initialize` request, its response, then the `initialized` notification.

| Claim | Evidence | Conf. |
|---|---|---|
| Any other request first returns `-32600 "Not initialized"`. A second `initialize` returns `"Already initialized"`. | `srv/message_processor.rs:1057`; `rp/initialize_processor.rs:63`; [PROBE] | HIGH |
| The server does not wait for `initialized`: `thread/start` worked and notifications flowed without it. Send it anyway. It is the only client notification. | `srv/message_processor.rs` `process_notification` only logs; `proto/common.rs:2314-2316`; [PROBE] | HIGH |
| `clientInfo {name, title?, version}`. `name` must be a valid HTTP header value and becomes the process originator and User-Agent suffix (except `codex_app_server_daemon` and `codex-backend`). It is visible upstream. Let the SDK user set it. | `rp/initialize_processor.rs:16,110-185` | HIGH |
| Response: `userAgent`, `codexHome`, `platformFamily`, `platformOs`. There is **no** version or protocol field and no capability list. The server version can only be parsed out of `userAgent` (`probe/0.179.0 (...)`). | `proto/v1.rs:78-88`; [PROBE] | HIGH |
| Right after the response the server pushes `remoteControl/status/changed`, and may push `configWarning` and `account/updated`. | [PROBE]; `srv/message_processor.rs` `finish_json_initialize` | HIGH |

`capabilities` (`proto/v1.rs:46-75`), all HIGH:

| Field | Effect |
|---|---|
| `experimentalApi` | unlocks experimental methods, fields and notifications |
| `requestAttestation` | server may send `attestation/generate` |
| `requiredHumanApproval` | needs `experimentalApi`; enables `kind:"humanCommand"` approvals (`app-server/README.md:1-20`) |
| `explicitGatewayOauth` | no automatic browser login for gateway providers; sticky for the process |
| `mcpServerOpenaiFormElicitation` | legacy opt-in, use `extensions` |
| `optOutNotificationMethods` | exact method names to suppress |
| `extensions` | MCP extension settings |

## 4. Experimental API gating

| Claim | Evidence | Conf. |
|---|---|---|
| Gated per connection by `capabilities.experimentalApi`. A gated method or field returns `-32600 "<reason> requires experimentalApi capability"`, for example `thread/start.dynamicTools`. | `app-server-protocol/src/experimental_api.rs:30-32`; [PROBE] | HIGH |
| Field-level gating applies to methods marked `inspect_params`, and recurses into nested types such as `askForApproval.granular`. An empty `dynamicTools: []` still counts as using the field. | `proto/common.rs:93-106`; `proto/v2/turn.rs` `#[experimental(nested)]`; [PROBE] | HIGH |
| Experimental notifications are dropped for connections without the capability. | `srv/transport.rs:128-131` | HIGH |
| Experimental fields are stripped from `item/commandExecution/requestApproval` for such connections. | `srv/transport.rs:172-181` | HIGH |
| Outputs are otherwise not filtered consistently (finding 10). Deserialize tolerantly. | [PROBE] | HIGH |

Recommendation: the SDK sends `experimentalApi: true` by default and offers an opt-out. Much of the surface users will want (dynamic tools, queue, settings update, permissions profiles, collaboration mode, `beforeTurnId`, environments) is experimental. The price is that experimental shapes may change in any release. (MEDIUM)

## 5. Method catalogue

Counts from `proto/common.rs`: **199 client requests (86 experimental), 10 server requests, 90 server notifications (26 annotated experimental), 1 client notification.** `*` = experimental. The number after `:` is the line in `proto/common.rs`. Generated by script over the three macro blocks, so the lists are complete. HIGH.

The exported experimental JSON schema omits 3 legacy requests (`getAuthStatus`, `getConversationSummary`, `gitDiffToRemote`) and 2 notifications (`rawResponse/completed`, `rawResponseItem/completed`); the stable schema has 110 client requests. HIGH.

**Reading depth.** Every method, server request and notification has its params and response fields extracted from source in Appendix A, with the types they nest. Handlers were read for: initialize, `thread/start|resume|fork|revert|compact/start|unsubscribe`, `turn/start|steer|interrupt`, `review/start`, `fs/*` (sandbox argument only), the approval requests, turn and item notifications, errors. For the other domains the types and their doc comments were read and the handlers were not, except where a probe is cited; read the handler before relying on behaviour that no doc comment or probe states. (HIGH)

### 5.1 Client requests

| Domain | Methods |
|---|---|
| handshake and legacy | `initialize`:552, `getConversationSummary`:1701, `gitDiffToRemote`:1706, `getAuthStatus`:1712, `fuzzyFileSearch`:1719 |
| thread: lifecycle | `thread/start`:604, `resume`:610, `fork`:616, `archive`:635, `unarchive`:808, `delete`:640, `unsubscribe`:646, `revert`:846, `compact/start`:813, `name/set`:670, `metadata/update`:732, `settings/update`*:771 |
| thread: reading | `thread/list`:851, `loaded/list`:955, `read`:960, `turns/list`:971, `items/list`:986, `items/read`*:996, `images/read`*:1005, `metadata/list`*:981, `timeline/list`*:1253, `search`*:920, `search/stream`*:928, `search/cancel`*:935, `search/stream/cancel`*:942, `searchOccurrences`*:949, `readState/update`*:966 |
| thread: actions | `thread/inject_items`:1018, `shellCommand`:818, `approveGuardianDeniedAction`:823, `guardianReview`*:1012, `prepareApprovedPlan`*:1024, `sample`*:623, `sample/cancel`*:630, `prediction/request`*:676, `environment/attach`*:765, `increment_elicitation`*:656, `decrement_elicitation`*:665, `memoryMode/set`*:778, `memory/read`*:784 |
| thread: goals, queue, terminals | `thread/goal/set|get|clear`:681,686,691; `queue/add|list|update|delete|reorder|start`*:697-727; `backgroundTerminals/clean|list|terminate`*:829,835,841 |
| thread: organisation | `thread/attachment/add|list|remove`:738,743,753; `attachmentOwner/list`:748; `section/move`:758; `threadSection/list|create|update|delete`:899-914; `project/list|read|create|import|update|move|delete`*:858-894 |
| thread: realtime | `thread/realtime/start|appendAudio|appendText|appendSpeech|stop|list|listVoices`*:1223-1265 |
| turn and review | `turn/start`:1198, `turn/steer`:1211, `turn/interrupt`:1217, `turn/settings/update`*:1205, `review/start`:1270 |
| model and provider | `model/list`:1276, `modelProvider/list|config/write|default/set|capabilities/read`:1296-1312, `collaborationMode/list`*:1376, `permissionProfile/list`:1322, `experimentalFeature/list|enablement/set`:1317,1327 |
| config | `config/read`:1650, `config/value/write`:1675, `config/batchWrite`:1681, `config/mcpServer/reload`:1416, `configRequirements/read`:1688, `externalAgentConfig/detect|import|import/recordHistory|import/readHistories`:1655-1670 |
| skills, hooks, plugins, apps | `skills/list|extraRoots/set|config/write`:1029,1034,1183; `hooks/list`:1039; `marketplace/add|remove|upgrade`:1044-1054; `plugin/list|search*|installed|reconcile|read|skill/read|share/{save,updateTargets,list,checkout,delete}|install|uninstall`:1059-1193; `app/read|list|installed`:1115-1125 |
| MCP | `mcpServer/oauth/login`:1410, `resource/read`:1428, `tool/call`:1448, `event/stream/start|stop`*:1435,1442, `mcpServerStatus/list`:1422 |
| filesystem and processes | `fs/readFile|writeFile|createDirectory|getMetadata|readDirectory|remove|copy|watch|unwatch`:1132-1178, `fs/createUniqueDirectory`*:1148; `command/exec|exec/write|exec/terminate|exec/resize`:1597-1616; `process/spawn|writeStdin|kill|resizePty`*:1623-1644; `fuzzyFileSearch/sessionStart|sessionUpdate|sessionStop`*:1725-1737 |
| account and auth | `account/read`:1694, `login/start`:1465, `login/cancel`:1500, `logout`:1529, `rateLimits/read`:1541, `rateLimitResetCredit/consume`:1547, `usage/read`:1553, `securitySetup/read`:1535, `workspaceMessages/read`:1572, `sendAddCreditsNudgeEmail`:1578, `gatewayOAuth/read|login|cancel`:1281-1291, `bedrock/discover|setup|checkGovCloudRequirements`*:1473-1494, `gcp/setup`*:1487, `voiceSettings/read|write`*:1560,1566; `accountSession/add|list|switch`*:1507-1522 |
| platform and misc | `server/diagnostics`*:560, `userVerification/status|enroll|delete|verify|cancel`*:567-595, `remoteControl/enable|disable|status/read|pairing/start|pairing/status|client/list|client/revoke`*:1333-1369, `environment/add|info|status`*:1390-1404, `memory/status|reset`*:790,796, `rollout/compress`*:803, `windowsSandbox/setupStart|readiness`:1454,1459, `feedback/upload|save`:1584,1590, `mock/experimentalMethod`*:1383 |

`thread/rollback` has been removed; use `thread/revert` (`app-server/README.md:890-899`). HIGH.

### 5.2 Server requests (the SDK must answer every one)

| Method | Line | Reply |
|---|---|---|
| `item/commandExecution/requestApproval` | 2016 | `{decision}`: `accept`, `acceptForSession`, `{acceptWithExecpolicyAmendment:{execpolicy_amendment}}`, a network-policy amendment variant, `decline`, `cancel` (`proto/v2/item.rs:71`) |
| `item/fileChange/requestApproval` | 2023 | `{decision}`: `accept`, `acceptForSession`, `decline`, `cancel` (`proto/v2/item.rs:120-129`) |
| `item/permissions/requestApproval` | 2041 | `{permissions, scope?, strictAutoReview?}` (`proto/v2/permissions.rs:886`) |
| `item/tool/requestUserInput` | 2029 | `{answers: {questionId: ...}}` (`proto/v2/item.rs:2060`) |
| `item/tool/call` (dynamic tool) | 2047 | `DynamicToolCallResult`; registered via `thread/start.dynamicTools`* |
| `mcpServer/elicitation/request` | 2035 | `{action, content?, _meta?}` (`proto/v2/mcp.rs:941`) |
| `account/chatgptAuthTokens/refresh` | 2052 | `{accessToken, chatgptAccountId, chatgptPlanType?}` (externally managed auth) |
| `attestation/generate` | 2058 | `{token}`, only with `requestAttestation` |
| `ApplyPatchApproval`, `ExecCommandApproval` | 2066, 2072 | legacy v1 turns only; a v2 client should answer with an error |

All HIGH for existence and shapes.

Approval semantics:

- `availableDecisions` lists what to offer. [PROBE] it was `accept`, the amendment, `cancel`; a reply of `decline` was still honoured. HIGH.
- `decline`: the command is refused and the turn continues. `cancel`: the turn is aborted. `srv/bespoke_event_handling.rs` `on_command_execution_request_approval_response` (about 2096-2097). HIGH.
- A JSON-RPC **error** reply counts as a failed approval, except `data.reason == "turnTransition"`, which the server produces itself. `srv/bespoke_event_handling.rs:1762,2077`. HIGH for command approvals, MEDIUM for the other request types.
- When a turn starts, finishes or is interrupted, pending requests are cancelled server side (`srv/outgoing_message.rs:310-325`; `srv/bespoke_event_handling.rs:163-167`). A late reply is logged and ignored (`outgoing_message.rs:715-743`). HIGH.
- `serverRequest/resolved {threadId, requestId}` tells the client to dismiss a prompt. After an interrupt it arrived **after** `turn/completed`. `outgoing_message.rs:299-308`; [PROBE]. HIGH.
- Requests go to all subscribed connections and are replayed to a connection that resumes the thread (`rp/thread_lifecycle.rs`, end of `handle_pending_thread_resume_request`, line 1089 onward). HIGH.
- While waiting, the thread status is `active` with `activeFlags: ["waitingOnApproval"]` or `waitingOnUserInput`. [PROBE]; `proto/v2/thread.rs:1865`. HIGH.

### 5.3 Server notifications

| Group | Methods (line in `proto/common.rs`) |
|---|---|
| errors and warnings | `error`:2162, `warning`:2255, `guardianWarning`:2256, `deprecationNotice`:2257, `configWarning`:2258 |
| thread | `thread/started`:2163, `status/changed`:2164, `archived`:2167, `deleted`:2168, `unarchived`:2169, `closed`:2170, `reverted`:2171, `name/updated`:2173, `section/changed`:2174, `attachment/updated`:2175, `goal/updated`:2176, `goal/cleared`:2179, `tokenUsage/updated`:2192, `compacted`:2247 (deprecated), `readState/changed`*:2166, `prediction/updated`*:2178, `queue/changed`*:2181, `project/updated`*:2185, `environment/connected|disconnected`*:2187,2189, `settings/updated`*:2191, `sample/textDelta`*:2194, `search/partial`*:2220 |
| turn and hooks | `turn/started`:2195, `completed`:2197, `diff/updated`:2199, `plan/updated`:2200, `moderationMetadata`*:2253, `hook/started|completed`:2196,2198 |
| item | `item/started`:2201, `completed`:2206, `agentMessage/delta`:2211, `plan/delta`:2213, `reasoning/summaryTextDelta|summaryPartAdded|textDelta`:2243-2245, `commandExecution/outputDelta`:2224, `commandExecution/terminalInteraction`:2225, `fileChange/outputDelta`:2227 (deprecated), `fileChange/patchUpdated`:2228, `mcpToolCall/progress`:2230, `autoApprovalReview/started|completed`:2202,2203, `autoApprovalReview/strictReviewRequired`*:2205 |
| raw (internal) | `rawResponseItem/completed`:2208, `rawResponse/completed`:2210 |
| requests and processes | `serverRequest/resolved`:2229, `command/exec/outputDelta`:2215, `process/outputDelta|exited`*:2218,2223 |
| model | `model/rerouted`:2248, `verification`:2249, `safetyBuffering/updated`:2254, `modelProvider/authRecoveryStarted|Completed`:2250,2251 |
| account and integrations | `account/updated`:2235, `rateLimits/updated`:2237, `login/completed`:2291, `gatewayOAuth/changed`:2236, `mcpServer/oauthLogin/completed`:2231, `startupStatus/updated`:2232, `event/stream/notification`*:2234, `app/list/updated`:2238, `skills/changed`:2172, `project/changed`*:2183, `externalAgentConfig/import/progress|completed`:2240,2241 |
| misc | `fs/changed`:2242, `remoteControl/status/changed`:2239, `fuzzyFileSearch/sessionUpdated|sessionCompleted`:2259,2260, `windows/worldWritableWarning`:2285, `windowsSandbox/setupCompleted`:2286 |
| realtime | `thread/realtime/{started, itemAdded, item/started, item/transcript/delta, item/completed, transcript/delta, transcript/done, outputAudio/delta, sdp, error, closed}`*:2262-2282 |

## 6. Object model

| Object | Notes | Evidence |
|---|---|---|
| Thread | `id`, `sessionId` (shared by a session tree), `forkedFromId`, `parentThreadId` (subagents), `status`, `ephemeral`, `historyMode`, `path` | `proto/v2/thread_data.rs:205` |
| Turn | `id`, `status`: `completed|interrupted|failed|inProgress`, `error`, `items`, `itemsView`: `notLoaded|summary|full`, timestamps in seconds | `thread_data.rs:402-428`; `turn.rs:34` |
| ThreadItem | flat `{type, id, ..., startedAtMs, completedAtMs}` | `proto/v2/item.rs:262,323` |
| ThreadStatus | `notLoaded`, `idle`, `systemError`, `active{activeFlags}` | `proto/v2/thread.rs:1865` |

Item types (HIGH): `userMessage`, `hookPrompt`, `agentMessage`, `functionCallOutput`, `plan`, `reasoning`, `commandExecution`, `fileChange`, `mcpToolCall`, `dynamicToolCall`, `collabAgentToolCall`, `subAgentActivity`, `webSearch`, `imageView`, `sleep`, `imageGeneration`, `enteredReviewMode`, `exitedReviewMode`, `contextCompaction`.

User input types: `text` (with `text_elements`, snake_case on the wire), `image` (`url` or `fileId`), `localImage`, `audio`, `localAudio`, `skill`, `mention` (`proto/v2/turn.rs:489`). HIGH.

`turn.items` in notifications is **not** the transcript (HIGH, [PROBE], `proto/turn_items_view.rs`):

- `turn/started`: empty, `notLoaded`.
- `turn/completed` when completed: `summary` (the opening prompt and the last agent message). One item was observed in live runs.
- `turn/completed` when failed or interrupted, and after compaction: empty, `notLoaded`.

The SDK must build the turn result from `item/*` notifications.

## 7. Lifecycle and event order

### 7.1 Start a thread

```
-> thread/start {cwd, model, sandbox, approvalPolicy, ...}
<- response {thread, model, modelProvider, cwd, approvalPolicy, sandbox, reasoningEffort, instructionSources, ...}
<- thread/started {thread}
```

The response is sent before the notification (`rp/thread_processor.rs:1885-1975`). The thread is auto-subscribed for the calling connection. HIGH. `historyMode` defaulted to `paginated` [PROBE]. Config overrides go in `config` (a map), params in `proto/v2/thread.rs:65`.

### 7.2 A normal turn (observed)

```
-> turn/start {threadId, input}
<- response {turn: {id, status: inProgress}}
<- thread/status/changed active
<- turn/started
<- item/started userMessage -> item/completed userMessage
<- item/started agentMessage (text "")
<- item/agentMessage/delta ...
<- item/completed agentMessage (full text; authoritative)
<- thread/tokenUsage/updated, account/rateLimits/updated
<- thread/status/changed idle
<- turn/completed {status: completed}
```

- Route by `turnId` and buffer events that arrive before the `turn/start` response. The response is written by the request handler and events by the thread listener task, so their order is not guaranteed. MEDIUM.
- `thread/tokenUsage/updated` and `account/rateLimits/updated` arrive several times per turn. HIGH.
- A submitted prompt is echoed as a `userMessage` item carrying your `clientUserMessageId` as `clientId`. MEDIUM (field read, echo not asserted with an id).

With a command needing approval:

```
item/started commandExecution(inProgress)
thread/status/changed active [waitingOnApproval]
item/commandExecution/requestApproval   (request; reply with a decision)
serverRequest/resolved
thread/status/changed active []
item/completed commandExecution(completed|failed|declined)
```

HIGH [PROBE]. Guardian may emit the command's `item/started` early; the server suppresses the duplicate (`srv/bespoke_event_handling.rs:1095-1106`).

A file change (observed, `approvalPolicy: untrusted`, `apply_patch` run through `exec_command`):

```
item/started fileChange(inProgress, changes[{path, kind, diff}])
item/fileChange/requestApproval   (request; no diff in it, join on itemId)
serverRequest/resolved
item/completed fileChange(completed)
turn/diff/updated {diff}          (again after the final agent message)
```

HIGH [PROBE]. The patch surfaced as `fileChange`, not `commandExecution`.

### 7.3 Steer

`turn/steer {threadId, expectedTurnId, input}` returns `{turnId}`. No new `turn/started`. The input appears later as a new `userMessage` item in the same turn, and the model is resampled (findings 1, 2). Steer cannot change model, sandbox or other settings (`proto/v2/turn.rs:333`). HIGH.

Failures, all `-32600` (`rp/turn_processor.rs:1325-1440`):

| Case | Message / data |
|---|---|
| no active turn | `no active turn to steer` |
| wrong id | ``expected active turn id `x` but found `y` `` (the actual id is only in the message) |
| review or compaction | `cannot steer a review|compact turn`, `data.codexErrorInfo.activeTurnNotSteerable.turnKind` |
| other | `input must not be empty`, `active turn uses a different output schema` |

HIGH. A turn can end between your check and the call, so the SDK should treat "no active turn" as a normal outcome and offer `steer_or_start` (which is what `turn/start` already does).

### 7.4 Interrupt

`turn/interrupt {threadId, turnId}`:

- The response is **deferred** until the turn actually aborts, then comes before `turn/completed{status: interrupted}` (`srv/bespoke_event_handling.rs:1270-1285,1659-1678`; [PROBE]). HIGH.
- No `error` notification for a plain interrupt. `turn.error` is set only for some abort causes, such as the review circuit breaker (`app-server/README.md:263-270`). HIGH.
- Already finished: `-32600 "no active turn to interrupt"`. Benign race. HIGH.
- `turnId: ""` interrupts thread startup and returns at once (`rp/turn_processor.rs:1736-1741`). HIGH.
- A pending approval ends as `item/completed declined`. [PROBE] HIGH.
- Review turns: use the id from `turn/started` (finding 3).
- Background terminals are separate: `thread/backgroundTerminals/*`. MEDIUM that interrupt leaves them running.

### 7.5 Resume, unsubscribe, unload

- `thread/resume {threadId}` (precedence for unloaded threads: `history` > `path` > `threadId`; on a running thread it rejoins, and `path` is only checked for consistency). `proto/v2/thread.rs:395-411`. HIGH.
- Response: `thread`, config snapshot, optional `initialTurnsPage`*, `turnsBackwardsCursor`, `itemsBackwardsCursor`, `itemsRevision`. Then, for a running turn, `item/started` for unfinished items, token usage, goal snapshot (`thread/goal/updated|cleared`), and pending server requests (`rp/thread_lifecycle.rs:1089-1420`; `app-server/README.md:57-65`). Replay is best effort: an `item/completed` may arrive for an item never seen started. HIGH.
- Full history in the response is deprecated for paginated threads and triggers `deprecationNotice`. Send `excludeTurns: true` and page with `thread/turns/list` and `thread/items/list` (`rp/thread_processor.rs:81-82`; [PROBE]). HIGH.
- A thread being unloaded rejects resume with a "closing" error (`rp/thread_lifecycle.rs`, `thread_closing_for_resume`). Retry after `thread/closed`. MEDIUM.
- `thread/unsubscribe` does not close the thread. An idle thread with no subscribers unloads after `thread_unload_delay_secs` (default 60), then `thread/closed` (`core/src/config/mod.rs:4487-4488`; `rp/thread_lifecycle.rs:660-720,920-986`). HIGH.
- Subagent threads under multi-agent v2 reject direct input (`rp/thread_input.rs:23-37`). HIGH.

### 7.6 Fork

`thread/fork {threadId, lastTurnId? | beforeTurnId*, ephemeral?, excludeTurns?, ...overrides}` (`proto/v2/thread.rs:620`).

Observed order: `deprecationNotice` (only without `excludeTurns`), response, `thread/tokenUsage/updated` for the new thread, `thread/started`. HIGH. `lastTurnId` is inclusive, must not be in progress, and cannot be combined with `beforeTurnId`. `attachToSource`* forks emit no `thread/started` (`rp/thread_processor.rs:6260-6310`). HIGH.

### 7.7 Revert

`thread/revert {threadId, beforeTurnId}`: drops that turn and all later ones. **History only, files are not restored** (`proto/v2/thread.rs:1409-1413`). HIGH.

- Requires a loaded, persisted, paginated thread (`rp/thread_processor.rs:2445-2475`). HIGH.
- The server shuts the thread runtime down and builds a new one, so a running turn is ended (`:2480-2530`). HIGH; probed with a live turn (section 7.11).
- Observed: `thread/status/changed notLoaded`, `idle`, response (`thread.turns` always empty), `thread/reverted`. HIGH.

### 7.8 Compaction

`thread/compact/start {threadId}` returns `{}` at once. It then runs as an ordinary turn: `status active`, `turn/started`, `item/started contextCompaction`, token usage updates, `item/completed contextCompaction`, `idle`, `turn/completed`. The `turn/started` notification is the only source of the turn id. No `thread/compacted` was sent. [PROBE]; `rp/thread_processor.rs:2800-2820`; `srv/bespoke_event_handling.rs:1023-1027`. HIGH.

Core aborts any running turn with reason `Replaced` before a compaction task (`core/src/session/handlers.rs:413-415`). Do not call it during a turn. MEDIUM. Automatic compaction appears as a `contextCompaction` item inside a normal turn. MEDIUM.

### 7.9 Review

`review/start {threadId, target, delivery?}`; targets `uncommittedChanges`, `baseBranch{branch}`, `commit{sha,title?}`, `custom{instructions}`; delivery is inline only (`proto/v2/review.rs`; `app-server/README.md:420-426`). HIGH.

Observed: response `{turn, reviewThreadId}`; `enteredReviewMode` started/completed; `status active`; `turn/started` (other id); `userMessage`; delegate `agentMessage` started and never completed; `exitedReviewMode` (carries the review text); `agentMessage` started/completed; `idle`; `turn/completed`. HIGH.

### 7.10 Other item types (mock harness over `ws://`)

All HIGH [PROBE] for order with a scripted model; a real model may interleave differently.

| Case | Observed order |
|---|---|
| reasoning | `item/started reasoning`, `summaryPartAdded`, `summaryTextDelta`, `textDelta`, `item/completed`, then the message |
| plan mode (`collaborationMode.mode="plan"`) | `agentMessage` starts, then a `plan` item starts, streams `item/plan/delta` and completes **inside** it. More than one item can be open. |
| `update_plan` tool | only `turn/plan/updated`, no item. The tool is off unless `tools.update_plan.enabled = true` (`core/src/config/mod.rs:3019-3025`); a call without it returns `unsupported call`. |
| web search | `item/started webSearch`, `item/completed`, no deltas |
| MCP tool | `item/started mcpToolCall`, `waitingOnApproval`, **`mcpServer/elicitation/request`** with `_meta.codex_approval_kind` (tool approval uses elicitation, reply `{action:"accept",content:{}}`), `serverRequest/resolved`, `item/completed` |
| subagent | parent gets `collabAgentToolCall` (`spawnAgent`, then `wait`). The child's `turn/*` and `item/*` events arrive on the same connection under a **new `threadId`**, with no `thread/started` seen for it. `spawnAgent` completes before the child's `turn/started`. The router must accept unknown thread ids. |

### 7.11 Concurrency (mock harness over `ws://`)

| Case | Observed |
|---|---|
| second connection runs `thread/resume` during a turn | response `status: active`, a replayed `item/started` for the open item, then both connections receive the rest and `turn/completed` |
| `thread/fork` during a turn | succeeds; the original continues. In the copy the running turn is `interrupted` and holds only the user message. |
| `thread/revert` of the running turn | `idle`, `turn/completed{interrupted}`, `notLoaded`, `idle`, response, `thread/reverted` |

HIGH [PROBE].

### 7.12 Server side effects

On start, `app-server` with a fresh `CODEX_HOME` runs `git fetch` of `https://github.com/openai/plugins.git` to sync curated plugins, and that process **outlived the server** (parent pid 1) after it was terminated. [PROBE] HIGH. An SDK that promises clean shutdown should kill the process group. MEDIUM.

### 7.13 Remaining item types and server requests (mock harness over stdio)

All observed with `item/started` then `item/completed`, and `serverRequest/resolved` after each answer. HIGH for what was seen; the model side was a mock.

| Item or request | What produced it | Notes |
|---|---|---|
| `imageView` | model calls `view_image {path}` | only `path` on the item; the image goes to the model as a data URL |
| `sleep` | model calls `clock.sleep {duration_ms}` with `[features.sleep_tool] enabled=true, mode="always_on"` | `durationMs` |
| `imageGeneration` | model calls `image_gen.imagegen {prompt}`; the server then POSTs `<base_url>/images/generations` | completed item has base64 `result` and `savedPath` under `CODEX_HOME/generated_images/<threadId>/`. The tool exists only with Codex-backend auth or a provider that sends `x-openai-actor-authorization` (`core/src/tools/spec_plan.rs:1086-1118`, `ext/image-generation/src/extension.rs:61-68`). A streamed `image_generation_call` produced no item (`core/src/stream_events_utils.rs:526-541`) |
| `dynamicToolCall` + `item/tool/call` | `thread/start.dynamicTools` (experimental), model calls it | request has `callId`, `tool`, `arguments`, `supportedResultFormat`; the reply `{success, contentItems}` fills the completed item |
| `item/tool/requestUserInput` | `message_user.request_user_input` with feature `default_mode_request_user_input` | thread flag `waitingOnUserInput`; the server set `isOther: true`, `isBlocking: false`; no item of its own |
| `item/permissions/requestApproval` | `permissions.request_permissions` with feature `request_permissions_tool` | flag `waitingOnApproval`; reply `{permissions, scope}`; no item of its own |
| `functionCallOutput` | `turn/start` with `toolOutput` and empty `input` (`rp/turn_processor.rs:680-775`) | the turn has no `userMessage` |
| `hookPrompt` + `hook/started|completed` | a `Stop` hook in `CODEX_HOME/hooks.json` returning `{"decision":"block"}` | hooks start `untrusted` and do not run until `hooks.state."<key>".trusted_hash` equals `currentHash` from `hooks/list`; run `status` was `blocked`, the prompt item followed, and the same turn sampled again |

### 7.14 Several clients and the shared daemon

Run with a temporary `CODEX_HOME`. The user's own daemon was not touched.

- `codex app-server daemon start` prints one JSON object (`status: started`, `socketPath`, `pid`, versions); a second call says `alreadyRunning`. On first start it copies the CLI package into `CODEX_HOME/packages/app-server-daemon/`. State, socket (directory mode 0700) and locks are per `CODEX_HOME`. HIGH [PROBE]
- The socket speaks WebSocket. `codex app-server proxy` relays raw bytes over stdio, so the client still does the HTTP upgrade and framing. Direct connect and proxy both worked. HIGH [PROBE]
- A connection that did not start or resume a thread gets `thread/started` and `thread/status/changed` for it, but no turn or item events. HIGH [PROBE]
- `thread/resume` while an approval is pending replays the open `item/started` and the server request with the **same request id**. The request goes to every subscriber; the first answer wins and the others get `serverRequest/resolved`. HIGH [PROBE]
- A pending approval survives the disconnect of the client that started the turn: a later client resumes, receives it and answers. HIGH [PROBE]
- `turn/start` while that approval was pending returned the running turn id (it steers). HIGH [PROBE]
- `approvalId: "sandbox-retry:..."`: a command accepted under `sandbox: read-only` sometimes raised a second request after failing (seen in most runs, not all; with one client and with two). Without it the item ends `failed`. HIGH (observed)
- `daemon restart` during a turn: clients get EOF; after `shutdownGraceSeconds` the old process is forced down; on reconnect the turn reads `interrupted` and a **new turn** is in progress that finishes the work. The server injects hidden context telling the model to check state before repeating actions, only when the thread has one local environment and the permission profile is unchanged (`srv/request_processors/daemon_continuation.rs:80-110`). HIGH [PROBE]
- `daemon stop` removes the socket; `daemon version` then exits 1. HIGH [PROBE]

### 7.15 Sandbox and listing checks

With `sandbox_mode` at its default (`command/exec` could not write outside the workspace):

| Call | Wrote outside the thread's cwd |
|---|---|
| `fs/writeFile` | yes |
| `process/spawn` (experimental) | yes |
| `thread/shellCommand` | yes; appears as a `commandExecution` item with `source: "userShell"` |
| `command/exec` | no, `Operation not permitted` |

`thread/list {}` returned the probe threads with `source: "vscode"`; `sourceKinds: ["appServer"]` returned an empty list. `codex app-server` passes that source itself (`cli/src/main.rs:1471`); the `--session-source` flag belongs to the standalone server binary (`app-server/src/main.rs:54-62`). HIGH [PROBE]

### 7.16 Rules from the other domains

From doc comments; none probed. HIGH that the comment says so, MEDIUM that the server does it.

| Domain | Rule | Where |
|---|---|---|
| `command/exec` | the response waits for process exit; `processId` and `outputDelta` belong to the connection, and closing it terminates the process; streamed bytes are not repeated in the response | `proto/v2/command_exec.rs:30,202` |
| `process/*` | returns once started, ends with `process/exited`; `processHandle` is per connection; `timeoutMs: null` and `outputBytesCap: null` remove the limits, omitting them keeps defaults | `proto/v2/process.rs:28` |
| `fs/watch` | `watchId` is per connection | `proto/v2/fs.rs:220` |
| `fs/remove` | `force` defaults to true | `proto/v2/fs.rs:179` |
| `thread/shellCommand` | timeout defaults to one hour; 0 means immediate | `proto/v2/thread.rs:1312` |
| `thread/revert` | history only; files on disk stay as they are | `proto/v2/thread.rs:1415` |
| `thread/list` | empty `sourceKinds` means interactive sources; a non-empty `originators` is rejected by the local server | `proto/v2/thread.rs:1530` |
| `thread/search/partial` | best effort; match by `requestId` | `proto/v2/thread.rs:1764` |
| `account/rateLimits/updated` | sparse: merge into the last `account/rateLimits/read`; do not infer recovery from percentages | `proto/v2/account.rs:855,392` |
| `account/gatewayOAuth/changed` | `authUrl` goes only to the connection that started the login | `proto/v2/account.rs:722` |
| `config/batchWrite` | `reloadUserConfig` hot-reloads loaded threads, except session-static model, effort and tier defaults | `proto/v2/config.rs:1255` |
| `plugin/reconcile` | the response lists changes, it does not say the runtime is ready | `proto/v2/plugin.rs:214` |
| `environment/status` | observes only; `disconnected` is not necessarily final | `proto/v2/environment.rs:126` |
| `userVerification/cancel` | acknowledges the signal; native work may continue | `proto/v2/user_verification.rs:172` |
| deprecated | `personality`, `multiAgentMode` are ignored or fixed; `Model.additionalSpeedTiers` gives way to `serviceTiers`; `thread/compacted` gives way to the `contextCompaction` item | `proto/v2/thread.rs:65,2590`, `proto/v2/model.rs:163` |

## 8. Errors and retries

Three separate channels.

**a. JSON-RPC errors** `{id, error:{code, message, data?}}` (`srv/error_code.rs`), HIGH:

| Code | Meaning | Retry |
|---|---|---|
| `-32600` | nearly everything: not initialized, unknown method, bad params shape, gating, not found, precondition | no |
| `-32601` | method not supported here | no |
| `-32602` | invalid params (specific handlers) | no |
| `-32603` | internal | only for idempotent reads |
| `-32001` | inbound queue full | yes, backoff with jitter |

Useful `data.reason` / `data.type` values: `serverShuttingDown` (retry after reconnecting; `app-server/README.md:180-184`), `modelProviderNotConfigured`, `modelProviderPolicyConflict`, `readStateConflict`, `usageUnavailable`. HIGH. Branch on `code` and `data`; message text is the only discriminator in many cases, so keep the raw message.

**b. `error` notification** `{threadId, turnId, error: TurnError, willRetry}` (`proto/v2/notification.rs:62`), HIGH:

- `willRetry: true`: Codex is reconnecting. Informational; do nothing (`srv/bespoke_event_handling.rs:1076-1092`).
- `willRetry: false`: the turn is failing. It is followed by `turn/completed{status: failed, error}` (`:1714-1735,1602-1630`; [PROBE]). `thread/status/changed systemError` preceded it.

**c. `turn.error`** = `{message, codexErrorInfo?, additionalDetails?, misalignment?}` (`proto/v2/thread_data.rs:456`).

`codexErrorInfo` (`proto/v2/shared.rs:64-162`), HIGH: `contextWindowExceeded`, `sessionBudgetExceeded`, `usageLimitExceeded`, `apiKeySpendLimitExceeded`, `projectSpendLimitExceeded`, `organizationSpendLimitExceeded`, `gatewaySpendLimitExceeded`, `rateLimitExceeded`, `flexUnavailable`, `serverOverloaded`, `modelNotFound`, `policyCapacityUnavailable`, `inferenceHookDenied`, `cyberPolicy`, `bioPolicy`, `misalignmentPolicyViolation`, `tooManyDenials`, `internalServerError`, `unauthorized`, `badRequest`, `threadRollbackFailed`, `sandboxError`, `other`; object forms `httpConnectionFailed|responseStreamConnectionFailed|responseStreamDisconnected|responseTooManyFailedAttempts {httpStatusCode?}` and `activeTurnNotSteerable {turnKind}`. Unit variants are bare strings, data variants are single-key objects.

Observed mapping: HTTP 500 gave a retry as `responseStreamDisconnected`, then final `internalServerError`; a cut stream ended as `other`; `context_length_exceeded` gave `contextWindowExceeded`. HIGH.

**Retry policy for the SDK.** Codex already retries the model call: stream default 5, request default 4, cap 100 (`model-provider-info/src/lib.rs:76-84,559-570`), with WebSocket to HTTPS fallback (`core/src/responses_retry.rs:165-258`). HIGH. So the SDK retries only `-32001` (safe, never processed) and, after reconnecting, idempotent reads. It should not auto-resubmit a failed turn: the turn may already have run commands. `turn/start` idempotency through `clientUserMessageId` was not established (LOW).

## 9. Version skew

| Direction | What happens | Conf. |
|---|---|---|
| New client, old server: new method | `-32600 ... unknown variant`. Map this exact prefix to `Unsupported`. | HIGH |
| New client, old server: new field | silently ignored (finding 8). Gate on the version parsed from `userAgent` when it matters. Exceptions use `deny_unknown_fields`, for example `turn/settings/update` (`proto/v2/turn.rs:49`). | HIGH |
| New client, old server: new enum value in params | `-32600 unknown variant` ([PROBE] `sandbox: "bogus"`) | HIGH |
| Old client, new server: new notification method | a closed Rust enum fails to decode. Need `Unknown{method, params}`. | HIGH |
| Old client, new server: new `ThreadItem.type` | `ThreadItemPayload` has no catch-all (`proto/v2/item.rs:323`), so the whole notification, turn or `thread/read` response fails. Need an `Unknown(Value)` variant at every union. | HIGH |
| New status, delta or decision enums | same; most enums are closed. Only a few have `#[serde(other)]` (for example `SessionSource`, `thread_data.rs:42`). | HIGH |
| New `codexErrorInfo` | upstream already has a catch-all `Other` accepting any string or object (`shared.rs:131-162`). Copy that design, but keep the raw value. | HIGH |
| New server request method | an unanswered request stalls the turn. Reply with error `-32601`; the server treats it as a refusal. | MEDIUM |
| Missing fields from old servers | upstream marks many `#[serde(default)]` (for example `emittedAtMs`, `itemsView`, `collaborationMode`) | HIGH |

The Python SDK follows the tolerant rule: unknown method or a payload that fails validation becomes `UnknownNotification` (`sdk/python/src/openai_codex/client.py`, `_coerce_notification`, about line 808). HIGH.

## 10. Crate dependency versus generated types

**Recommendation: generate types from the exported schema; do not depend on `codex-app-server-protocol`.** (HIGH for the facts, MEDIUM for the judgement)

Cost of the crate:

| Fact | Evidence | Conf. |
|---|---|---|
| Direct deps include `codex-protocol`, `codex-rollout`, `codex-history`, `codex-shell-command`, `codex-secrets`, `rmcp`, `inventory`, `zstd`, `chrono`, `uuid`. | `app-server-protocol/Cargo.toml` | HIGH |
| `codex-rollout` pulls `codex-state` (sqlx/SQLite) and `codex-otel`. `codex-protocol` pulls `codex-http-client`, `gix-url`, `icu_*`, image utilities, `ts-rs`, `schemars`, `tokio`. | `rollout/Cargo.toml:23,25`; `protocol/Cargo.toml` | HIGH |
| Estimate from reading `Cargo.toml` files and `Cargo.lock`: transitive closure about **784 packages**, 39 of them Codex workspace crates, including `sqlx`, `reqwest` (two majors), `rustls`, `aws-lc-sys`, `openssl-sys`, `tonic`, OpenTelemetry, `tree-sitter`, about 40 `gix-*`. | Walk of workspace manifests plus `Cargo.lock` for macOS; counts unfeatured, so it is an upper bound. Not confirmed with `cargo tree` or a build. | MEDIUM |
| `rmcp` is a git dependency at a pinned revision, and the workspace relies on `[patch.crates-io]` forks, which Cargo does not apply for downstream users. | `Cargo.toml` `rmcp = { git ... }`, `[patch.crates-io]` at lines 705-715 | HIGH |
| Needs edition 2024; the repo pins toolchain 1.99.1. | `Cargo.toml:183-188`, `rust-toolchain.toml` | HIGH |
| The types are closed (section 9), which is wrong for an SDK that meets many server versions. | `proto/v2/item.rs:323` | HIGH |

Generation:

| Fact | Conf. |
|---|---|
| `codex app-server generate-json-schema [--experimental] --out DIR` and `generate-ts` work offline from the installed binary. The v2 bundle is 737 KB stable (750 definitions), 942 KB experimental. [PROBE] | HIGH |
| The JSON schema does **not** map method to response type (`ClientRequest.json` names params only; the TS `ClientRequest.ts` likewise). The generator needs its own method table. `proto/common.rs:551-1742` is the source: each entry has `params` and `response`. [PROBE] | HIGH |
| The official Python SDK does exactly this: `scripts/update_sdk_artifacts.py` generates `generated/v2_all.py` (15,673 lines) and a notification registry from the schema, after normalising it. | HIGH |
| `typify` 0.11.0 was spiked on the experimental v2 bundle. It stops with `InvalidFlatten` on `CodexErrorInfo` and on `ThreadItemsListCursor`. With those two replaced by a free-form schema it emits 39,718 lines that compile (needs the `json-serde` prerelease `0.0.1-alpha.3`). | HIGH |
| That output decodes `agentMessage`, `userMessage` and `contextCompaction` samples, and rejects an unknown item type: `ThreadItem` is an untagged enum with no catch-all. | HIGH |
| It also loses the "`null` clears it" meaning: `ThreadStartParams {"serviceTier": null}` re-serializes as `{}`. 20 types carry `deny_unknown_fields`. | HIGH |

So `typify` alone is not enough. Either preprocess the schema and post-process the output (two unions by hand, `Unknown` variants, double options, strip `deny_unknown_fields`), or write a small generator. MEDIUM.

Proposed shape: check the experimental schema and generated code into `codex-agent`, pin the Codex version, regenerate with a script, and have the generator add `Unknown` variants and omit `deny_unknown_fields`. Add `codex-app-server-protocol` as a dev-dependency only if round-trip conformance tests justify its weight.

## 11. Suggested SDK design consequences (MEDIUM)

1. One reader task, unbounded or large per-consumer queues, request timeouts, stderr drain.
2. Route by `threadId`, then `turnId`; buffer events that precede the response that reveals the id.
3. Turn handle holds both ids for reviews: the response id for events, the `turn/started` id for interrupt.
4. Turn state machine ends only on `turn/completed` (or transport loss), and closes every open item then.
5. Item text: deltas are provisional, `item/completed` is authoritative.
6. Approval handler is mandatory or defaults to **decline**. Dismiss on `serverRequest/resolved` and on turn end.
7. Every union has `Unknown(raw)`; expose a raw `request(method, Value)` escape hatch so new methods work before regeneration.
8. Check the server version from `userAgent` at connect and warn outside the generated range.
9. Treat `no active turn ...` from steer and interrupt as ordinary results, not failures.

## 12. Not verified

| Left | Why | Who |
|---|---|---|
| Real model and network behaviour (what a model actually emits, rate limits, account flows, realtime voice, remote control, plugin and marketplace downloads) | needs a live model, a real account or external services | maintainer |
| Handler behaviour of domains whose types alone were read (section 5) | types and doc comments are enough to generate the protocol layer; behaviour matters when a typed wrapper is designed | whoever adds that wrapper |
| `daemon bootstrap`, `update`, `enable-remote-control`, the updater loop | they download releases or register the machine for remote access | maintainer |
| Windows and Linux | macOS only here | SDK implementer, in CI |
| The dependency weight in section 10 | estimate from manifests; no `cargo tree` or build | SDK implementer, if the crate is reconsidered |

## Appendix A. Every method with its fields

Extracted mechanically from `proto/common.rs`, `proto/v1.rs` and `proto/v2/*.rs` at the tag above; the counts match section 5 (199 client requests with 86 experimental, 10 server requests, 90 notifications with 26 experimental). Confidence HIGH for names and locations. It is a reading aid, not a schema: generate code from the exported JSON schema.

- `*` marks an experimental method, field or variant. `?` marks `Option`; the difference between omitted and `null` is not shown.
- Types are Rust names. Field names are shown in camelCase; per-field and per-variant serde renames are not applied, and variant payloads are not expanded.


### Client requests (199)

- `initialize` in `{clientInfo: ClientInfo, capabilities: InitializeCapabilities?}` (v1.rs:29); out `{userAgent: String, codexHome: AbsPath, platformFamily: String, platformOs: String}` (v1.rs:78)
- `server/diagnostics`* in `{}` (v2/diagnostics.rs:9); out `{process: ServerDiagnosticsProcess, gauges: Vec<ServerDiagnosticsGauge>}` (v2/diagnostics.rs:14)
- `userVerification/status`* in `{}` (v2/user_verification.rs:95); out `{credentialId: String?, unavailableReason: UserVerificationUnavailableReason?, unavailableMessage: String?}` (v2/user_verification.rs:101)
- `userVerification/enroll`* in `{}` (v2/user_verification.rs:110); out `{credentialId: String, algorithm: String?, publicKey: String?}` (v2/user_verification.rs:118)
- `userVerification/delete`* in `{}` (v2/user_verification.rs:130); out `{}` (v2/user_verification.rs:135)
- `userVerification/verify`* in `{challenge: String, title: String, description: String}` (v2/user_verification.rs:141); out `{proof: UserVerificationProof, biometricType: UserVerificationBiometricType?}` (v2/user_verification.rs:153)
- `userVerification/cancel`* in `{requestId: RequestId}` (v2/user_verification.rs:172); out `{}` (v2/user_verification.rs:181)
- `thread/start` in `{useSearchMcp*: bool?, model: String?, modelProvider: String?, allowProviderModelFallback*: bool, serviceTier: String?, cwd: String?, runtimeWorkspaceRoots*: Vec<LegacyAppPathString>?, approvalPolicy*: AskForApproval?, approvalsReviewer: ApprovalsReviewer?, sandbox: SandboxMode?, permissions*: String?, config: HashMap<String, Json>?, serviceName: String?, baseInstructions: String?, developerInstructions: String?, personality: Personality?, multiAgentMode*: MultiAgentMode?, ephemeral: bool?, historyMode*: ThreadHistoryMode?, sessionStartSource: ThreadStartSource?, threadSource: ThreadSource?, projectId*: String?, daybreakEnabled*: bool?, daybreakProgramPropagationEnrolled*: bool?, environments*: Vec<TurnEnvironmentParams>?, isolatedDynamicTools*: bool, dynamicTools*: Vec<DynamicToolSpec>?, selectedCapabilityRoots*: Vec<SelectedCapabilityRoot>?, mockExperimentalField*: String?, experimentalRawEvents*: bool}` (v2/thread.rs:65); out `{isolatedDynamicTools*: bool, thread: Thread, model: String, modelProvider: String, serviceTier: String?, disabledPluginIds: Vec<String>, cwd: LegacyAppPathString, runtimeWorkspaceRoots*: Vec<LegacyAppPathString>, instructionSources: Vec<LegacyAppPathString>, approvalPolicy*: AskForApproval, approvalsReviewer: ApprovalsReviewer, sandbox: SandboxPolicy, activePermissionProfile*: ActivePermissionProfile?, reasoningEffort: ReasoningEffort?, multiAgentMode*: MultiAgentMode}` (v2/thread.rs:208)
- `thread/resume` in `{useSearchMcp*: bool?, threadId: String, history*: Vec<ResponseItem>?, path*: PathBuf?, model: String?, modelProvider: String?, serviceTier: String?, cwd: String?, runtimeWorkspaceRoots*: Vec<LegacyAppPathString>?, approvalPolicy*: AskForApproval?, approvalsReviewer: ApprovalsReviewer?, sandbox: SandboxMode?, permissions*: String?, config: HashMap<String, Value>?, baseInstructions: String?, developerInstructions: String?, personality: Personality?, excludeTurns: bool, initialTurnsPage*: ThreadResumeInitialTurnsPageParams?}` (v2/thread.rs:411); out `{thread: Thread, model: String, modelProvider: String, serviceTier: String?, disabledPluginIds: Vec<String>, cwd: LegacyAppPathString, runtimeWorkspaceRoots*: Vec<LegacyAppPathString>, instructionSources: Vec<LegacyAppPathString>, approvalPolicy*: AskForApproval, approvalsReviewer: ApprovalsReviewer, sandbox: SandboxPolicy, activePermissionProfile*: ActivePermissionProfile?, reasoningEffort: ReasoningEffort?, collaborationMode: CollaborationMode?, multiAgentMode*: MultiAgentMode, initialTurnsPage*: TurnsPage?, turnsBackwardsCursor: String?, itemsBackwardsCursor: String?, itemsRevision: String?}` (v2/thread.rs:502)
- `thread/fork` in `{useSearchMcp*: bool?, threadId: String, experimentalPredictionMode*: bool, experimentalDisablePredictionMcp*: bool, lastTurnId: String?, beforeTurnId*: String?, path*: PathBuf?, model: String?, modelProvider: String?, serviceTier: String?, cwd: String?, runtimeWorkspaceRoots*: Vec<LegacyAppPathString>?, approvalPolicy*: AskForApproval?, approvalsReviewer: ApprovalsReviewer?, sandbox: SandboxMode?, permissions*: String?, config: HashMap<String, Value>?, baseInstructions: String?, developerInstructions: String?, ephemeral: bool, attachToSource*: bool, threadSource: ThreadSource?, excludeTurns: bool, deferGoalContinuation*: bool}` (v2/thread.rs:620); out `{thread: Thread, model: String, modelProvider: String, serviceTier: String?, disabledPluginIds: Vec<String>, cwd: LegacyAppPathString, runtimeWorkspaceRoots*: Vec<LegacyAppPathString>, instructionSources: Vec<LegacyAppPathString>, approvalPolicy*: AskForApproval, approvalsReviewer: ApprovalsReviewer, sandbox: SandboxPolicy, activePermissionProfile*: ActivePermissionProfile?, reasoningEffort: ReasoningEffort?, multiAgentMode*: MultiAgentMode}` (v2/thread.rs:738)
- `thread/sample`* in `{threadId: String, expectedTurnId: String, allowInProgressTurn: bool, prompt: String, stream: bool, model: String?, effort: ReasoningEffort?, threadSource: ThreadSource?, turnTrigger: String?, responsesapiClientMetadata: HashMap<String, String>?, disableMcp: bool, interruptOnCancel: bool?}` (v2/thread_sample.rs:15); out `{sourceTurnId: String, responseId: String, text: String?, inputTokens: i64?, cachedInputTokens: i64?, outputTokens: i64?}` (v2/thread_sample.rs:51)
- `thread/sample/cancel`* in `{requestId: RequestId}` (v2/thread_sample.rs:74); out `{}` (v2/thread_sample.rs:81)
- `thread/archive` in `{threadId: String}` (v2/thread.rs:805); out `{}` (v2/thread.rs:812)
- `thread/delete` in `{threadId: String, savedSideChatIds*: Vec<String>?}` (v2/thread.rs:817); out `{}` (v2/thread.rs:828)
- `thread/unsubscribe` in `{threadId: String}` (v2/thread.rs:833); out `{status: ThreadUnsubscribeStatus}` (v2/thread.rs:840)
- `thread/increment_elicitation`* in `{threadId: String}` (v2/thread.rs:857); out `{count: i64, paused: bool}` (v2/thread.rs:866)
- `thread/decrement_elicitation`* in `{threadId: String}` (v2/thread.rs:877); out `{count: i64, paused: bool}` (v2/thread.rs:886)
- `thread/name/set` in `{threadId: String, name: String}` (v2/thread.rs:896); out `{}` (v2/thread.rs:911)
- `thread/prediction/request`* in `{threadId: String, sourceTurnId: String}` (v2/thread_prediction.rs:11); out `{}` (v2/thread_prediction.rs:18)
- `thread/goal/set` in `{threadId: String, origin: ThreadGoalMutationOrigin?, objective: String?, status: ThreadGoalStatus?, tokenBudget: i64?}` (v2/thread.rs:971); out `{goal: ThreadGoal}` (v2/thread.rs:993)
- `thread/goal/get` in `{threadId: String}` (v2/thread.rs:1000); out `{goal: ThreadGoal?}` (v2/thread.rs:1007)
- `thread/goal/clear` in `{threadId: String, origin: ThreadGoalMutationOrigin?}` (v2/thread.rs:1014); out `{cleared: bool}` (v2/thread.rs:1024)
- `thread/queue/add`* in `{threadId: String, input: Vec<UserInput>, clientUserMessageId: String, responsesapiClientMetadata: HashMap<String, String>?}` (v2/thread.rs:1042); out `{queuedSubmission: QueuedSubmission}` (v2/thread.rs:1054)
- `thread/queue/list`* in `{threadId: String, cursor: String?, limit: u32?}` (v2/thread.rs:1061); out `{data: Vec<QueuedSubmission>, nextCursor: String?}` (v2/thread.rs:1074)
- `thread/queue/update`* in `{threadId: String, queuedSubmissionId: String, input: Vec<UserInput>, responsesapiClientMetadata: HashMap<String, String>?}` (v2/thread.rs:1083); out `{queuedSubmission: QueuedSubmission}` (v2/thread.rs:1095)
- `thread/queue/delete`* in `{threadId: String, queuedSubmissionId: String}` (v2/thread.rs:1102); out `{deleted: bool}` (v2/thread.rs:1110)
- `thread/queue/reorder`* in `{threadId: String, queuedSubmissionIds: Vec<String>}` (v2/thread.rs:1117); out `{}` (v2/thread.rs:1125)
- `thread/queue/start`* in `{threadId: String, queuedSubmissionId: String?}` (v2/thread.rs:1130); out `{turn: Turn}` (v2/thread.rs:1139)
- `thread/metadata/update` in `{threadId: String, projectId*: String?, gitInfo: ThreadMetadataGitInfoUpdateParams?, daybreakEnabled*: bool?}` (v2/thread.rs:1146); out `{thread: Thread}` (v2/thread.rs:1205)
- `thread/attachment/add` in `{threadId: String, attachmentType: String, identityKey: String, payload: Json}` (v2/thread_attachment.rs:26); out `{outcome: ThreadAttachmentAddOutcome, attachment: ThreadAttachment}` (v2/thread_attachment.rs:46)
- `thread/attachment/list` in `{threadId: String, cursor: String?, limit: u32?}` (v2/thread_attachment.rs:55); out `{data: Vec<ThreadAttachment>, nextCursor: String?}` (v2/thread_attachment.rs:67)
- `thread/attachmentOwner/list` in `{attachmentType: String, identityKey: String, archived: bool?, cursor: String?, limit: u32?}` (v2/thread_attachment.rs:113); out `{data: Vec<ThreadAttachmentOwner>, nextCursor: String?}` (v2/thread_attachment.rs:139)
- `thread/attachment/remove` in `{threadId: String, attachmentType: String, identityKey: String}` (v2/thread_attachment.rs:76); out `{}` (v2/thread_attachment.rs:86)
- `thread/section/move` in `{threadId: String, sectionId: String?, beforeThreadId: String?}` (v2/thread.rs:1213); out `{}` (v2/thread.rs:1232)
- `thread/environment/attach`* in `{threadId: String, turnId: String, environmentId: String, cwd: LegacyAppPathString}` (v2/thread.rs:339); out `{}` (v2/thread.rs:349)
- `thread/settings/update`* in `{threadId: String, disabledPluginIds: Vec<String>?, cwd: PathBuf?, environments*: Vec<TurnEnvironmentParams>?, approvalPolicy*: AskForApproval?, approvalsReviewer: ApprovalsReviewer?, sandboxPolicy: SandboxPolicy?, permissions*: String?, model: String?, serviceTier: String?, effort: ReasoningEffort?, summary: ReasoningSummary?, collaborationMode*: CollaborationMode?, multiAgentMode*: MultiAgentMode?, personality: Personality?}` (v2/thread.rs:264); out `{}` (v2/thread.rs:333)
- `thread/memoryMode/set`* in `{threadId: String, mode: ThreadMemoryMode}` (v2/thread.rs:1275); out `{}` (v2/thread.rs:1283)
- `thread/memory/read`* in `{threadId: String}` (v2/memory.rs:11); out `{summary: String?}` (v2/memory.rs:19)
- `memory/status`* in `{minConsolidatedThreads: u32?}` (v2/memory.rs:28); out `{v2ConsolidatedThreads: u32, v2Ready: bool}` (v2/memory.rs:37)
- `memory/reset`* in `()?`; out `{}` (v2/thread.rs:1288)
- `rollout/compress`* in `()?`; out `{}` (v2/rollout.rs:13)
- `thread/unarchive` in `{threadId: String}` (v2/thread.rs:904); out `{thread: Thread}` (v2/thread.rs:1293)
- `thread/compact/start` in `{threadId: String}` (v2/thread.rs:1300); out `{}` (v2/thread.rs:1307)
- `thread/shellCommand` in `{threadId: String, command: String, timeoutMs: i64?}` (v2/thread.rs:1312); out `{}` (v2/thread.rs:1330)
- `thread/approveGuardianDeniedAction` in `{threadId: String, event: Json}` (v2/thread.rs:1335); out `{}` (v2/thread.rs:1344)
- `thread/backgroundTerminals/clean`* in `{threadId: String}` (v2/thread.rs:1349); out `{}` (v2/thread.rs:1356)
- `thread/backgroundTerminals/list`* in `{threadId: String, cursor: String?, limit: u32?}` (v2/thread.rs:1361); out `{data: Vec<ThreadBackgroundTerminal>, nextCursor: String?}` (v2/thread.rs:1387)
- `thread/backgroundTerminals/terminate`* in `{threadId: String, processId: String}` (v2/thread.rs:1397); out `{terminated: bool}` (v2/thread.rs:1405)
- `thread/revert` in `{threadId: String, beforeTurnId: String}` (v2/thread.rs:1415); out `{thread: Thread, turnsBackwardsCursor: String?, itemsBackwardsCursor: String?}` (v2/thread.rs:1424)
- `thread/list` in `{includeAttachedThreads*: bool, currentAccountOnly: bool, cursor: String?, limit: u32?, includedThreadIds: Vec<String>?, excludedThreadIds: Vec<String>?, sortKey: ThreadSortKey?, sortDirection: SortDirection?, modelProviders: Vec<String>?, sourceKinds: Vec<ThreadSourceKind>?, originators: Vec<String>?, archived: bool?, sectionId: String?, projectId*: String?, cwd: ThreadListCwdFilter?, useStateDbOnly: bool, searchTerm: String?, parentThreadId*: String?, ancestorThreadId*: String?, attachedToThreadId*: String?}` (v2/thread.rs:1530); out `{data: Vec<Thread>, readStates*: HashMap<String, ThreadReadState>?, nextCursor: String?, backwardsCursor: String?}` (v2/thread.rs:1716)
- `project/list`* in `{cursor: String?, limit: u32?, sortKey: ProjectSortKey?, sortDirection: SortDirection?}` (v2/project.rs:47); out `{data: Vec<Project>, nextCursor: String?}` (v2/project.rs:64)
- `project/read`* in `{projectId: String}` (v2/project.rs:72); out `{project: Project}` (v2/project.rs:79)
- `project/create`* in `{name: String, roots: Vec<ProjectRoot>, metadata: BTreeMap<String, String>?, idempotencyKey: String}` (v2/project.rs:86); out `{project: Project}` (v2/project.rs:97)
- `project/import`* in `{name: String, roots: Vec<ProjectRoot>, metadata: BTreeMap<String, String>?, threads: Vec<String>?, idempotencyKey: String}` (v2/project.rs:104); out `{project: Project}` (v2/project.rs:117)
- `project/update`* in `{projectId: String, name: String?, roots: Vec<ProjectRoot>?, metadata: BTreeMap<String, String>?}` (v2/project.rs:124); out `{project: Project}` (v2/project.rs:137)
- `project/move`* in `{projectId: String, beforeProjectId: String?}` (v2/project.rs:144); out `{}` (v2/project.rs:154)
- `project/delete`* in `{projectId: String}` (v2/project.rs:159); out `{}` (v2/project.rs:166)
- `threadSection/list` in `{cursor: String?, limit: u32?}` (v2/thread.rs:1444); out `{data: Vec<ThreadSection>, nextCursor: String?}` (v2/thread.rs:1457)
- `threadSection/create` in `{name: String, appearance: ThreadSectionAppearance?}` (v2/thread.rs:1467); out `{section: ThreadSection}` (v2/thread.rs:1479)
- `threadSection/update` in `{sectionId: String, name: String, appearance: ThreadSectionAppearance?}` (v2/thread.rs:1487); out `{section: ThreadSection}` (v2/thread.rs:1508)
- `threadSection/delete` in `{sectionId: String}` (v2/thread.rs:1516); out `{}` (v2/thread.rs:1525)
- `thread/search`* in `{includeAttachedThreads: bool, currentAccountOnly: bool, cursor: String?, limit: u32?, sortKey: ThreadSearchSortKey?, sortDirection: SortDirection?, sourceKinds: Vec<ThreadSourceKind>?, archived: bool?, searchTerm: String}` (v2/thread.rs:1629); out `{data: Vec<ThreadSearchResult>, nextCursor: String?, backwardsCursor: String?}` (v2/thread.rs:1743)
- `thread/search/stream`* in `{includeAttachedThreads: bool, currentAccountOnly: bool, cursor: String?, limit: u32?, sortKey: ThreadSearchSortKey?, sortDirection: SortDirection?, sourceKinds: Vec<ThreadSourceKind>?, archived: bool?, searchTerm: String}` (v2/thread.rs:1629); out `{data: Vec<ThreadSearchResult>, nextCursor: String?, backwardsCursor: String?}` (v2/thread.rs:1743)
- `thread/search/cancel`* in `{requestId: RequestId}` (v2/thread.rs:1777); out `{}` (v2/thread.rs:1784)
- `thread/search/stream/cancel`* in `{requestId: RequestId}` (v2/thread.rs:1777); out `{}` (v2/thread.rs:1784)
- `thread/searchOccurrences`* in `{threadId: String, searchTerm: String, cursor: String?, limit: u32?}` (v2/thread.rs:1790); out `{data: Vec<ThreadSearchOccurrence>, nextCursor: String?}` (v2/thread.rs:1831)
- `thread/loaded/list` in `{cursor: String?, limit: u32?}` (v2/thread.rs:1841); out `{data: Vec<String>, nextCursor: String?}` (v2/thread.rs:1853)
- `thread/read` in `{threadId: String, includeTurns: bool}` (v2/thread.rs:1887); out `{thread: Thread, readState*: ThreadReadState?}` (v2/thread.rs:1900)
- `thread/readState/update`* in `{threadId: String, operation: ThreadReadStateOperation, expectedRevision: String}` (v2/thread.rs:2497); out `{readState: ThreadReadState}` (v2/thread.rs:2507)
- `thread/turns/list` in `{threadId: String, deferImages*: bool, cursor: String?, limit: u32?, sortDirection: SortDirection?, itemsView: TurnItemsView?}` (v2/thread.rs:2024); out `{data: Rows, itemsRevision: String?, nextCursor: String?, backwardsCursor: String?}` (v2/thread.rs:2073)
- `thread/metadata/list`* in `{threadId: String, turnId: String?, cursor: String?, limit: u32?}` (v2/turn_metadata.rs:426); out `{data: Vec<ThreadMetadataEntry>, nextCursor: String?, unavailableTurnIds: Vec<String>}` (v2/turn_metadata.rs:465)
- `thread/items/list` in `{threadId: String, deferImages*: bool, turnId: String?, cursor: ThreadItemsListCursor?, limit: u32?, sortDirection: SortDirection?, deferOutput*: ThreadItemOutputDeferral?}` (v2/thread.rs:2103); out `{data: Rows, nextCursor: String?, backwardsCursor: String?}` (v2/thread.rs:2218)
- `thread/items/read`* in `{threadId: String, turnId: String, itemIds: Vec<String>, deferImages: bool, deferOutput: ThreadItemOutputDeferral?}` (v2/thread.rs:2232); out `{data: Rows}` (v2/thread.rs:2250)
- `thread/images/read`* in `{threadId: String, turnId: String, itemId: String, index: u32, sourceKey: String?}` (v2/thread.rs:2257); out `{Input | Generated}` (v2/thread.rs:2273)
- `thread/guardianReview`* in `{threadId: String, toolCall: Box<ResponseItem>, rootEvidence: GuardianRootEvidence?}` (v2/thread.rs:1917); out `{usedRootEvidence: bool, callId: String, assessment: ThreadGuardianAssessment}` (v2/thread.rs:1961)
- `thread/inject_items` in `{threadId: String, items: Vec<Json>}` (v2/thread.rs:1982); out `{}` (v2/thread.rs:1991)
- `thread/prepareApprovedPlan`* in `{threadId: String, markdown: String, attachmentPath: String?}` (v2/thread.rs:1997); out `{prompt: String}` (v2/thread.rs:2016)
- `skills/list` in `{cwds: Vec<PathBuf>, forceReload: bool}` (v2/plugin.rs:21); out `{data: Vec<SkillsListEntry>}` (v2/plugin.rs:34)
- `skills/extraRoots/set` in `{extraRoots: Vec<AbsPath>}` (v2/plugin.rs:41); out `{}` (v2/plugin.rs:48)
- `hooks/list` in `{cwds: Vec<PathBuf>, threadId: String?}` (v2/plugin.rs:53); out `{data: Vec<HooksListEntry>}` (v2/plugin.rs:65)
- `marketplace/add` in `{source: String, refName: String?, sparsePaths: Vec<String>?}` (v2/plugin.rs:72); out `{marketplaceName: String, installedRoot: AbsPath, alreadyAdded: bool}` (v2/plugin.rs:83)
- `marketplace/remove` in `{marketplaceName: String}` (v2/plugin.rs:92); out `{marketplaceName: String, installedRoot: AbsPath?}` (v2/plugin.rs:99)
- `marketplace/upgrade` in `{marketplaceName: String?}` (v2/plugin.rs:107); out `{selectedMarketplaces: Vec<String>, upgradedRoots: Vec<AbsPath>, errors: Vec<MarketplaceUpgradeErrorInfo>}` (v2/plugin.rs:115)
- `plugin/list` in `{cwds: Vec<AbsPath>?, marketplaceKinds: Vec<PluginListMarketplaceKind>?, forceRefetch: bool}` (v2/plugin.rs:132); out `{marketplaces: Vec<PluginMarketplaceEntry>, marketplaceLoadErrors: Vec<MarketplaceLoadErrorInfo>, featuredPluginIds: Vec<String>}` (v2/plugin.rs:182)
- `plugin/search`* in `{searchTerm: String, scope: PluginSearchScope?, cwds: Vec<AbsPath>?, cursor: String?, limit: u32?}` (v2/plugin_search.rs:11); out `{data: Vec<PluginSearchResult>, nextCursor: String?}` (v2/plugin_search.rs:44)
- `plugin/installed` in `{cwds: Vec<AbsPath>?, installSuggestionPluginNames: Vec<String>?}` (v2/plugin.rs:149); out `{marketplaces: Vec<PluginMarketplaceEntry>, marketplaceLoadErrors: Vec<MarketplaceLoadErrorInfo>}` (v2/plugin.rs:193)
- `plugin/reconcile` in `{reason: String?}` (v2/plugin.rs:202); out `{changedPlugins: Vec<PluginReconcileChangedPlugin>, failedRemotePluginIds: Vec<String>, failedMaterializationRemotePluginIds: Vec<String>}` (v2/plugin.rs:214)
- `plugin/read` in `{marketplacePath: AbsPath?, remoteMarketplaceName: String?, pluginName: String}` (v2/plugin.rs:254); out `{plugin: PluginDetail}` (v2/plugin.rs:265)
- `plugin/skill/read` in `{remoteMarketplaceName: String, remotePluginId: String, skillName: String}` (v2/plugin.rs:272); out `{contents: String?}` (v2/plugin.rs:281)
- `plugin/share/save` in `{pluginPath: AbsPath, remotePluginId: String?, discoverability: PluginShareDiscoverability?, shareTargets: Vec<PluginShareTarget>?}` (v2/plugin.rs:288); out `{remotePluginId: String, shareUrl: String, canPublishToWorkspace: bool?}` (v2/plugin.rs:301)
- `plugin/share/updateTargets` in `{remotePluginId: String, discoverability: PluginShareUpdateDiscoverability, shareTargets: Vec<PluginShareTarget>}` (v2/plugin.rs:311); out `{principals: Vec<PluginSharePrincipal>, discoverability: PluginShareDiscoverability}` (v2/plugin.rs:320)
- `plugin/share/list` in `{}` (v2/plugin.rs:328); out `{data: Vec<PluginShareListItem>}` (v2/plugin.rs:333)
- `plugin/share/checkout` in `{remotePluginId: String}` (v2/plugin.rs:340); out `{remotePluginId: String, pluginId: String, pluginName: String, pluginPath: AbsPath, marketplaceName: String, marketplacePath: AbsPath, remoteVersion: String?}` (v2/plugin.rs:347)
- `plugin/share/delete` in `{remotePluginId: String}` (v2/plugin.rs:360); out `{}` (v2/plugin.rs:367)
- `app/read` in `{appIds: Vec<String>, threadId: String?, includeTools: bool}` (v2/apps.rs:176); out `{apps: Vec<ConnectorMetadata>, missingAppIds: Vec<String>}` (v2/apps.rs:224)
- `app/list` in `{cursor: String?, limit: u32?, threadId: String?, forceRefetch: bool}` (v2/apps.rs:12); out `{data: Vec<AppInfo>, nextCursor: String?}` (v2/apps.rs:258)
- `app/installed` in `{threadId: String?, forceRefresh: bool}` (v2/apps.rs:31); out `{apps: Vec<InstalledApp>}` (v2/apps.rs:62)
- `fs/readFile` in `{path: AbsPath}` (v2/fs.rs:15); out `{dataBase64: String}` (v2/fs.rs:24)
- `fs/writeFile` in `{path: AbsPath, dataBase64: String}` (v2/fs.rs:53); out `{}` (v2/fs.rs:64)
- `fs/createDirectory` in `{path: AbsPath, recursive: bool?}` (v2/fs.rs:70); out `{}` (v2/fs.rs:82)
- `fs/createUniqueDirectory`* in `{path: std::path::PathBuf, resolveSymlinksThrough: std::path::PathBuf?, subdirectories: Vec<String>?}` (v2/fs.rs:88); out `{path: AbsPath, subdirectoriesCreated: bool}` (v2/fs.rs:105)
- `fs/getMetadata` in `{path: AbsPath}` (v2/fs.rs:117); out `{isDirectory: bool, isFile: bool, isSymlink: bool, createdAtMs: i64, modifiedAtMs: i64, sizeBytes: u64?}` (v2/fs.rs:126)
- `fs/readDirectory` in `{path: AbsPath}` (v2/fs.rs:148); out `{entries: Vec<FsReadDirectoryEntry>}` (v2/fs.rs:170)
- `fs/remove` in `{path: AbsPath, recursive: bool?, force: bool?}` (v2/fs.rs:179); out `{}` (v2/fs.rs:194)
- `fs/copy` in `{sourcePath: AbsPath, destinationPath: AbsPath, recursive: bool}` (v2/fs.rs:200); out `{}` (v2/fs.rs:214)
- `fs/watch` in `{watchId: String, path: AbsPath}` (v2/fs.rs:220); out `{path: AbsPath}` (v2/fs.rs:231)
- `fs/unwatch` in `{watchId: String}` (v2/fs.rs:240); out `{}` (v2/fs.rs:249)
- `skills/config/write` in `{path: AbsPath?, name: String?, enabled: bool}` (v2/plugin.rs:939); out `{effectiveEnabled: bool}` (v2/plugin.rs:952)
- `plugin/install` in `{marketplacePath: AbsPath?, remoteMarketplaceName: String?, installAttemptId: String?, pluginName: String}` (v2/plugin.rs:959); out `{authPolicy: PluginAuthPolicy, appsNeedingAuth: Vec<AppSummary>}` (v2/plugin.rs:973)
- `plugin/uninstall` in `{pluginId: String}` (v2/plugin.rs:981); out `{}` (v2/plugin.rs:988)
- `turn/start` in `{threadId: String, disabledPluginIds: Vec<String>?, clientUserMessageId: String?, input: Vec<UserInput>, turnTrigger: String?, parentTurnId: String?, rootTurnId: String?, toolOutput: Box<TurnToolOutput>?, responsesapiClientMetadata*: HashMap<String, String>?, responsesapiClientMetadataPatch*: HashMap<String, String>?, additionalContext*: HashMap<String, AdditionalContextEntry>?, environments*: Vec<TurnEnvironmentParams>?, cwd: PathBuf?, runtimeWorkspaceRoots*: Vec<AbsPath>?, approvalPolicy*: AskForApproval?, approvalsReviewer: ApprovalsReviewer?, sandboxPolicy: SandboxPolicy?, permissions*: String?, model: String?, serviceTier: String?, serviceTierForTurn: String?, effort: ReasoningEffort?, summary: ReasoningSummary?, personality: Personality?, outputSchema: Json?, collaborationMode*: CollaborationMode?, multiAgentMode*: MultiAgentMode?, cyberAccessProgram*: CyberAccessProgram?}` (v2/turn.rs:181); out `{turn: Turn}` (v2/turn.rs:324)
- `turn/settings/update`* in `{threadId: String, turnId: String, approvalsReviewer: ApprovalsReviewer?, environments*: Vec<TurnEnvironmentParams>?, model: String?, effort: ReasoningEffort?, summary: ReasoningSummary?, serviceTier: String?}` (v2/turn.rs:51); out `{status: TurnSettingsUpdateStatus}` (v2/turn.rs:86)
- `turn/steer` in `{threadId: String, clientUserMessageId: String?, input: Vec<UserInput>, responsesapiClientMetadata*: HashMap<String, String>?, responsesapiClientMetadataPatch*: HashMap<String, String>?, additionalContext*: HashMap<String, AdditionalContextEntry>?, expectedTurnId: String}` (v2/turn.rs:333); out `{turnId: String}` (v2/turn.rs:369)
- `turn/interrupt` in `{threadId: String, turnId: String}` (v2/turn.rs:376); out `{}` (v2/turn.rs:384)
- `thread/realtime/start`* in `{threadId: String, clientManagedHandoffs: bool?, delegationAckFiller: bool?, flushTranscriptTailOnSessionEnd: bool?, codexResponsesAsItems: bool?, codexResponseItemPrefix: String?, codexResponseHandoffMode: CodexResponseHandoffMode?, backendReasoningStatus: bool, codexResponseHandoffChannelPrefixes: BTreeMap<String, Vec<String>>?, model: String?, outputModality: RealtimeOutputModality, includeStartupContext: bool?, initialItems: Vec<ThreadRealtimeInitialItem>?, realtimeStartInstructions: String?, realtimeEndInstructions: String?, prompt: String?, realtimeSessionId: String?, voiceSessionId: String?, transport: ThreadRealtimeStartTransport?, version: RealtimeConversationVersion?}` (v2/realtime.rs:317); out `{}` (v2/realtime.rs:422)
- `thread/realtime/appendAudio`* in `{threadId: String, audio: ThreadRealtimeAudioChunk}` (v2/realtime.rs:428); out `{}` (v2/realtime.rs:437)
- `thread/realtime/appendText`* in `{threadId: String, text: String, role: ConversationTextRole}` (v2/realtime.rs:443); out `{}` (v2/realtime.rs:454)
- `thread/realtime/appendSpeech`* in `{threadId: String, text: String}` (v2/realtime.rs:460); out `{}` (v2/realtime.rs:469)
- `thread/realtime/stop`* in `{threadId: String}` (v2/realtime.rs:475); out `{}` (v2/realtime.rs:483)
- `thread/timeline/list`* in `{threadId: String, cursor: String?, limit: u32?}` (v2/thread.rs:2284); out `{data: Vec<ThreadTimelineEntry>, nextCursor: String?, activeRealtimeSessionAtPageStart: String?}` (v2/thread.rs:2343)
- `thread/realtime/list`* in `{threadId: String, sessionId: String?, fromObservedAtMs: i64?, toObservedAtMs: i64?, order: ThreadRealtimeOrder?, afterPosition: u64?, eventId: String?, cursor: String?, limit: u32?, snapshotEnd: u64?, requiredThroughPosition: u64?}` (v2/realtime_history.rs:12); out `{data: Vec<ThreadRealtimeEntry>, nextCursor: String?, snapshotEnd: u64, projectedThroughItemIndex: u64, coverage: ThreadRealtimeCoverage}` (v2/realtime_history.rs:75)
- `thread/realtime/listVoices`* in `{}` (v2/realtime.rs:489); out `{voices: RealtimeVoicesList}` (v2/realtime.rs:495)
- `review/start` in `{threadId: String, target: ReviewTarget, delivery: ReviewDelivery?}` (v2/review.rs:17); out `{turn: Turn, reviewThreadId: String}` (v2/review.rs:31)
- `model/list` in `{modelProvider: String?, cursor: String?, limit: u32?, includeHidden: bool?}` (v2/model.rs:77); out `{data: Vec<Model>, nextCursor: String?}` (v2/model.rs:222)
- `account/gatewayOAuth/read` in `NullableGatewayOAuthReadParams`; out `{providerId: String, providerName: String, required: bool, supportsDeviceAuth: bool, status: GatewayOAuthStatus?, error: String?}` (v2/account.rs:804)
- `account/gatewayOAuth/login` in `NullableGatewayOAuthLoginParams`; out `{prompt: GatewayOAuthPrompt?}` (v2/account.rs:821)
- `account/gatewayOAuth/cancel` in `()?`; out `{}` (v2/account.rs:845)
- `modelProvider/list` in `{}` (v2/model_provider.rs:11); out `{data: Vec<ModelProviderSummary>, defaultProviderId: String, canChangeDefault: bool}` (v2/model_provider.rs:16)
- `modelProvider/config/write` in `{settings: ProviderSettingsPatch}` (v2/model_provider.rs:241); out `{provider: ModelProviderSummary}` (v2/model_provider.rs:248)
- `modelProvider/default/set` in `{providerId: String}` (v2/model_provider.rs:255); out `{status: WriteStatus, version: String, filePath: AbsPath, overriddenMetadata: OverriddenMetadata?}` (v2/config.rs:368)
- `modelProvider/capabilities/read` in `{}` (v2/model.rs:64); out `{imageGeneration: bool, webSearch: bool}` (v2/model.rs:69)
- `experimentalFeature/list` in `{cursor: String?, limit: u32?, threadId: String?}` (v2/experimental_feature.rs:10); out `{data: Vec<ExperimentalFeature>, nextCursor: String?}` (v2/experimental_feature.rs:66)
- `permissionProfile/list` in `{cursor: String?, limit: u32?, cwd: String?}` (v2/permissions.rs:405); out `{data: Vec<PermissionProfileSummary>, nextCursor: String?}` (v2/permissions.rs:432)
- `experimentalFeature/enablement/set` in `{enablement: BTreeMap<String, bool>}` (v2/experimental_feature.rs:76); out `{enablement: BTreeMap<String, bool>}` (v2/experimental_feature.rs:87)
- `remoteControl/enable`* in `NullableRemoteControlEnableParams`; out `{status: RemoteControlConnectionStatus, serverName: String, installationId: String, environmentId: String?}` (v2/remote_control.rs:40)
- `remoteControl/disable`* in `NullableRemoteControlDisableParams`; out `{status: RemoteControlConnectionStatus, serverName: String, installationId: String, environmentId: String?}` (v2/remote_control.rs:50)
- `remoteControl/status/read`* in `()?`; out `{status: RemoteControlConnectionStatus, serverName: String, installationId: String, environmentId: String?}` (v2/remote_control.rs:60)
- `remoteControl/pairing/start`* in `{manualCode: bool}` (v2/remote_control.rs:70); out `{pairingCode: String, manualPairingCode: String?, environmentId: String, expiresAt: i64}` (v2/remote_control.rs:78)
- `remoteControl/pairing/status`* in `{pairingCode: String?, manualPairingCode: String?}` (v2/remote_control.rs:88); out `{claimed: bool}` (v2/remote_control.rs:98)
- `remoteControl/client/list`* in `{environmentId: String, cursor: String?, limit: u32?, order: RemoteControlClientsListOrder?}` (v2/remote_control.rs:105); out `{data: Vec<RemoteControlClient>, nextCursor: String?}` (v2/remote_control.rs:126)
- `remoteControl/client/revoke`* in `{environmentId: String, clientId: String}` (v2/remote_control.rs:148); out `{}` (v2/remote_control.rs:156)
- `collaborationMode/list`* in `{}` (v2/collaboration_mode.rs:13); out `{data: Vec<CollaborationModeMask>}` (v2/collaboration_mode.rs:43)
- `mock/experimentalMethod`* in `{value: String?}` (v2/thread.rs:191); out `{echoed: String?}` (v2/thread.rs:200)
- `environment/add`* in `{environmentId: String, execServerUrl: String, authBearerToken: RedactedString?, websocketRequestId: String?, connectTimeoutMs: u64?, skills: EnvironmentSkillsParams?}` (v2/environment.rs:38); out `{}` (v2/environment.rs:62)
- `environment/info`* in `{environmentId: String}` (v2/environment.rs:84); out `{shell: EnvironmentShellInfo, cwd: PathUri?}` (v2/environment.rs:91)
- `environment/status`* in `{environmentId: String}` (v2/environment.rs:101); out `{status: EnvironmentStatusKind, error: String?}` (v2/environment.rs:110)
- `mcpServer/oauth/login` in `{name: String, environmentId: String?, threadId: String?, clientRegistration: McpServerOauthClientRegistration?, scopes: Vec<String>?, timeoutSecs: i64?}` (v2/mcp.rs:323); out `{authorizationUrl: String, loginId: String?}` (v2/mcp.rs:354)
- `config/mcpServer/reload` in `()?`; out `{}` (v2/mcp.rs:318)
- `mcpServerStatus/list` in `{cursor: String?, limit: u32?, detail: McpServerStatusDetail?, threadId: String?, serverName: String?, connectorId: String?, environmentId: String?}` (v2/mcp.rs:51); out `{data: Vec<McpServerStatus>, nextCursor: String?}` (v2/mcp.rs:121)
- `mcpServer/resource/read` in `{meta: Map<String, Json>?, threadId: String?, originCallId: String?, server: String, environmentId: String?, uri: String, connectorId: String?, target: McpResourceReadTarget?}` (v2/mcp.rs:131); out `{contents: Vec<McpResourceContent>, originCallId: String?}` (v2/mcp.rs:171)
- `mcpServer/event/stream/start`* in `{threadId: String, server: String, subscriptionId: String, name: String, arguments: Json, meta: Json?}` (v2/mcp.rs:180); out `{}` (v2/mcp.rs:194)
- `mcpServer/event/stream/stop`* in `{subscriptionId: String}` (v2/mcp.rs:199); out `{}` (v2/mcp.rs:206)
- `mcpServer/tool/call` in `{threadId: String, server: String, environmentId: String?, tool: String, arguments: Json?, meta: Json?}` (v2/mcp.rs:227); out `{content: Vec<Json>, structuredContent: Json?, isError: bool?, meta: Json?}` (v2/mcp.rs:245)
- `windowsSandbox/setupStart` in `{mode: WindowsSandboxSetupMode, cwd: AbsPath?}` (v2/windows_sandbox.rs:45); out `{started: bool}` (v2/windows_sandbox.rs:54)
- `windowsSandbox/readiness` in `()?`; out `{status: WindowsSandboxReadiness}` (v2/windows_sandbox.rs:61)
- `account/login/start` in `{ApiKey | Chatgpt | ChatgptDeviceCode | ChatgptAuthTokens* | AmazonBedrock* | AmazonBedrockAccessKeys*}` (v2/account.rs:78); out `{ApiKey | Chatgpt | ChatgptDeviceCode | ChatgptAuthTokens | AmazonBedrock}` (v2/account.rs:159)
- `account/bedrock/discover`* in `{}` (v2/bedrock.rs:10); out `{profiles: Vec<BedrockAwsProfile>, environmentCredentials: Vec<BedrockEnvironmentCredential>}` (v2/bedrock.rs:15)
- `account/bedrock/setup`* in `{Profile | Environment}` (v2/bedrock.rs:51); out `{}` (v2/bedrock.rs:74)
- `account/gcp/setup`* in `{projectId: String, location: String?, credentialFile: String?}` (v2/gcp.rs:11); out `{}` (v2/gcp.rs:27)
- `account/bedrock/checkGovCloudRequirements`* in `{}` (v2/bedrock.rs:79); out `{isGovCloud: bool, shouldWarn: bool}` (v2/bedrock.rs:85)
- `account/login/cancel` in `{loginId: String}` (v2/account.rs:194); out `{status: CancelLoginAccountStatus}` (v2/account.rs:210)
- `accountSession/add`* in `{switchToAddedAccount: bool}` (v2/account.rs:217); out `{loginId: String, authUrl: String}` (v2/account.rs:226)
- `accountSession/list`* in `{refreshWorkspaceMetadata: bool}` (v2/account.rs:234); out `{supportsChatgptAccountSwitching: bool, activeSessionId: String?, sessions: Vec<AccountSession>}` (v2/account.rs:275)
- `accountSession/switch`* in `{sessionId: String, accountId: String, allowBrowserLogin: bool}` (v2/account.rs:249); out `{Switched | BrowserLogin}` (v2/account.rs:263)
- `account/logout` in `()?`; out `{}` (v2/account.rs:324)
- `account/securitySetup/read` in `()?`; out `{notice: AccountSecuritySetupNotice?}` (v2/account.rs:1040)
- `account/rateLimits/read` in `NullableGetAccountRateLimitsParams`; out `{ordinaryUsageAllowed: bool?, rateLimits: RateLimitSnapshot, rateLimitsByLimitId: HashMap<String, RateLimitSnapshot>?, rateLimitResetCredits: RateLimitResetCreditsSummary?, accountId: String?, rateLimitUpsell: Value?}` (v2/account.rs:392)
- `account/rateLimitResetCredit/consume` in `{idempotencyKey: String, creditId: String?}` (v2/account.rs:464); out `{outcome: ConsumeAccountRateLimitResetCreditOutcome}` (v2/account.rs:477)
- `account/usage/read` in `NullableGetAccountTokenUsageParams`; out `{summary: AccountTokenUsageSummary, dailyUsageBuckets: Vec<AccountTokenUsageDailyBucket>?, threadUsage: ThreadUsage?}` (v2/account.rs:509)
- `account/voiceSettings/read`* in `NullableAccountVoiceSettingsReadParams`; out `{selected: String, voices: Vec<AccountVoiceOption>}` (v2/account.rs:531)
- `account/voiceSettings/write`* in `{voice: String}` (v2/account.rs:550); out `{}` (v2/account.rs:557)
- `account/workspaceMessages/read` in `()?`; out `{featureEnabled: bool, messages: Vec<WorkspaceMessage>}` (v2/account.rs:562)
- `account/sendAddCreditsNudgeEmail` in `{creditType: AddCreditsNudgeCreditType}` (v2/account.rs:616); out `{status: AddCreditsNudgeEmailStatus}` (v2/account.rs:631)
- `feedback/upload` in `{classification: String, reason: String?, threadId: String?, includeLogs: bool, extraLogFiles: Vec<PathBuf>?, tags: BTreeMap<String, String>?}` (v2/feedback.rs:12); out `{threadId: String, promptHash: String?}` (v2/feedback.rs:29)
- `feedback/save` in `{feedback: FeedbackUploadParams, savePath: LegacyAppPathString}` (v2/feedback.rs:41); out `{savedPath: LegacyAppPathString, threadId: String, promptHash: String?}` (v2/feedback.rs:52)
- `command/exec` in `{command: Vec<String>, processId: String?, tty: bool, streamStdin: bool, streamStdoutStderr: bool, outputBytesCap: usize?, disableOutputCap: bool, disableTimeout: bool, timeoutMs: i64?, cwd: PathBuf?, env: HashMap<String, String?>?, size: CommandExecTerminalSize?, sandboxPolicy: SandboxPolicy?, permissionProfile*: String?}` (v2/command_exec.rs:30); out `{exitCode: i32, stdout: String, stderr: String}` (v2/command_exec.rs:115)
- `command/exec/write` in `{processId: String, deltaBase64: String?, closeStdin: bool}` (v2/command_exec.rs:133); out `{}` (v2/command_exec.rs:149)
- `command/exec/terminate` in `{processId: String}` (v2/command_exec.rs:155); out `{}` (v2/command_exec.rs:165)
- `command/exec/resize` in `{processId: String, size: CommandExecTerminalSize}` (v2/command_exec.rs:171); out `{}` (v2/command_exec.rs:183)
- `process/spawn`* in `{command: Vec<String>, processHandle: String, cwd: AbsPath, tty: bool, streamStdin: bool, streamStdoutStderr: bool, outputBytesCap: usize?, timeoutMs: i64?, env: HashMap<String, String?>?, size: ProcessTerminalSize?}` (v2/process.rs:28); out `{}` (v2/process.rs:94)
- `process/writeStdin`* in `{processHandle: String, deltaBase64: String?, closeStdin: bool}` (v2/process.rs:101); out `{}` (v2/process.rs:116)
- `process/kill`* in `{processHandle: String}` (v2/process.rs:122); out `{}` (v2/process.rs:131)
- `process/resizePty`* in `{processHandle: String, size: ProcessTerminalSize}` (v2/process.rs:137); out `{}` (v2/process.rs:148)
- `config/read` in `{includeLayers: bool, cwd: String?}` (v2/config.rs:392); out `{config*: Config, origins: HashMap<String, ConfigLayerMetadata>, layers: Vec<ConfigLayer>?}` (v2/config.rs:405)
- `externalAgentConfig/detect` in `{includeHome: bool, cwds: Vec<PathBuf>?, maxSessionAgeDays: u32?, maxSessions: u32?, source: String?, migrationSource: String?}` (v2/config.rs:1048); out `{items: Vec<ExternalAgentConfigMigrationItem>, connectors: Vec<ExternalAgentDetectedConnectorCandidate>}` (v2/config.rs:1039)
- `externalAgentConfig/import` in `{migrationItems: Vec<ExternalAgentConfigMigrationItem>, source: String?, providerId: String?, migrationSource: String?}` (v2/config.rs:1073); out `{importId: String}` (v2/config.rs:1091)
- `externalAgentConfig/import/recordHistory` in `{providerId: String, itemTypeResults: Vec<ExternalAgentConfigImportHistoryRecordTypeResultParams>}` (v2/config.rs:1156); out `{importId: String}` (v2/config.rs:1166)
- `externalAgentConfig/import/readHistories` in `()?`; out `{data: Vec<ExternalAgentConfigImportHistory>, connectors: Vec<ExternalAgentImportedConnectorCandidate>}` (v2/config.rs:1184)
- `config/value/write` in `{keyPath: String, value: Json, mergeStrategy: MergeStrategy, filePath: String?, expectedVersion: String?}` (v2/config.rs:1241); out `{status: WriteStatus, version: String, filePath: AbsPath, overriddenMetadata: OverriddenMetadata?}` (v2/config.rs:368)
- `config/batchWrite` in `{edits: Vec<ConfigEdit>, filePath: String?, expectedVersion: String?, reloadUserConfig: bool}` (v2/config.rs:1255); out `{status: WriteStatus, version: String, filePath: AbsPath, overriddenMetadata: OverriddenMetadata?}` (v2/config.rs:368)
- `configRequirements/read` in `()?`; out `{supportsIndependentSpeedModes: bool?, requirements*: ConfigRequirements?}` (v2/config.rs:902)
- `account/read` in `{refreshToken: bool}` (v2/account.rs:646); out `{account: Account?, userId: String?, requiresOpenaiAuth: bool, workspaceRouting*: WorkspaceRouting?}` (v2/account.rs:659)
- `getConversationSummary` in `{RolloutPath | ThreadId}` (v1.rs:92); out `{summary: ConversationSummary}` (v1.rs:105)
- `gitDiffToRemote` in `{cwd: PathBuf}` (v1.rs:188); out `{sha: GitSha, diff: String}` (v1.rs:140)
- `getAuthStatus` in `{includeToken: bool?, refreshToken: bool?}` (v1.rs:194); out `{authMethod: AuthMode?, authToken: String?, requiresOpenaiAuth: bool?}` (v1.rs:210)
- `fuzzyFileSearch` in `{query: String, roots: Vec<String>, cancellationToken: String?}` (common.rs:2081); out `{files: Vec<FuzzyFileSearchResult>}` (common.rs:2108)
- `fuzzyFileSearch/sessionStart`* in `{sessionId: String, roots: Vec<String>}` (common.rs:2115); out `{}` (common.rs:2121)
- `fuzzyFileSearch/sessionUpdate`* in `{sessionId: String, query: String}` (common.rs:2126); out `{}` (common.rs:2132)
- `fuzzyFileSearch/sessionStop`* in `{sessionId: String}` (common.rs:2137); out `{}` (common.rs:2142)

### Server requests (10)

- `item/commandExecution/requestApproval` in `{kind: CommandExecutionApprovalKind, threadId: String, turnId: String, itemId: String, startedAtMs: i64, approvalId: String?, environmentId: String?, reason: String?, networkApprovalContext: NetworkApprovalContext?, command: String?, cwd: LegacyAppPathString?, commandActions: Vec<CommandAction>?, additionalPermissions*: AdditionalPermissionProfile?, proposedExecpolicyAmendment: ExecPolicyAmendment?, proposedNetworkPolicyAmendments: Vec<NetworkPolicyAmendment>?, availableDecisions*: Vec<CommandExecutionApprovalDecision>?}` (v2/item.rs:1698); out `{decision: CommandExecutionApprovalDecision}` (v2/item.rs:1775)
- `item/fileChange/requestApproval` in `{threadId: String, turnId: String, itemId: String, startedAtMs: i64, reason: String?, grantRoot: PathBuf?}` (v2/item.rs:1782); out `{decision: FileChangeApprovalDecision}` (v2/item.rs:1800)
- `item/tool/requestUserInput` in `{threadId: String, turnId: String, itemId: String, questions: Vec<ToolRequestUserInputQuestion>, isBlocking: bool, autoResolutionMs: u64?}` (v2/item.rs:2008); out `{answers: HashMap<String, ToolRequestUserInputAnswer>}` (v2/item.rs:2060)
- `mcpServer/elicitation/request` in `{threadId: String, turnId: String?, serverName: String, environmentId: String?, request*: McpServerElicitationRequest}` (v2/mcp.rs:457); out `{action: McpServerElicitationAction, content: Json?, meta: Json?}` (v2/mcp.rs:941)
- `item/permissions/requestApproval` in `{threadId: String, turnId: String, itemId: String, environmentId: String?, startedAtMs: i64, cwd: LegacyAppPathString, reason: String?, permissions: RequestPermissionProfile}` (v2/permissions.rs:860); out `{permissions: GrantedPermissionProfile, scope: PermissionGrantScope, strictAutoReview: bool?}` (v2/permissions.rs:886)
- `item/tool/call` in `{supportedResultFormat: DynamicToolResultFormat?, threadId: String, turnId: String, callId: String, namespace: String?, tool: String, arguments: Json}` (v2/item.rs:1814); out `{ContentItems | StructuredContent | Error}` (v2/item.rs:1888)
- `account/chatgptAuthTokens/refresh` in `{reason: ChatgptAuthTokensRefreshReason, previousAccountId: String?}` (v2/account.rs:337); out `{accessToken: String, chatgptAccountId: String, chatgptPlanType: String?}` (v2/account.rs:353)
- `attestation/generate` in `{}` (v2/attestation.rs:10); out `{token: RedactedString}` (v2/attestation.rs:15)
- `applyPatchApproval` in `{conversationId: ThreadId, callId: String, fileChanges: HashMap<PathBuf, FileChange>, reason: String?, grantRoot: PathBuf?}` (v1.rs:147); out `{decision: ReviewDecision}` (v1.rs:162)
- `execCommandApproval` in `{conversationId: ThreadId, callId: String, approvalId: String?, command: Vec<String>, cwd: PathBuf, reason: String?, parsedCmd: Vec<ParsedCommand>}` (v1.rs:168); out `{decision: ReviewDecision}` (v1.rs:182)

### Server notifications (90)

- `error` in `{error: TurnError, willRetry: bool, threadId: String, turnId: String}` (v2/notification.rs:62)
- `thread/started` in `{thread: Thread}` (v2/thread.rs:2446)
- `thread/status/changed` in `{threadId: String, status: ThreadStatus}` (v2/thread.rs:2453)
- `thread/readState/changed`* in `{threadId: String, readState: ThreadReadState}` (v2/thread.rs:2514)
- `thread/archived` in `{threadId: String}` (v2/thread.rs:2522)
- `thread/deleted` in `{threadId: String}` (v2/thread.rs:2529)
- `thread/unarchived` in `{threadId: String}` (v2/thread.rs:2536)
- `thread/closed` in `{threadId: String}` (v2/thread.rs:2543)
- `thread/reverted` in `{threadId: String}` (v2/thread.rs:2550)
- `skills/changed` in `{}` (v2/plugin.rs:1063)
- `thread/name/updated` in `{threadId: String, threadName: String?}` (v2/thread.rs:2556)
- `thread/section/changed` in `{threadId: String, sectionId: String?}` (v2/thread.rs:1238)
- `thread/attachment/updated` in `{threadId: String, attachmentType: String, identityKey: String, attachmentId: String, operation: ThreadAttachmentOperation}` (v2/thread_attachment.rs:101)
- `thread/goal/updated` in `{threadId: String, turnId: String?, goal: ThreadGoal}` (v2/thread.rs:2566)
- `thread/prediction/updated`* in `{threadId: String, sourceTurnId: String, result: ThreadPredictionResult}` (v2/thread_prediction.rs:23)
- `thread/goal/cleared` in `{threadId: String}` (v2/thread.rs:2575)
- `thread/queue/changed`* in `{threadId: String}` (v2/thread.rs:2582)
- `project/changed`* in `{projectId: String, changeType: ProjectChangeType}` (v2/project.rs:180)
- `thread/project/updated`* in `{threadId: String, projectId: String?}` (v2/project.rs:188)
- `thread/environment/connected`* in `{threadId: String, environmentId: String}` (v2/environment.rs:76)
- `thread/environment/disconnected`* in `{threadId: String, environmentId: String}` (v2/environment.rs:76)
- `thread/settings/updated`* in `{threadId: String, threadSettings: ThreadSettings}` (v2/thread.rs:387)
- `thread/tokenUsage/updated` in `{threadId: String, turnId: String, tokenUsage: ThreadTokenUsage}` (v2/thread.rs:2352)
- `thread/sample/textDelta`* in `{requestId: RequestId, delta: String}` (v2/thread_sample.rs:64)
- `turn/started` in `{threadId: String, turn: Turn}` (v2/turn.rs:609)
- `hook/started` in `{threadId: String, turnId: String?, run: HookRunSummary}` (v2/hook.rs:145)
- `turn/completed` in `{threadId: String, turn: Turn}` (v2/turn.rs:626)
- `hook/completed` in `{threadId: String, turnId: String?, run: HookRunSummary}` (v2/hook.rs:154)
- `turn/diff/updated` in `{threadId: String, turnId: String, diff: String}` (v2/turn.rs:636)
- `turn/plan/updated` in `{threadId: String, turnId: String, explanation: String?, plan: Vec<TurnPlanStep>}` (v2/turn.rs:645)
- `item/started` in `{item: ThreadItem, threadId: String, turnId: String, startedAtMs: i64}` (v2/item.rs:1440)
- `item/autoApprovalReview/started` in `{threadId: String, turnId: String, startedAtMs: i64, reviewId: String, targetItemId: String?, review: GuardianApprovalReview, action: GuardianApprovalReviewAction}` (v2/item.rs:1473)
- `item/autoApprovalReview/completed` in `{threadId: String, turnId: String, startedAtMs: i64, completedAtMs: i64, reviewId: String, targetItemId: String?, decisionSource: AutoReviewDecisionSource, review: GuardianApprovalReview, action: GuardianApprovalReviewAction}` (v2/item.rs:1504)
- `autoApprovalReview/strictReviewRequired`* in `{threadId: String, turnId: String, startedAtMs: i64}` (v2/notification.rs:51)
- `item/completed` in `{item: ThreadItem, threadId: String, turnId: String, contentTokenCount: u64?, completedAtMs: i64}` (v2/item.rs:1537)
- `rawResponseItem/completed` in `{threadId: String, turnId: String, item: ResponseItem}` (v2/item.rs:1572)
- `rawResponse/completed` in `{threadId: String, turnId: String, responseId: String, usage: TokenUsageBreakdown?, usageMetadata: ResponseUsageMetadata?}` (v2/thread.rs:2363)
- `item/agentMessage/delta` in `{threadId: String, turnId: String, itemId: String, delta: String}` (v2/item.rs:1582)
- `item/plan/delta` in `{threadId: String, turnId: String, itemId: String, delta: String}` (v2/item.rs:1594)
- `command/exec/outputDelta` in `{processId: String, stream: CommandExecOutputStream, deltaBase64: String, capReached: bool}` (v2/command_exec.rs:202)
- `process/outputDelta`* in `{processHandle: String, stream: ProcessOutputStream, deltaBase64: String, capReached: bool}` (v2/process.rs:165)
- `thread/search/partial`* in `{requestId: RequestId, data: Vec<ThreadSearchResult>}` (v2/thread.rs:1764)
- `process/exited`* in `{processHandle: String, exitCode: i32, outputDrainTimedOut: bool?, stdout: String, stdoutCapReached: bool, stderr: String, stderrCapReached: bool}` (v2/process.rs:181)
- `item/commandExecution/outputDelta` in `{threadId: String, turnId: String, itemId: String, delta: String}` (v2/item.rs:1651)
- `item/commandExecution/terminalInteraction` in `{threadId: String, turnId: String, itemId: String, processId: String, stdin: String}` (v2/item.rs:1639)
- `item/fileChange/outputDelta` in `{threadId: String, turnId: String, itemId: String, delta: String}` (v2/item.rs:1663)
- `item/fileChange/patchUpdated` in `{threadId: String, turnId: String, itemId: String, changes: Vec<FileUpdateChange>}` (v2/item.rs:1673)
- `serverRequest/resolved` in `{threadId: String, requestId: RequestId}` (v2/notification.rs:74)
- `item/mcpToolCall/progress` in `{threadId: String, turnId: String, itemId: String, message: String}` (v2/mcp.rs:365)
- `mcpServer/oauthLogin/completed` in `{name: String, threadId: String?, loginId: String?, success: bool, error: String?}` (v2/mcp.rs:375)
- `mcpServer/startupStatus/updated` in `{threadId: String?, name: String, environmentId: String?, status: McpServerStartupState, durationMs: u64?, error: String?, failureReason: McpServerStartupFailureReason?}` (v2/mcp.rs:400)
- `mcpServer/event/stream/notification`* in `{subscriptionId: String, notification: McpServerEventNotification}` (v2/mcp.rs:219)
- `account/updated` in `{authMode: AuthMode?, planType: PlanType?, reason: AccountUpdateReason?}` (v2/account.rs:693)
- `account/gatewayOAuth/changed` in `{loginId: String?, authUrl: String?, providerId: String, status: GatewayOAuthStatus, error: String?}` (v2/account.rs:722)
- `account/rateLimits/updated` in `{rateLimits: RateLimitSnapshot}` (v2/account.rs:855)
- `app/list/updated` in `{data: Vec<AppInfo>}` (v2/apps.rs:269)
- `remoteControl/status/changed` in `{status: RemoteControlConnectionStatus, serverName: String, installationId: String, environmentId: String?}` (v2/remote_control.rs:30)
- `externalAgentConfig/import/progress` in `{importId: String, itemTypeResults: Vec<ExternalAgentConfigImportTypeResult>}` (v2/config.rs:1225)
- `externalAgentConfig/import/completed` in `{importId: String, itemTypeResults: Vec<ExternalAgentConfigImportTypeResult>}` (v2/config.rs:1233)
- `fs/changed` in `{watchId: String, changedPaths: Vec<AbsPath>}` (v2/fs.rs:255)
- `item/reasoning/summaryTextDelta` in `{threadId: String, turnId: String, itemId: String, delta: String, summaryIndex: i64}` (v2/item.rs:1604)
- `item/reasoning/summaryPartAdded` in `{threadId: String, turnId: String, itemId: String, summaryIndex: i64}` (v2/item.rs:1616)
- `item/reasoning/textDelta` in `{threadId: String, turnId: String, itemId: String, delta: String, contentIndex: i64}` (v2/item.rs:1627)
- `thread/compacted` in `{threadId: String, turnId: String}` (v2/thread.rs:2590)
- `model/rerouted` in `{threadId: String, turnId: String, fromModel: String, toModel: String, reason: ModelRerouteReason}` (v2/model.rs:232)
- `model/verification` in `{threadId: String, turnId: String, verifications: Vec<ModelVerification>}` (v2/model.rs:243)
- `modelProvider/authRecoveryStarted` in `{threadId: String, turnId: String, provider: String, message: String}` (v2/notification.rs:11)
- `modelProvider/authRecoveryCompleted` in `{threadId: String, turnId: String, provider: String, message: String}` (v2/notification.rs:11)
- `turn/moderationMetadata`* in `{threadId: String, turnId: String, metadata: Json}` (v2/model.rs:252)
- `model/safetyBuffering/updated` in `{threadId: String, turnId: String, model: String, useCases: Vec<String>, reasons: Vec<String>, showBufferingUi: bool, fasterModel: String?}` (v2/model.rs:261)
- `warning` in `{threadId: String?, message: String}` (v2/notification.rs:31)
- `guardianWarning` in `{threadId: String, message: String}` (v2/notification.rs:41)
- `deprecationNotice` in `{summary: String, details: String?}` (v2/notification.rs:21)
- `configWarning` in `{summary: String, details: String?, path: String?, range: TextRange?}` (v2/config.rs:1299)
- `fuzzyFileSearch/sessionUpdated` in `{sessionId: String, query: String, files: Vec<FuzzyFileSearchResult>}` (common.rs:2147)
- `fuzzyFileSearch/sessionCompleted` in `{sessionId: String}` (common.rs:2156)
- `thread/realtime/started`* in `{threadId: String, realtimeSessionId: String?, version: RealtimeConversationVersion}` (v2/realtime.rs:503)
- `thread/realtime/itemAdded`* in `{threadId: String, item: Json}` (v2/realtime.rs:513)
- `thread/realtime/item/started`* in `{threadId: String, item: ThreadRealtimeItem}` (v2/realtime.rs:522)
- `thread/realtime/item/transcript/delta`* in `{threadId: String, itemId: String, delta: String}` (v2/realtime.rs:531)
- `thread/realtime/item/completed`* in `{threadId: String, item: ThreadRealtimeItem}` (v2/realtime.rs:541)
- `thread/realtime/transcript/delta`* in `{threadId: String, role: String, delta: String}` (v2/realtime.rs:551)
- `thread/realtime/transcript/done`* in `{threadId: String, role: String, text: String}` (v2/realtime.rs:563)
- `thread/realtime/outputAudio/delta`* in `{threadId: String, audio: ThreadRealtimeAudioChunk}` (v2/realtime.rs:574)
- `thread/realtime/sdp`* in `{threadId: String, sdp: String}` (v2/realtime.rs:583)
- `thread/realtime/error`* in `{threadId: String, message: String}` (v2/realtime.rs:592)
- `thread/realtime/closed`* in `{threadId: String, reason: String?}` (v2/realtime.rs:601)
- `windows/worldWritableWarning` in `{samplePaths: Vec<String>, extraCount: usize, failedScan: bool}` (v2/windows_sandbox.rs:10)
- `windowsSandbox/setupCompleted` in `{mode: WindowsSandboxSetupMode, success: bool, error: String?}` (v2/windows_sandbox.rs:68)
- `accountLoginCompleted` in `{loginId: String?, success: bool, error: String?, onboardingEntrypoint: DesktopOnboardingEntrypoint?}` (v2/account.rs:1018)

### Nested types (327)

- `Account` tag=type: `ApiKey | Chatgpt | AmazonBedrock | Gcp` (v2/account.rs:24)
- `AccountRoutingOverride`: `NoConstraint | Us | UsCr` (v2/account.rs:682)
- `AccountSecuritySetupAction`: `label: String, url: String` (v2/account.rs:1058)
- `AccountSecuritySetupNotice`: `accountId: String, userId: String, title: String, description: String, action: AccountSecuritySetupAction` (v2/account.rs:1047)
- `AccountSession`: `sessionId: String, email: String?, userId: String?, displayName: String?, imageUrl: String?, lastUsedAt: i64, isActive: bool, selectedWorkspaceAccountId: String?, workspaces: Vec<AccountSessionWorkspace>` (v2/account.rs:286)
- `AccountSessionWorkspace`: `accountId: String, name: String?, imageUrl: String?, kind: AccountSessionWorkspaceKind?, isDeactivated: bool, isFedrampCompliantWorkspace: bool, canAccessWithSession: bool?` (v2/account.rs:301)
- `AccountSessionWorkspaceKind`: `Personal | Workspace` (v2/account.rs:316)
- `AccountTokenUsageDailyBucket`: `startDate: String, tokens: i64` (v2/account.rs:608)
- `AccountTokenUsageSummary`: `lifetimeTokens: i64?, peakDailyTokens: i64?, longestRunningTurnSec: i64?, currentStreakDays: i64?, longestStreakDays: i64?` (v2/account.rs:597)
- `AccountUpdateReason`: `WorkspaceRoutingReady | Unknown` (v2/account.rs:703)
- `AccountVoiceOption`: `voice: String, name: String, description: String?, accent: String?, previewUrl: String?` (v2/account.rs:539)
- `ActivePermissionProfile`: `id: String, extends: String?` (v2/permissions.rs:442)
- `AddCreditsNudgeCreditType`: `Credits | UsageLimit` (v2/account.rs:623)
- `AddCreditsNudgeEmailStatus`: `Sent | CooldownActive` (v2/account.rs:638)
- `AdditionalContextEntry`: `value: String, kind: AdditionalContextKind, name: String?` (v2/turn.rs:124)
- `AdditionalContextKind`: `Untrusted | Application` (v2/turn.rs:116)
- `AdditionalFileSystemPermissions`: `read: Vec<LegacyAppPathString>?, write: Vec<LegacyAppPathString>?, globScanMaxDepth: NonZeroUsize?, entries: Vec<FileSystemSandboxEntry>?` (v2/permissions.rs:59)
- `AdditionalNetworkPermissions`: `enabled: bool?` (v2/permissions.rs:195)
- `AdditionalPermissionProfile`: `network: AdditionalNetworkPermissions?, fileSystem: AdditionalFileSystemPermissions?` (v2/permissions.rs:486)
- `AllowDenyRequirement`: `Allow | Deny` (v2/config.rs:659)
- `AnalyticsConfig`: `enabled: bool?, additional: HashMap<String, Json>` (v2/config.rs:170)
- `AppBranding`: `category: String?, developer: String?, website: String?, privacyPolicy: String?, termsOfService: String?, isDiscoverableApp: bool` (v2/apps.rs:70)
- `AppConfig`: `enabled: bool, omitToolsFrom: Vec<ToolExposureSurface>?, approvalsReviewer: ApprovalsReviewer?, destructiveEnabled: bool?, openWorldEnabled: bool?, defaultToolsApprovalMode: AppToolApproval?, defaultToolsEnabled: bool?, tools: AppToolsConfig?, links: AppLinksConfig?` (v2/config.rs:238)
- `AppInfo`: `id: String, name: String, description: String?, logoUrl: String?, logoUrlDark: String?, iconAssets: HashMap<String, String>?, iconDarkAssets: HashMap<String, String>?, distributionChannel: String?, branding: AppBranding?, appMetadata: AppMetadata?, labels: HashMap<String, String>?, installUrl: String?, isAccessible: bool, isEnabled: bool, pluginDisplayNames: Vec<String>` (v2/apps.rs:118)
- `AppLinkConfig`: `approvalsReviewer: ApprovalsReviewer?, defaultToolsApprovalMode: AppToolApproval?` (v2/config.rs:221)
- `AppLinksConfig`: `links: HashMap<String, AppLinkConfig>` (v2/config.rs:230)
- `AppMetadata`: `review: AppReview?, categories: Vec<String>?, subCategories: Vec<String>?, seoDescription: String?, screenshots: Vec<AppScreenshot>?, developer: String?, version: String?, versionId: String?, versionNotes: String?, firstPartyRequiresInstall: bool?, showInComposerWhenUnlinked: bool?` (v2/apps.rs:100)
- `AppReview`: `status: String` (v2/apps.rs:82)
- `AppScreenshot`: `url: String?, fileId: String?, userPrompt: String` (v2/apps.rs:89)
- `AppSummary`: `id: String, name: String, description: String?, installUrl: String?, category: String?` (v2/apps.rs:233)
- `AppTemplateSummary`: `templateId: String, name: String, description: String?, category: String?, canonicalConnectorId: String?, logoUrl: String?, logoUrlDark: String?, materializedAppIds: Vec<String>, reason: AppTemplateUnavailableReason?` (v2/plugin.rs:839)
- `AppTemplateUnavailableReason`: `NotConfiguredForWorkspace | NoActiveWorkspace` (v2/plugin.rs:831)
- `AppToolApproval`: `Auto | Prompt | Writes | Approve` (v2/config.rs:179)
- `AppToolConfig`: `enabled: bool?, approvalMode: AppToolApproval?, approvalsReviewer: ApprovalsReviewer?` (v2/config.rs:203)
- `AppToolSummary`: `name: String, title: String?, description: String, isEnabled: bool, disabledReason: String?, isReadOnly: bool` (v2/apps.rs:192)
- `AppToolsConfig`: `tools: HashMap<String, AppToolConfig>` (v2/config.rs:212)
- `ApplicationNetworkRequirements`: `enabled: bool, domains: BTreeMap<String, NetworkDomainPermission>` (v2/application.rs:22)
- `ApplicationRequirements`: `network: ApplicationNetworkRequirements?, storage: ApplicationStorageRequirements?` (v2/application.rs:14)
- `ApplicationStorageRequirements`: `defaultProjectParent: LegacyAppPathString?, projectlessWorkspaceRoot: LegacyAppPathString?` (v2/application.rs:32)
- `ApprovalsReviewer`: `User | AutoReview` (v2/shared.rs:302)
- `AppsConfig`: `default: AppsDefaultConfig?, apps: HashMap<String, AppConfig>` (v2/config.rs:256)
- `AppsDefaultConfig`: `enabled: bool, approvalsReviewer: ApprovalsReviewer?, destructiveEnabled: bool, openWorldEnabled: bool, defaultToolsApprovalMode: AppToolApproval?` (v2/config.rs:189)
- `AskForApproval`: `UnlessTrusted | OnRequest | Granular* | Never` (v2/shared.rs:233)
- `AuthMode`: `ApiKey | Chatgpt | ChatgptAuthTokens | Headers | AgentIdentity | PersonalAccessToken | BedrockApiKey | BedrockAccessKeys` (common.rs:27)
- `AutoReviewDecisionSource`: `Agent` (v2/item.rs:591)
- `AutoReviewRequirements`: `requiredOnModels: Vec<String>?, ignoreRules: Vec<String>?` (v2/config.rs:497)
- `AwsCredentialType`: `AccessKeys | BedrockApiKey` (v2/bedrock.rs:42)
- `BedrockAwsProfile`: `name: String, region: String?` (v2/bedrock.rs:23)
- `BedrockEnvironmentCredential`: `credentialType: AwsCredentialType, region: String?` (v2/bedrock.rs:31)
- `BrowserUseAccessApprovalLifetime`: `Turn | Thread` (v2/config.rs:667)
- `BrowserUseConfig`: `allowHistoryAccess: bool?, defaultOriginPolicy: BrowserUseOriginPolicyConfig?, origins: BTreeMap<String, BrowserUseOriginPolicyConfig>?` (v2/browser_use_config.rs:11)
- `BrowserUseExtensionRequirements`: `requestHeaders: Vec<RequestHeader>?` (v2/config.rs:622)
- `BrowserUseOriginPolicy`: `access: AllowDenyRequirement?, downloads: AllowDenyRequirement?, uploads: AllowDenyRequirement?, fullCdpAccess: AllowDenyRequirement?, autoReview: AllowDenyRequirement?, persistentApproval: bool?, accessApprovalLifetime: BrowserUseAccessApprovalLifetime?` (v2/config.rs:646)
- `BrowserUseOriginPolicyConfig`: `access: AllowDenyRequirement?, downloads: AllowDenyRequirement?, uploads: AllowDenyRequirement?, fullCdpAccess: AllowDenyRequirement?` (v2/browser_use_config.rs:20)
- `BrowserUseRequirements`: `extension: BrowserUseExtensionRequirements?, allowWebmcp: bool?, allowHistoryAccess: bool?, disableAutoReview: bool?, allowGlobalPersistentApproval: bool?, defaultOriginPolicy: BrowserUseOriginPolicy?, origins: BTreeMap<String, BrowserUseOriginPolicy>?` (v2/config.rs:609)
- `CancelLoginAccountStatus`: `Canceled | NotFound` (v2/account.rs:202)
- `ChatgptAuthTokensRefreshReason`: `Unauthorized` (v2/account.rs:329)
- `CliAuthCredentialsStoreMode`: `File | Keyring | Auto | Ephemeral` (v2/config.rs:477)
- `ClientInfo`: `name: String, title: String?, version: String` (v1.rs:37)
- `CodexErrorInfo`: `ContextWindowExceeded | SessionBudgetExceeded | UsageLimitExceeded | ApiKeySpendLimitExceeded | ProjectSpendLimitExceeded | OrganizationSpendLimitExceeded | GatewaySpendLimitExceeded | RateLimitExceeded | FlexUnavailable | ServerOverloaded | ModelNotFound | PolicyCapacityUnavailable | InferenceHookDenied | CyberPolicy | BioPolicy | MisalignmentPolicyViolation | TooManyDenials | HttpConnectionFailed | ResponseStreamConnectionFailed | InternalServerError | Unauthorized | BadRequest | ThreadRollbackFailed | SandboxError | ResponseStreamDisconnected | ResponseTooManyFailedAttempts | ActiveTurnNotSteerable | Other` (v2/shared.rs:76)
- `CollaborationModeMask`: `name: String, mode: ModeKind?, model: String?, reasoningEffort: ReasoningEffort?` (v2/collaboration_mode.rs:19)
- `CommandAction` tag=type: `Read | ListFiles | Search | Unknown` (v2/item.rs:135)
- `CommandExecOutputStream`: `Stdout | Stderr` (v2/command_exec.rs:189)
- `CommandExecTerminalSize`: `rows: u16, cols: u16` (v2/command_exec.rs:14)
- `CommandExecutionApprovalDecision`: `Accept | AcceptForSession | AcceptWithExecpolicyAmendment | ApplyNetworkPolicyAmendment | Decline | Cancel` (v2/item.rs:71)
- `CommandMigration`: `name: String` (v2/config.rs:999)
- `ComputerUseConfig`: `defaultAppAccess: AllowDenyRequirement?, macos: ComputerUseMacosConfig?, windows: ComputerUseWindowsConfig?` (v2/computer_use_config.rs:11)
- `ComputerUseMacosConfig`: `bundleIds: BTreeMap<String, AllowDenyRequirement>?` (v2/computer_use_config.rs:20)
- `ComputerUseMacosRequirements`: `bundleIds: BTreeMap<String, AllowDenyRequirement>?` (v2/config.rs:675)
- `ComputerUseRequirements`: `allowLockedComputerUse: bool?, allowPersistentApproval: bool?, defaultAppAccess: AllowDenyRequirement?, macos: ComputerUseMacosRequirements?, windows: ComputerUseWindowsRequirements?` (v2/config.rs:598)
- `ComputerUseWindowsConfig`: `aumids: BTreeMap<String, AllowDenyRequirement>?, exes: Vec<ComputerUseWindowsExeConfig>?` (v2/computer_use_config.rs:27)
- `ComputerUseWindowsExeConfig`: `publisherName: String, productName: String, binaryName: String?, access: AllowDenyRequirement` (v2/computer_use_config.rs:35)
- `ComputerUseWindowsExeRequirement`: `publisherName: String, productName: String, binaryName: String?, access: AllowDenyRequirement` (v2/config.rs:690)
- `ComputerUseWindowsRequirements`: `aumids: BTreeMap<String, AllowDenyRequirement>?, exes: Vec<ComputerUseWindowsExeRequirement>?` (v2/config.rs:682)
- `Config`: `model: String?, reviewModel: String?, modelContextWindow: i64?, modelAutoCompactTokenLimit: i64?, modelAutoCompactTokenLimitScope: AutoCompactTokenLimitScope?, modelProvider: String?, approvalPolicy*: AskForApproval?, approvalsReviewer*: ApprovalsReviewer?, sandboxMode: SandboxMode?, sandboxWorkspaceWrite: SandboxWorkspaceWrite?, forcedChatgptWorkspaceId: ForcedChatgptWorkspaceIds?, forcedLoginMethod: ForcedLoginMethod?, webSearch: WebSearchMode?, tools: ToolsV2?, instructions: String?, developerInstructions: String?, compactPrompt: String?, modelReasoningEffort: ReasoningEffort?, modelReasoningSummary: ReasoningSummary?, modelVerbosity: Verbosity?, serviceTier: String?, analytics: AnalyticsConfig?, apps*: AppsConfig?, browserUse: BrowserUseConfig?, computerUse: ComputerUseConfig?, desktop: HashMap<String, Json>?, additional: HashMap<String, Json>` (v2/config.rs:284)
- `ConfigEdit`: `keyPath: String, value: Json, mergeStrategy: MergeStrategy` (v2/config.rs:1272)
- `ConfigLayer`: `name: ConfigLayerSource, version: String, config: Json, disabledReason: String?` (v2/config.rs:332)
- `ConfigLayerMetadata`: `name: ConfigLayerSource, version: String` (v2/config.rs:324)
- `ConfigLayerSource` tag=type: `PackagedDefaults | Mdm | System | EnterpriseManaged | User | Project | SessionFlags | LegacyManagedConfigTomlFromFile | LegacyManagedConfigTomlFromMdm` (v2/config.rs:35)
- `ConfigRequirements`: `modelProvider: String?, allowedModelProviders: Vec<String>?, modelProviders: HashMap<String, Json>?, allowedLoginMethods: Vec<ForcedLoginMethod>?, cliAuthCredentialsStore: CliAuthCredentialsStoreMode?, chatgptBaseUrl: String?, additionalDeveloperInstructions: String?, workspaceAnnouncements: Vec<WorkspaceAnnouncement>?, allowedApprovalPolicies*: Vec<AskForApproval>?, allowedApprovalsReviewers*: Vec<ApprovalsReviewer>?, allowedSandboxModes: Vec<SandboxMode>?, allowedWindowsSandboxImplementations: Vec<WindowsSandboxImplementation>?, allowedPermissionProfiles: BTreeMap<String, bool>?, defaultPermissions: String?, allowedWebSearchModes: Vec<WebSearchMode>?, allowManagedHooksOnly: bool?, allowBrowserAndComputerUse: bool?, allowAppshots: bool?, allowRemoteControl: bool?, allowLocal: bool, computerUse: ComputerUseRequirements?, browserUse: BrowserUseRequirements?, inAppBrowser: InAppBrowserRequirements?, featureRequirements: BTreeMap<String, bool>?, hooks*: Box<ManagedHooksRequirements>?, enforceResidency: ResidencyRequirement?, network*: NetworkRequirements?, application*: ApplicationRequirements?, autoReview: AutoReviewRequirements?, models: ModelsRequirements?, sqliteHome: PathUri?, logDir: PathUri?, modelCatalogJson: PathUri?, checkForUpdateOnStartup: bool?, allowLoginShell: bool?, feedback: FeedbackRequirements?, otel: OtelRequirements?` (v2/config.rs:416)
- `ConfiguredHookHandler` tag=type: `Command | McpTool | Prompt | Agent` (v2/config.rs:773)
- `ConfiguredHookMatcherGroup`: `matcher: String?, hooks: Vec<ConfiguredHookHandler>` (v2/config.rs:757)
- `ConnectorMetadata`: `id: String, name: String, description: String?, iconUrl: String?, iconUrlDark: String?, distributionChannel: String?, installUrl: String?, pluginDisplayNames: Vec<String>, toolSummaries: Vec<AppToolSummary>?` (v2/apps.rs:207)
- `ConsumeAccountRateLimitResetCreditOutcome`: `Reset | NothingToReset | NoCredit | AlreadyRedeemed` (v2/account.rs:484)
- `ConversationGitInfo`: `sha: String?, branch: String?, originUrl: String?` (v1.rs:126)
- `ConversationSummary`: `conversationId: ThreadId, path: PathBuf, preview: String, timestamp: String?, updatedAt: String?, modelProvider: String, cwd: PathBuf, cliVersion: String, source: SessionSource, gitInfo: ConversationGitInfo?` (v1.rs:111)
- `CreditsSnapshot`: `hasCredits: bool, unlimited: bool, balance: String?` (v2/account.rs:971)
- `CyberAccessProgram`: `Standard | DaybreakBlue | DaybreakRed` (v2/turn.rs:138)
- `DesktopOnboardingEntrypoint`: `LifeSciences` (v2/account.rs:1031)
- `DynamicToolResultFormat`: `StructuredContent` (v2/item.rs:1807)
- `EnvironmentShellInfo`: `name: String, path: String` (v2/environment.rs:145)
- `EnvironmentSkillsParams`: `required: Vec<String>?` (v2/environment.rs:67)
- `EnvironmentStatusKind`: `Ready | Pending | Disconnected | Unknown` (v2/environment.rs:126)
- `ExecPolicyAmendment`: `command: Vec<String>` (v2/permissions.rs:807)
- `ExperimentalFeature`: `name: String, stage: ExperimentalFeatureStage, displayName: String?, description: String?, announcement: String?, enabled: bool, defaultEnabled: bool` (v2/experimental_feature.rs:43)
- `ExperimentalFeatureStage`: `Beta | UnderDevelopment | Stable | Deprecated | Removed` (v2/experimental_feature.rs:27)
- `ExternalAgentConfigImportHistory`: `importId: String, providerId: String?, completedAtMs: i64, successes: Vec<ExternalAgentConfigImportItemTypeSuccess>, failures: Vec<ExternalAgentConfigImportItemTypeFailure>` (v2/config.rs:1173)
- `ExternalAgentConfigImportHistoryRecordSuccessParams`: `itemType: ExternalAgentConfigMigrationItemType, cwd: PathBuf?, source: String?, target: String?, title: String?` (v2/config.rs:1133)
- `ExternalAgentConfigImportHistoryRecordTypeResultParams`: `itemType: ExternalAgentConfigMigrationItemType, successes: Vec<ExternalAgentConfigImportHistoryRecordSuccessParams>, failures: Vec<ExternalAgentConfigImportItemTypeFailure>` (v2/config.rs:1147)
- `ExternalAgentConfigImportItemTypeFailure`: `itemType: ExternalAgentConfigMigrationItemType, errorType: String?, subErrorType: String?, failureStage: String, message: String, cwd: PathBuf?, source: String?` (v2/config.rs:1098)
- `ExternalAgentConfigImportItemTypeSuccess`: `itemType: ExternalAgentConfigMigrationItemType, cwd: PathBuf?, source: String?, target: String?, title: String?` (v2/config.rs:1111)
- `ExternalAgentConfigImportTypeResult`: `itemType: ExternalAgentConfigMigrationItemType, successes: Vec<ExternalAgentConfigImportItemTypeSuccess>, failures: Vec<ExternalAgentConfigImportItemTypeFailure>` (v2/config.rs:1124)
- `ExternalAgentConfigMigrationItem`: `itemType: ExternalAgentConfigMigrationItemType, description: String, cwd: PathBuf?, details: MigrationDetails?` (v2/config.rs:1028)
- `ExternalAgentConfigMigrationItemType`: `AgentsMd | Config | Skills | Plugins | McpServerConfig | Subagents | Hooks | Commands | Memory | Sessions` (v2/config.rs:914)
- `ExternalAgentDetectedConnectorCandidate`: `name: String, sessionCount: u32, source: ExternalAgentDetectedConnectorSource` (v2/config.rs:1216)
- `ExternalAgentDetectedConnectorSource`: `RemoteMcpServersConfig | SessionToolUse` (v2/config.rs:1208)
- `ExternalAgentImportedConnectorCandidate`: `name: String, sessionCount: u32, source: ExternalAgentImportedConnectorSource` (v2/config.rs:1199)
- `ExternalAgentImportedConnectorSource`: `RemoteMcpServersConfig` (v2/config.rs:1192)
- `FeedbackRequirements`: `enabled: bool?` (v2/config.rs:521)
- `FeedbackUploadParams`: `classification: String, reason: String?, threadId: String?, includeLogs: bool, extraLogFiles: Vec<PathBuf>?, tags: BTreeMap<String, String>?` (v2/feedback.rs:12)
- `FileChangeApprovalDecision`: `Accept | AcceptForSession | Decline | Cancel` (v2/item.rs:120)
- `FileSystemPath`: `Path | GlobPattern | Special` (v2/permissions.rs:336)
- `FileSystemSandboxEntry`: `path: FileSystemPath, access: FileSystemAccessMode` (v2/permissions.rs:375)
- `FileUpdateChange`: `path: String, kind: PatchChangeKind, diff: String` (v2/item.rs:1243)
- `ForcedChatgptWorkspaceIds`: `Single | Multiple` (v2/config.rs:267)
- `FsReadDirectoryEntry`: `fileName: String, isDirectory: bool, isFile: bool` (v2/fs.rs:157)
- `FuzzyFileSearchMatchType`: `File | Directory` (common.rs:2102)
- `FuzzyFileSearchResult`: `root: String, path: String, matchType: FuzzyFileSearchMatchType, fileName: String, score: u32, indices: Vec<u32>?` (common.rs:2090)
- `GatewayOAuthPrompt`: `loginId: String, verificationUrl: String, userCode: String` (v2/account.rs:828)
- `GatewayOAuthStatus`: `NotReady | Started | Succeeded | Failed` (v2/account.rs:712)
- `GitInfo`: `sha: String?, branch: String?, originUrl: String?` (v2/thread_data.rs:173)
- `GrantedPermissionProfile`: `network: AdditionalNetworkPermissions?, fileSystem: AdditionalFileSystemPermissions?` (v2/permissions.rs:519)
- `GuardianApprovalReview`: `status: GuardianApprovalReviewStatus, riskLevel: GuardianRiskLevel?, userAuthorization: GuardianUserAuthorization?, rationale: String?` (v2/item.rs:653)
- `GuardianApprovalReviewAction` tag=type: `Command | Execve | WriteStdin | ApplyPatch | NetworkAccess | McpToolCall | RequestPermissions` (v2/item.rs:747)
- `GuardianApprovalReviewStatus`: `InProgress | Approved | Denied | TimedOut | Aborted` (v2/item.rs:579)
- `GuardianRiskLevel`: `Low | Medium | High | Critical` (v2/item.rs:607)
- `GuardianRootEvidence`: `messages: Vec<GuardianRootEvidenceMessage>, missingUserInstructions: bool, missingAssistantContext: bool` (v2/thread.rs:1931)
- `GuardianRootEvidenceMessage`: `User | Assistant` (v2/thread.rs:1953)
- `GuardianUserAuthorization`: `Unknown | Low | Medium | High` (v2/item.rs:629)
- `HookErrorInfo`: `path: PathBuf, message: String` (v2/plugin.rs:615)
- `HookHandlerMetadata` tag=handlerType: `Command | McpTool | Prompt | Agent` (v2/plugin.rs:572)
- `HookMetadata`: `key: String, eventName: HookEventName, handler: HookHandlerMetadata, matcher: String?, timeoutSec: u64, statusMessage: String?, additionalContextLimit: usize?, sourcePath: AbsPath, source: HookSource, pluginId: String?, environmentId: String?, displayOrder: i64, enabled: bool, isManaged: bool, currentHash: String, trustStatus: HookTrustStatus` (v2/plugin.rs:589)
- `HookMigration`: `name: String` (v2/config.rs:985)
- `HookOutputEntry`: `kind: HookOutputEntryKind, text: String` (v2/hook.rs:86)
- `HookRunSummary`: `id: String, eventName: HookEventName, handlerType: HookHandlerType, executionMode: HookExecutionMode, scope: HookScope, sourcePath: LegacyAppPathString, source: HookSource, displayOrder: i64, status: HookRunStatus, statusMessage: String?, startedAt: i64, completedAt: i64?, durationMs: i64?, entries: Vec<HookOutputEntry>` (v2/hook.rs:103)
- `HooksListEntry`: `cwd: PathBuf, hooks: Vec<HookMetadata>, warnings: Vec<String>, errors: Vec<HookErrorInfo>` (v2/plugin.rs:562)
- `InAppBrowserRequirements`: `allowExternalBrowserSettingsImport: bool?` (v2/config.rs:700)
- `InitializeCapabilities`: `requiredHumanApproval: bool, explicitGatewayOauth: bool, experimentalApi: bool, requestAttestation: bool, mcpServerOpenaiFormElicitation: bool, optOutNotificationMethods: Vec<String>?, extensions: HashMap<String, Value>?` (v1.rs:46)
- `InstalledApp`: `id: String, runtimeName: String?, enabled: bool, callable: bool` (v2/apps.rs:45)
- `ManagedHooksRequirements`: `preModelRequest: Vec<ConfiguredHookMatcherGroup>, postModelRequest: Vec<ConfiguredHookMatcherGroup>, managedDir: PathBuf?, windowsManagedDir: PathBuf?, preToolUse: Vec<ConfiguredHookMatcherGroup>, permissionRequest: Vec<ConfiguredHookMatcherGroup>, postToolUse: Vec<ConfiguredHookMatcherGroup>, preCompact: Vec<ConfiguredHookMatcherGroup>, postCompact: Vec<ConfiguredHookMatcherGroup>, sessionStart: Vec<ConfiguredHookMatcherGroup>, sessionEnd: Vec<ConfiguredHookMatcherGroup>, userPromptSubmit: Vec<ConfiguredHookMatcherGroup>, subagentStart: Vec<ConfiguredHookMatcherGroup>, subagentStop: Vec<ConfiguredHookMatcherGroup>, stop: Vec<ConfiguredHookMatcherGroup>, interrupt: Vec<ConfiguredHookMatcherGroup>` (v2/config.rs:707)
- `MarketplaceInterface`: `displayName: String?` (v2/plugin.rs:635)
- `MarketplaceLoadErrorInfo`: `marketplacePath: AbsPath, message: String` (v2/plugin.rs:246)
- `MarketplaceUpgradeErrorInfo`: `marketplaceName: String, message: String` (v2/plugin.rs:124)
- `McpResourceReadTarget`: `connectorId: String, linkId: String?` (v2/mcp.rs:156)
- `McpServerElicitationAction`: `Accept | Decline | Cancel` (v2/mcp.rs:417)
- `McpServerElicitationRequest` tag=mode: `UserVerification* | Form | OpenAiForm | OpenAiElicitationForm | Url` (v2/mcp.rs:827)
- `McpServerEventNotification`: `method: String, params: Json` (v2/mcp.rs:211)
- `McpServerMigration`: `name: String` (v2/config.rs:978)
- `McpServerOauthClientRegistration`: `Auto | Cimd | Dcr` (v2/mcp.rs:344)
- `McpServerStartupState`: `Starting | Ready | Failed | Cancelled` (v2/mcp.rs:390)
- `McpServerStatus`: `name: String, environmentId: String?, runtimeStatus: McpServerConnectionStatus?, pluginId: String?, httpOrigin: String?, httpUrl: RedactedString?, serverInfo: McpServerInfo?, serverCapabilities: Value?, toolListMeta: Value?, tools: HashMap<String, McpTool>, toolsError: String?, resources: Vec<McpResource>, resourceTemplates: Vec<McpResourceTemplate>, authStatus: McpAuthStatus` (v2/mcp.rs:88)
- `McpServerStatusDetail`: `Full | ToolsAndAuthOnly` (v2/mcp.rs:80)
- `MergeStrategy`: `Replace | Upsert` (v2/config.rs:343)
- `MigrationDetails`: `plugins: Vec<PluginsMigration>, skills: Vec<SkillMigration>, sessions: Vec<SessionMigration>, mcpServers: Vec<McpServerMigration>, hooks: Vec<HookMigration>, subagents: Vec<SubagentMigration>, commands: Vec<CommandMigration>, memory: Vec<String>` (v2/config.rs:1006)
- `MisalignmentErrorDetails`: `errorType: String?, detailedExplanation: String?, steer: MisalignmentSteer?, reviewTarget: String?` (v2/thread_data.rs:481)
- `MisalignmentSteer`: `message: String` (v2/thread_data.rs:522)
- `Model`: `id: String, model: String, upgrade: String?, upgradeInfo: ModelUpgradeInfo?, availabilityNux: ModelAvailabilityNux?, displayName: String, description: String, modelSpecialty: String?, hidden: bool, supportedReasoningEfforts: Vec<ReasoningEffortOption>, defaultReasoningEffort: ReasoningEffort, inputModalities: Vec<InputModality>, supportsPersonality: bool, multiAgentVersion: MultiAgentVersion?, additionalSpeedTiers: Vec<String>, serviceTiers: Vec<ModelServiceTier>, defaultServiceTier: String?, availableAccessPrograms: ModelAccessPrograms?, isDefault: bool` (v2/model.rs:163)
- `ModelAccessPrograms`: `cyber: Vec<CyberAccessProgram>, daybreakAvailability: DaybreakAvailability` (v2/model.rs:134)
- `ModelAvailabilityNux`: `message: String` (v2/model.rs:95)
- `ModelProviderSummary`: `id: String, name: String, canEdit: bool, baseUrl: String?, settings: ProviderSettings` (v2/model_provider.rs:25)
- `ModelServiceTier`: `id: String, name: String, description: String` (v2/model.rs:110)
- `ModelUpgradeInfo`: `model: String, upgradeCopy: String?, modelLink: String?, migrationMarkdown: String?, retirementAt: i64?` (v2/model.rs:201)
- `ModelsRequirements`: `newThread: NewThreadModelDefaults?` (v2/config.rs:505)
- `MultiAgentVersion`: `Disabled | V1 | V2` (v2/model.rs:34)
- `NetworkApprovalContext`: `host: String, protocol: NetworkApprovalProtocol` (v2/permissions.rs:42)
- `NetworkDomainPermission`: `Allow | Deny` (v2/config.rs:879)
- `NetworkPolicyAmendment`: `host: String, action: NetworkPolicyRuleAction` (v2/permissions.rs:834)
- `NetworkRequirements`: `enabled: bool?, httpPort: u16?, socksPort: u16?, allowUpstreamProxy: bool?, dangerouslyAllowNonLoopbackProxy: bool?, dangerouslyAllowAllUnixSockets: bool?, domains: BTreeMap<String, NetworkDomainPermission>?, reviewDomains: Vec<String>?, managedAllowedDomainsOnly: bool?, allowedDomains: Vec<String>?, deniedDomains: Vec<String>?, unixSockets: BTreeMap<String, NetworkUnixSocketPermission>?, allowUnixSockets: Vec<String>?, allowLocalBinding: bool?` (v2/config.rs:851)
- `NetworkUnixSocketPermission`: `Allow | Deny` (v2/config.rs:887)
- `NewThreadModelDefaults`: `model: String?, modelReasoningEffort: ReasoningEffort?, serviceTier: String?` (v2/config.rs:512)
- `OtelExporter`: `None | Gateway | Statsig | OtlpHttp | OtlpGrpc` (v2/config.rs:554)
- `OtelRequirements`: `headersHelper: String?, headersHelperRefreshIntervalMs: NonZeroU64?, toolResult: OtelToolResultLogConfig?, logSseDeltas: bool?, logUserPrompt: bool?, logAgentResponses: bool?, logGuardianAssessments: bool?, environment: String?, exporter: OtelExporter?, traceExporter: OtelExporter?, metricsExporter: OtelExporter?, spanAttributes: HashMap<String, String>?, tracestate: BTreeMap<String, BTreeMap<String, String>>?` (v2/config.rs:528)
- `OtelToolResultLogConfig`: `maxBytes: usize` (v2/config.rs:547)
- `OverriddenMetadata`: `message: String, overridingLayer: ConfigLayerMetadata, effectiveValue: Json` (v2/config.rs:359)
- `PatchChangeKind` tag=type: `Add | Delete | Update` (v2/item.rs:1253)
- `PermissionProfileSummary`: `id: String, description: String?, allowed: bool` (v2/permissions.rs:420)
- `PluginAuthPolicy`: `OnInstall | OnUse` (v2/plugin.rs:666)
- `PluginAvailability`: `Available | DisabledByAdmin` (v2/plugin.rs:677)
- `PluginDetail`: `marketplaceName: String, marketplacePath: AbsPath?, summary: PluginSummary, shareUrl: String?, description: String?, skills: Vec<SkillSummary>, onboardingSkill: SkillSummary?, hooks: Vec<PluginHookSummary>, apps: Vec<AppSummary>, appTemplates: Vec<AppTemplateSummary>, mcpServers: Vec<String>, scheduledTasks: Vec<ScheduledTaskSummary>?` (v2/plugin.rs:763)
- `PluginDisabledReason`: `DisabledByAdmin | PlanNotEligible | RequiredAppUnavailable | Unknown` (v2/plugin.rs:693)
- `PluginHookSummary`: `key: String, eventName: HookEventName` (v2/plugin.rs:854)
- `PluginInstallPolicy`: `NotAvailable | Available | InstalledByDefault` (v2/plugin.rs:641)
- `PluginInstallPolicySource`: `WorkspaceSetting | ImplicitCanonicalApp` (v2/plugin.rs:655)
- `PluginInterface`: `displayName: String?, shortDescription: String?, longDescription: String?, developerName: String?, category: String?, capabilities: Vec<String>, websiteUrl: String?, privacyPolicyUrl: String?, termsOfServiceUrl: String?, defaultPrompt: Vec<String>?, brandColor: String?, composerIcon: AbsPath?, composerIconUrl: String?, logo: AbsPath?, logoDark: AbsPath?, logoUrl: String?, logoUrlDark: String?, screenshots: Vec<AbsPath>, screenshotUrls: Vec<String>` (v2/plugin.rs:874)
- `PluginListMarketplaceKind`: `Local | Vertical | WorkspaceDirectory | SharedWithMe | CreatedByMeRemote` (v2/plugin.rs:161)
- `PluginMarketplaceEntry`: `name: String, path: AbsPath?, interface: MarketplaceInterface?, plugins: Vec<PluginSummary>` (v2/plugin.rs:623)
- `PluginReconcileChangedPlugin`: `id: String, hasMcps: bool, hasApps: bool, hasHooks: bool, hasSkills: bool` (v2/plugin.rs:233)
- `PluginSearchResult`: `plugin: PluginSummary, marketplaceName: String, marketplacePath: AbsPath?` (v2/plugin_search.rs:35)
- `PluginSearchScope`: `Global | Workspace | Personal` (v2/plugin_search.rs:26)
- `PluginShareContext`: `remotePluginId: String, remoteVersion: String?, discoverability: PluginShareDiscoverability?, shareUrl: String?, creatorAccountUserId: String?, creatorName: String?, sharePrincipals: Vec<PluginSharePrincipal>?, canPublishToWorkspace: bool?` (v2/plugin.rs:746)
- `PluginShareDiscoverability`: `Listed | Unlisted | Private` (v2/plugin.rs:379)
- `PluginShareListItem`: `plugin: PluginSummary, localPluginPath: AbsPath?` (v2/plugin.rs:372)
- `PluginSharePrincipal`: `principalType: PluginSharePrincipalType, principalId: String, role: PluginSharePrincipalRole, name: String` (v2/plugin.rs:431)
- `PluginSharePrincipalRole`: `Reader | Editor | Owner` (v2/plugin.rs:451)
- `PluginSharePrincipalType`: `User | Group | Workspace` (v2/plugin.rs:407)
- `PluginShareTarget`: `principalType: PluginSharePrincipalType, principalId: String, role: PluginShareTargetRole` (v2/plugin.rs:422)
- `PluginShareTargetRole`: `Reader | Editor` (v2/plugin.rs:442)
- `PluginShareUpdateDiscoverability`: `Unlisted | Private | Listed` (v2/plugin.rs:393)
- `PluginSource` tag=type: `Local | Git | Npm | Remote` (v2/plugin.rs:910)
- `PluginSummary`: `id: String, remotePluginId: String?, version: String?, localVersion: String?, name: String, shareContext: PluginShareContext?, source: PluginSource, installed: bool, installedAt: i64?, enabled: bool, installPolicy: PluginInstallPolicy, installPolicySource: PluginInstallPolicySource?, mustShowInstallationInterstitial: bool?, authPolicy: PluginAuthPolicy, availability: PluginAvailability, disabledReason: PluginDisabledReason?, eligiblePlanTypes: Vec<String>?, interface: PluginInterface?, keywords: Vec<String>` (v2/plugin.rs:704)
- `PluginsMigration`: `marketplaceName: String, pluginNames: Vec<String>` (v2/config.rs:950)
- `ProcessOutputStream`: `Stdout | Stderr` (v2/process.rs:154)
- `ProcessTerminalSize`: `rows: u16, cols: u16` (v2/process.rs:12)
- `Project`: `id: String, name: String, roots: Vec<ProjectRoot>, metadata: BTreeMap<String, String>, createdAt: i64, updatedAt: i64, recencyAt: i64?` (v2/project.rs:22)
- `ProjectChangeType`: `Created | Updated | Deleted` (v2/project.rs:171)
- `ProjectRoot`: `path: AbsPath` (v2/project.rs:15)
- `ProjectSortKey`: `Position | RecencyAt` (v2/project.rs:39)
- `ProviderSettings` tag=type: `OpenAi | CustomGateway | Bedrock | Gcp` (v2/model_provider.rs:50)
- `ProviderSettingsPatch` tag=type: `CustomGateway | Bedrock | Gcp` (v2/model_provider.rs:95)
- `QueuedSubmission`: `id: String, input: Vec<UserInput>, clientUserMessageId: String, responsesapiClientMetadata: HashMap<String, String>?` (v2/thread.rs:1031)
- `RateLimitReachedType`: `RateLimitReached | WorkspaceOwnerCreditsDepleted | WorkspaceMemberCreditsDepleted | WorkspaceOwnerUsageLimitReached | WorkspaceMemberUsageLimitReached` (v2/account.rs:899)
- `RateLimitResetCredit`: `id: String, resetType: RateLimitResetType, status: RateLimitResetCreditStatus, grantedAt: i64, expiresAt: i64?, title: String?, description: String?` (v2/account.rs:424)
- `RateLimitResetCreditStatus`: `Available | Redeeming | Redeemed | Unknown` (v2/account.rs:453)
- `RateLimitResetCreditsSummary`: `availableCount: i64, credits: Vec<RateLimitResetCredit>?` (v2/account.rs:411)
- `RateLimitResetType`: `CodexRateLimits | Unknown` (v2/account.rs:444)
- `RateLimitSnapshot`: `limitId: String?, limitName: String?, normalModelSlug: String?, primary: RateLimitWindow?, secondary: RateLimitWindow?, credits: CreditsSnapshot?, individualLimit: SpendControlLimitSnapshot?, spendControlReached: bool?, planType: PlanType?, rateLimitReachedType: RateLimitReachedType?` (v2/account.rs:862)
- `RateLimitWindow`: `usedPercent: i32, windowDurationMins: i64?, resetsAt: i64?` (v2/account.rs:950)
- `ReasoningEffortOption`: `reasoningEffort: ReasoningEffort, description: String` (v2/model.rs:214)
- `RemoteControlClient`: `clientId: String, displayName: String?, deviceType: String?, platform: String?, osVersion: String?, deviceModel: String?, appVersion: String?, lastSeenAt: i64?` (v2/remote_control.rs:134)
- `RemoteControlClientsListOrder`: `Asc | Desc` (v2/remote_control.rs:118)
- `RemoteControlConnectionStatus`: `Disabled | Connecting | Connected | Errored` (v2/remote_control.rs:161)
- `RequestHeader`: `name: String, value: String` (v2/config.rs:629)
- `RequestPermissionProfile`: `network: AdditionalNetworkPermissions?, fileSystem: AdditionalFileSystemPermissions?` (v2/permissions.rs:219)
- `ResidencyRequirement`: `Us` (v2/config.rs:895)
- `ResponseUsageMetadata`: `amount: String?, metadata: Json?` (v2/thread.rs:2375)
- `ReviewDelivery`: `Inline` (v2/review.rs:10)
- `ReviewTarget` tag=type: `UncommittedChanges | BaseBranch | Commit | Custom` (v2/review.rs:40)
- `SandboxMode`: `ReadOnly | WorkspaceWrite | DangerFullAccess` (v2/shared.rs:363)
- `SandboxPolicy` tag=type: `DangerFullAccess | ReadOnly | ExternalSandbox | WorkspaceWrite` (v2/permissions.rs:555)
- `SandboxWorkspaceWrite`: `writableRoots: Vec<PathBuf>, networkAccess: bool, excludeTmpdirEnvVar: bool, excludeSlashTmp: bool` (v2/config.rs:149)
- `ScheduledTaskSchedule` tag=type: `Hourly | Daily | Weekdays | Weekly` (v2/plugin.rs:794)
- `ScheduledTaskSummary`: `key: String, name: String, prompt: String, schedule: ScheduledTaskSchedule` (v2/plugin.rs:783)
- `ServerDiagnosticsGauge`: `name: String, value: u64` (v2/diagnostics.rs:33)
- `ServerDiagnosticsProcess`: `id: u32, residentMemoryBytes: u64?, physicalFootprintBytes: u64?` (v2/diagnostics.rs:22)
- `SessionMigration`: `path: PathBuf, cwd: PathBuf, title: String?` (v2/config.rs:969)
- `SessionSource`: `Cli | VsCode | Exec | AppServer | Custom | SubAgent | Unknown` (v2/thread_data.rs:32)
- `SkillDependencies`: `tools: Vec<SkillToolDependency>` (v2/plugin.rs:516)
- `SkillErrorInfo`: `path: PathBuf, message: String` (v2/plugin.rs:545)
- `SkillInterface`: `displayName: String?, shortDescription: String?, iconSmall: AbsPath?, iconLarge: AbsPath?, iconSmallUrl: String?, iconLargeUrl: String?, brandColor: String?, defaultPrompt: String?` (v2/plugin.rs:494)
- `SkillMetadata`: `name: String, description: String, shortDescription: String?, interface: SkillInterface?, dependencies: SkillDependencies?, path: LegacyAppPathString, scope: SkillScope, enabled: bool, pluginId: String?` (v2/plugin.rs:471)
- `SkillMigration`: `name: String` (v2/config.rs:962)
- `SkillScope`: `User | Repo | System | Admin` (v2/plugin.rs:461)
- `SkillSummary`: `name: String, description: String, shortDescription: String?, interface: SkillInterface?, path: LegacyAppPathString?, enabled: bool` (v2/plugin.rs:862)
- `SkillToolDependency`: `type: String, value: String, description: String?, transport: String?, command: String?, url: String?` (v2/plugin.rs:523)
- `SkillsListEntry`: `cwd: PathBuf, skills: Vec<SkillMetadata>, errors: Vec<SkillErrorInfo>` (v2/plugin.rs:553)
- `SortDirection`: `Asc | Desc` (v2/thread.rs:1708)
- `SpendControlLimitSnapshot`: `unit: SpendControlUnit, limit: String, used: String, remainingPercent: i32, resetsAt: i64` (v2/account.rs:990)
- `SubagentMigration`: `name: String` (v2/config.rs:992)
- `TextPosition`: `line: usize, column: usize` (v2/config.rs:1281)
- `TextRange`: `start: TextPosition, end: TextPosition` (v2/config.rs:1291)
- `Thread`: `id: String, environments*: Vec<ThreadEnvironment>?, extra*: ThreadExtra?, sessionId: String, forkedFromId: String?, attachedToThreadId*: String?, parentThreadId: String?, preview: String, ephemeral: bool, section: ThreadSection?, sectionEnteredAt: i64?, projectId: String?, historyMode: ThreadHistoryMode, modelProvider: String, model: String?, reasoningEffort: ReasoningEffort?, createdAt: i64, updatedAt: i64, recencyAt: i64?, status: ThreadStatus, path: PathBuf?, cwd: LegacyAppPathString, cliVersion: String, originator: String?, source: SessionSource, canAcceptDirectInput*: bool?, threadSource: ThreadSource?, agentNickname: String?, agentRole: String?, gitInfo: GitInfo?, name: String?, daybreakEnabled*: bool?, daybreakProgramPropagationEnrolled*: bool?, turns: Vec<Turn>` (v2/thread_data.rs:205)
- `ThreadAttachment`: `id: String, attachmentType: String, identityKey: String, payload: Json, createdAt: i64` (v2/thread_attachment.rs:13)
- `ThreadAttachmentAddOutcome`: `Created | Existing` (v2/thread_attachment.rs:37)
- `ThreadAttachmentOperation`: `Created | Deleted` (v2/thread_attachment.rs:92)
- `ThreadAttachmentOwner`: `threadId: String, archived: bool` (v2/thread_attachment.rs:129)
- `ThreadBackgroundTerminal`: `itemId: String, processId: String, command: String, cwd: LegacyAppPathString, osPid: u32?, cpuPercent: f64?, rssKb: u64?` (v2/thread.rs:1374)
- `ThreadEnvironment`: `environmentId: String, cwd: LegacyAppPathString, runtimeWorkspaceRoots: Vec<LegacyAppPathString>` (v2/environment.rs:14)
- `ThreadExtra`: `` (v2/thread_data.rs:168)
- `ThreadGoal`: `threadId: String, objective: String, status: ThreadGoalStatus, tokenBudget: i64?, tokensUsed: i64, timeUsedSeconds: i64, createdAt: i64, updatedAt: i64` (v2/thread.rs:927)
- `ThreadGoalMutationOrigin`: `User | Automatic` (v2/thread.rs:963)
- `ThreadGuardianAssessment`: `outcome: GuardianAssessmentOutcome, riskLevel: super::GuardianRiskLevel, userAuthorization: super::GuardianUserAuthorization, rationale: String` (v2/thread.rs:1972)
- `ThreadHistoryMode`: `Legacy | Paginated` (v2/thread_data.rs:79)
- `ThreadItem`: `payload: Payload, startedAtMs: i64?, completedAtMs: i64?` (v2/item.rs:262)
- `ThreadItemOutputDeferral`: `commandExecution*: bool, mcpToolCall*: bool` (v2/thread.rs:2133)
- `ThreadItemsListCursor`: `Opaque | Anchor` (v2/thread.rs:2148)
- `ThreadListCwdFilter`: `One | Many` (v2/thread.rs:1663)
- `ThreadMemoryMode`: `Enabled | Disabled` (v2/thread.rs:1251)
- `ThreadMetadataEntry`: `turnId: String, sourceItemId: String?, firstSeenOrdinal: i64, record: ThreadTurnMetadataRecord` (v2/turn_metadata.rs:442)
- `ThreadMetadataGitInfoUpdateParams`: `sha: String?, branch: String?, originUrl: String?` (v2/thread.rs:1169)
- `ThreadPredictionResult` tag=type: `Completed | Failed` (v2/thread_prediction.rs:32)
- `ThreadReadState`: `firstUnread: ThreadUnreadPosition?, revision: String` (v2/thread.rs:2463)
- `ThreadReadStateOperation`: `Read | Unread` (v2/thread.rs:2489)
- `ThreadRealtimeAudioChunk`: `data: String, sampleRate: u32, numChannels: u16, samplesPerChannel: u32?, itemId: String?` (v2/realtime.rs:267)
- `ThreadRealtimeCoverage`: `Unsupported | Pending | Ready` (v2/realtime_history.rs:57)
- `ThreadRealtimeEntry`: `position: u64, item: ThreadRealtimeItem` (v2/realtime_history.rs:66)
- `ThreadRealtimeInitialItem`: `role: ConversationTextRole, text: String` (v2/realtime.rs:394)
- `ThreadRealtimeItem`: `id: String, realtimeSessionId: String, observedAtMs: i64?, content: ThreadRealtimeItemContent` (v2/realtime.rs:25)
- `ThreadRealtimeItemContent`: `RealtimeSessionStarted | Frame | TranscriptSegment | BemItemPromoted | RealtimeSessionClosed | TurnInputAccepted | SessionInputSaved` (v2/realtime.rs:44)
- `ThreadRealtimeOrder`: `ObservedAt | Position` (v2/realtime_history.rs:46)
- `ThreadRealtimeStartTransport` tag=type: `Websocket | Webrtc | ExistingCall` (v2/realtime.rs:403)
- `ThreadResumeInitialTurnsPageParams`: `limit: u32?, sortDirection: SortDirection?, itemsView: TurnItemsView?` (v2/thread.rs:576)
- `ThreadSearchOccurrence`: `turnId: String, itemId: String, snippet: String, snippetMatchRange: ThreadSearchTextRange, turnCursor: String` (v2/thread.rs:1818)
- `ThreadSearchResult`: `thread: Thread, snippet: String` (v2/thread.rs:1735)
- `ThreadSearchSortKey`: `CreatedAt | UpdatedAt | RecencyAt` (v2/thread.rs:1699)
- `ThreadSearchTextRange`: `start: u32, end: u32` (v2/thread.rs:1807)
- `ThreadSection`: `id: String, name: String, appearance: ThreadSectionAppearance?` (v2/thread_data.rs:183)
- `ThreadSectionAppearance`: `icon: String?, color: String?` (v2/thread_data.rs:197)
- `ThreadSettings`: `disabledPluginIds: Vec<String>, cwd: LegacyAppPathString, environments*: Vec<ThreadEnvironment>?, approvalPolicy: AskForApproval, approvalsReviewer: ApprovalsReviewer, sandboxPolicy: SandboxPolicy, activePermissionProfile: ActivePermissionProfile?, model: String, modelProvider: String, serviceTier: String?, effort: ReasoningEffort?, summary: ReasoningSummary?, collaborationMode: CollaborationMode, multiAgentMode*: MultiAgentMode, personality: Personality?` (v2/thread.rs:354)
- `ThreadSortKey`: `CreatedAt | UpdatedAt | RecencyAt | SectionPosition` (v2/thread.rs:1689)
- `ThreadSource`: `User | Subagent | GuardianReview | Feature | MemoryConsolidation` (v2/thread_data.rs:107)
- `ThreadSourceKind`: `Cli | VsCode | Exec | AppServer | SubAgent | SubAgentReview | SubAgentCompact | SubAgentThreadSpawn | SubAgentOther | Unknown` (v2/thread.rs:1671)
- `ThreadStartSource`: `Startup | Clear` (v2/thread.rs:53)
- `ThreadStatus` tag=type: `NotLoaded | Idle | SystemError | Active` (v2/thread.rs:1865)
- `ThreadTimelineEntry`: `Item | Realtime | TurnStarted | TurnCompleted` (v2/thread.rs:2300)
- `ThreadTokenUsage`: `total: TokenUsageBreakdown, last: TokenUsageBreakdown, modelContextWindow: i64?` (v2/thread.rs:2392)
- `ThreadTurnMetadataRecord` tag=type: `FileEdits | ToolCard | McpToolCall | Agent | Command | Reasoning | Commentary | Steer | SteerInlineImage | Attachment | GeneratedImage | WebSearch` (v2/turn_metadata.rs:95)
- `ThreadUnreadPosition` tag=type: `ThreadStart | Turn` (v2/thread.rs:2471)
- `ThreadUnsubscribeStatus`: `NotLoaded | NotSubscribed | Unsubscribed` (v2/thread.rs:847)
- `ThreadUsage`: `threadId: String, estimatedUsageCreditsMicros: i64, estimatedUsageUsdMicros: i64?, nativeUsageUsdMicros: i64?, groups: Vec<ThreadUsageBreakdownGroup>` (v2/thread_usage.rs:11)
- `ThreadUsageBreakdownGroup`: `model: String?, reasoningEffort: String?, speed: String?, estimatedUsageCreditsMicros: i64, netNewInputTokens: i64?, cachedInputTokens: i64?, inputTokens: i64?, outputTokens: i64?, totalTokens: i64?` (v2/thread_usage.rs:24)
- `TokenUsageBreakdown`: `totalTokens: i64, inputTokens: i64, cachedInputTokens: i64, cacheWriteInputTokens: i64, outputTokens: i64, reasoningOutputTokens: i64` (v2/thread.rs:2413)
- `ToolRequestUserInputAnswer`: `answers: Vec<String>` (v2/item.rs:2052)
- `ToolRequestUserInputOption`: `label: String, description: String` (v2/item.rs:1984)
- `ToolRequestUserInputQuestion`: `id: String, header: String, question: String, isOther: bool, isSecret: bool, options: Vec<ToolRequestUserInputOption>?` (v2/item.rs:1993)
- `ToolsV2`: `webSearch: WebSearchToolConfig?` (v2/config.rs:163)
- `Turn`: `id: String, clientTurnId: String?, rootTurnId: String?, items: Vec<Item>, itemsView: TurnItemsView, status: TurnStatus, error: TurnError?, startedAt: i64?, completedAt: i64?, durationMs: i64?` (v2/thread_data.rs:402)
- `TurnEnvironmentParams`: `environmentId: String, cwd: LegacyAppPathString, runtimeWorkspaceRoots: Vec<LegacyAppPathString>?` (v2/turn.rs:104)
- `TurnError`: `message: String, codexErrorInfo: CodexErrorInfo?, additionalDetails: String?, misalignment: MisalignmentErrorDetails?` (v2/thread_data.rs:456)
- `TurnItemsView`: `NotLoaded | Summary | Full` (v2/thread_data.rs:442)
- `TurnPlanStep`: `step: String, status: TurnPlanStepStatus` (v2/turn.rs:655)
- `TurnPlanStepStatus`: `Pending | InProgress | Completed` (v2/turn.rs:663)
- `TurnSettingsUpdateStatus`: `Applied | TargetUnavailable` (v2/turn.rs:93)
- `TurnStatus`: `Completed | Interrupted | Failed | InProgress` (v2/turn.rs:34)
- `TurnToolOutput`: `name: String, namespace: String?, output: FunctionCallOutputBody, retain: bool` (v2/turn.rs:167)
- `TurnsPage`: `data: Vec<Turn>, nextCursor: String?, backwardsCursor: String?` (v2/thread.rs:591)
- `UserInput` tag=type: `Text | Image | LocalImage | Audio | LocalAudio | Skill | Mention` (v2/turn.rs:489)
- `UserVerificationBiometricType`: `Fingerprint` (v2/user_verification.rs:163)
- `UserVerificationProof`: `credentialId: String, signature: String` (v2/user_verification.rs:14)
- `UserVerificationUnavailableReason`: `CredentialMissing | BiometricsUnavailable | ProviderUnavailable` (v2/user_verification.rs:31)
- `WindowsSandboxImplementation`: `Elevated | Unelevated | Mxc` (v2/windows_sandbox.rs:27)
- `WindowsSandboxReadiness`: `Ready | NotConfigured | UpdateRequired` (v2/windows_sandbox.rs:36)
- `WindowsSandboxSetupMode`: `Elevated | Unelevated` (v2/windows_sandbox.rs:19)
- `WorkspaceAnnouncement`: `id: String, message: String, title: String?, buttonLabel: String?` (v2/config.rs:487)
- `WorkspaceMessage`: `messageId: String, messageType: WorkspaceMessageType, messageBody: String, createdAt: i64?, archivedAt: i64?` (v2/account.rs:572)
- `WorkspaceMessageType`: `Headline | Announcement | Unknown` (v2/account.rs:587)
- `WorkspaceRouting`: `chatgptAccountId: String, backendOrigin: String, accountRoutingOverride: AccountRoutingOverride` (v2/account.rs:672)
- `WriteStatus`: `Ok | OkOverridden` (v2/config.rs:351)
