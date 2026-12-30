# The stream-JSON protocol between a host and Claude Code

This is the protocol a host speaks to a `claude` process over stdin and stdout, as this SDK uses it. It is not an official specification: it describes what the SDK relies on, read from the CLI and checked against live runs of Claude Code 2.1.328 to 2.1.346. `DESIGN.md` holds the sources and the reasoning; `src/protocol.rs` holds the typed frames. A host in any language can test itself against these rules with the `claude-sim` binary ([Checking a host](#checking-a-host)).

## Transport

The host starts one process per session:

```
claude --output-format stream-json --input-format stream-json --verbose \
       --await-initialize --replay-user-messages
```

- Each direction is a stream of frames: one JSON object per line, UTF-8, ended by `\n`.
- Every frame has a string `type`.
- The host must tolerate a stdout line that is not JSON or not UTF-8, and a frame `type` it does not know. A tool the CLI started can write to an inherited pipe.
- The CLI exits when its stdin closes. Its exit is the process's, not the end of stdout: a child can hold the pipe open.

## Frames

| Direction | `type` | Purpose |
|---|---|---|
| host → CLI | `control_request` | Ask the CLI to do something: `initialize`, `interrupt`, `set_model`, … |
| host → CLI | `control_response` | Answer a control request the CLI sent |
| host → CLI | `user` | A prompt, or a message appended to the conversation |
| CLI → host | `control_response` | Answer to a host control request |
| CLI → host | `control_request` | Ask the host: `hook_callback`, `can_use_tool`, `mcp_message`, `elicitation`, `request_user_dialog` |
| CLI → host | `control_cancel_request` | Withdraw a control request the CLI sent |
| CLI → host | `system` | Session and task metadata; `subtype` selects the frame (`init`, `compact_boundary`, `task_started`, …) |
| CLI → host | `user` | The echo of a prompt (`isReplay: true`), or tool results |
| CLI → host | `assistant` | A complete assistant message: `text`, `thinking` and `tool_use` blocks |
| CLI → host | `stream_event` | Partial content, with `--include-partial-messages` |
| CLI → host | `result` | The end of a turn |
| CLI → host | `keep_alive` | Process keepalive |

## Session states

```
            initialize request            user frame
 Starting ───────────────────▶ Idle ◀───────────────────▶ Turn
            initialize response      result                 │
                                 │                          │
                                 └──── stdin closes ────────┴──▶ Closed
```

1. **Starting.** With `--await-initialize` the CLI does nothing until the host's first frame, which is a control request with `request.subtype: "initialize"`. It carries the hook matchers, system prompt and the other session-level settings. The CLI answers with a `control_response`.
2. **Idle.** The host may send control requests and `user` frames.
3. **Turn.** The CLI runs one turn at a time. A prompt sent during a turn is queued. The CLI can also start a turn by itself, for example when a background task finishes.
4. **Closed.** The host closes stdin; the CLI finishes and exits.

## Control requests

Both sides use one envelope:

```json
{"type":"control_request","request_id":"req_1","request":{"subtype":"interrupt"}}
{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}
{"type":"control_response","response":{"subtype":"error","request_id":"req_1","error":"…"}}
```

- `request_id` is a non-empty string, unique among the requests its sender has made.
- Each request gets exactly one response, with the same `request_id` and `subtype` `success` or `error`.
- The CLI may withdraw a request it sent with `{"type":"control_cancel_request","request_id":"…"}`, for example a `can_use_tool` whose turn was interrupted. The host stops its handler and need not answer.
- Requests the CLI sends: a `hook_callback` names the `callback_id` the host registered in `initialize` and carries the hook input; the answer is the hook's output. A `can_use_tool` carries `tool_name` and `input`; the answer is `{"behavior":"allow","updatedInput":{…}}` or `{"behavior":"deny","message":"…"}`. An `mcp_message` carries a JSON-RPC message for an in-process server; the answer is `{"mcp_response":{…}}`.

## Turns

A prompt is a `user` frame with a `uuid` the host chooses:

```json
{"type":"user","uuid":"…","message":{"role":"user","content":[{"type":"text","text":"hello"}]},"parent_tool_use_id":null}
```

- The CLI echoes the prompt inside its turn as a `user` frame with `isReplay: true` and the same `uuid`: first for a normal prompt, last for a slash command.
- `set_model` in a conversation under way also gives a `user` frame with `isReplay: true`: `<local-command-stdout>Set model to …</local-command-stdout>`, with `local_command_run: {command, args}` (2.1.358). It is no prompt and no turn follows; `IncomingPrompt` leaves it out.
- A turn ends with one `result` frame. `subtype` is `success` or `error_*`; `is_error` is set for a failed turn, including a failed API call reported as `success`.
- `result.user_message_uuids` lists the prompts the turn answered. It holds several when the CLI merged prompts sent close together into one turn.
- A `result` with an `origin` field ends a turn the CLI started itself. It answers no prompt.
- A prompt the CLI refuses before running it (for example over the budget) gets a `result` that lists it, and no echo.
- A prompt cancelled while queued gets neither an echo nor a `result`. The CLI sends `{"type":"command_lifecycle","state":"cancelled","command_uuid":"…"}`.
- A `user` frame with `shouldQuery: false` is appended to the conversation without a turn. The CLI answers it with a `result` whose `num_turns` is 0.
- The `interrupt` control request ends the running turn with an `error_during_execution` result. With `cancel_queued: true` it also drops the queued prompts and lists them in `cancelled`; with `for_user_message_uuids` it acts only when one of those prompts is running. `cancel_async_message` drops one queued prompt and answers `{"cancelled": true}` when it did.
- An echo whose `uuid` the host did not send is a prompt from elsewhere: a message from another session (`origin: {"kind":"peer","from","name","fromMode","body","msg_id"}`, text wrapped in `<cross-session-message from= from-name= from-mode=>`), Remote Control, or a wakeup (`wakeup_source`). Its turn's `result` has the same `origin`.
- A peer message from a session in another permission mode is held first: `{"type":"system","subtype":"peer_message_hold","state":"held","message_uuid","lane","from","from_name","cause","hold_id","can_deliver","always_scope"}`. The host answers with the control request `decide_held_peer_message` (`hold_id`, `decision` `deliver` or `drop`, optional `always`), whose response has `outcome` (`delivered`, `waiting`, `denied`, `refused`, `dropped`, `not-decidable`, `gone`) and `always_deliver`. The CLI then sends `peer_message_hold` with `state` `released` or `dropped`. `set_peer_delivery` (`shows_held_messages`, `session`, `account`) sets standing rules. Older CLIs answer both with an error.
- `system` frames carry the `session_id`. The first one arrives with the first turn, and `/clear` starts a new id.

## Rules for the host

The simulator checks these on what the host writes. The rule names appear in its report.

| Rule | A host must |
|---|---|
| `frame-json` | Write one JSON object with a string `type` per line |
| `initialize-first` | Send the `initialize` control request as its first frame |
| `initialize-once` | Send `initialize` only once per process |
| `request-id` | Give every control request a non-empty string `request_id` it has not used before |
| `request-subtype` | Give every control request a string `request.subtype` |
| `response-subtype` | Answer with `response.subtype` `success` or `error` |
| `response-match` | Answer only requests the CLI sent and has not withdrawn, once each |
| `request-answered` | Not close stdin while a request from the CLI is waiting for its answer |
| `user-shape` | Send prompts with `message.role` `user` and a string or array `content` |
| `user-uuid` | Give prompts a string `uuid` it has not used before, when it gives one |

`request-answered` also fires when a host shuts down in the middle of a turn, which can be deliberate. Read it as a note that the CLI was left waiting.

## Dictation

Dictation is **not part of the stream-JSON protocol**. The CLI answers a host's `/voice` with "/voice isn't available in this environment." and lists no capability or control request for it (2.1.358). The SDK's `dictation` feature talks to the service the CLI uses. That service is private and unsupported: Anthropic does not document it and can change it at any time. This section was read from Claude Code and Claude Desktop and checked against the live service on 2026-12-30.

```
GET wss://api.anthropic.com/api/ws/speech_to_text/voice_stream
    ?encoding=linear16&sample_rate=16000&channels=1&language=vi&forward_interims=typed
Authorization: Bearer <claude.ai OAuth access token>
```

A token the service does not accept gets HTTP 401 with the API's usual error JSON.

| Direction | Frame | Meaning |
|---|---|---|
| to service | binary | Signed 16-bit little-endian PCM, no WAV header. Sending faster than real time works |
| to service | `{"type":"KeepAlive"}` | Sent by the SDK after 5 seconds without audio. A 25 second pause was survived this way |
| to service | `{"type":"CloseStream"}` | No more audio; the service returns the remaining text |
| from service | `{"type":"TranscriptInterim","data"}` | All text since the last endpoint, may still change |
| from service | `{"type":"TranscriptText","data"}` | The same, settled |
| from service | `{"type":"TranscriptEndpoint"}` | The text so far is final |
| from service | `{"type":"TranscriptStreamEnd","outcome","complete"}` | Last frame. `outcome` was `ok`, or `empty` for silence. The service then closes with code 1000 |
| from service | `{"type":"TranscriptError","error_code"}` | Known from the clients' code, not seen live |

- `forward_interims=typed` gives the frames above. With `forward_interims=true` interim text also arrives as `TranscriptText`, and without the parameter only the final text arrives.
- `language` did not restrict recognition: Vietnamese sent as `en` and English sent as `vi` were both transcribed in the language spoken, and `xx` was accepted.
- In every run the service sent one endpoint, after `CloseStream`, even across pauses of 2 and 25 seconds in the speech.

## Checking a host

Build the simulator and point the harness at it instead of `claude`:

```sh
cargo build --features simulator --bin claude-sim
export CLAUDE_SIM_SCRIPT="$PWD/examples/sim_script.json"   # what the fake CLI does
export CLAUDE_SIM_REPORT="$PWD/target/sim-report.json"     # what the host did
export CLAUDE_SIM_STRICT=1                                 # exit code 3 on a violation
```

The script lists one turn per prompt. Each step is one of `text`, `emit` (a frame as written), `raw` (a line as written), `request` (a control request the host must answer), `delay_ms`, `result`, or `fault` (`hang`, `stall`, `garbage`, `partial`, `{"exit": code}`, `{"oversize": bytes}`). In emitted frames the strings `$uuid`, `$session_id` and `$prompt` stand for the prompt's uuid, the session id and the prompt's text. Without a script the simulator answers each prompt with its own text.

The report holds the prompts received, the host's answer to each scripted request, the subtypes of the host's control requests, each start of the process with its `--resume` id, and every violation. The simulator plays only what the script says: it runs no model and no tools, and it ignores CLI flags other than `--version` and `--resume`.
