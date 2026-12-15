Raw stdout frames captured from claude 2.1.347 (stream-json, `--replay-user-messages`), 2026-12-15.
A test session received a cross-session message from another Claude Code session over its socket.
`init`, `commands_changed` and `rate_limit_event` frames and bulky `result` usage maps are dropped; everything else is verbatim.
- direct.jsonl: sender and receiver in the same permission mode: no hold.
- held_then_delivered.jsonl: mode mismatch -> held; `decide_held_peer_message deliver` -> released, echo, result.
- held_then_dropped.jsonl: held; `drop` -> state dropped, outcome denied; then an unknown hold_id -> outcome gone.
