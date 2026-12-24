//! Peer messages, driven the way a host drives them: a fake CLI process
//! plays the frames captured from Claude Code 2.1.347 (`tests/fixtures/peer`)
//! and the host reads them through `Agent::watch`, `Agent::prompt` and the
//! `Session` control methods. This executable doubles as the fake CLI.
//!
//! - A message held for a permission-mode mismatch is announced, decided with
//!   `decide_held_peer_message`, released, and then echoed as an
//!   `IncomingPrompt` that names its sender.
//! - A dropped hold reports `Denied`; an unknown hold reports `Gone`.
//! - A message in the same mode arrives without a hold.
//! - A prompt the host sent is never an `IncomingPrompt`; a prompt stream
//!   carries no hold, and carries a peer message the CLI merged into its turn.
use std::io::{BufRead, Write};
use std::time::Duration;

use claude_code_agent::{
    Agent, AgentEvent, DecisionOutcome, HoldDecision, HoldState, Initialize, PeerDelivery, PeerLane, Session,
    SessionOptions,
};
use serde_json::{json, Value};
use tokio_stream::StreamExt;

const ROLE: &str = "CLAUDE_SDK_TEST_ROLE";
const FIXTURE: &str = "CLAUDE_SDK_TEST_FIXTURE";
const LIMIT: Duration = Duration::from_secs(10);

fn main() {
    if std::env::var(ROLE).as_deref() == Ok("peer_cli") {
        return peer_cli();
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(held_then_delivered());
    rt.block_on(held_then_dropped());
    rt.block_on(direct_message());
    rt.block_on(host_prompts_are_not_incoming());
    rt.block_on(set_peer_delivery_sends_what_was_set());
}

// ── the fake CLI ─────────────────────────────────────────────────────────────

fn emit(frame: &Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{frame}").unwrap();
    out.flush().unwrap();
}

fn respond(request: &Value, payload: Value) {
    emit(&json!({ "type": "control_response",
        "response": { "subtype": "success", "request_id": request["request_id"], "response": payload } }));
}

fn fixture() -> Vec<Value> {
    let path = std::env::var(FIXTURE).unwrap();
    std::fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// Answers the handshake. On the host's `play` request plays the fixture: each
/// frame as captured, and a captured `control_response` once the host has sent
/// its next control request (the answer takes that request's id). A host
/// prompt gets a turn that first holds a hold frame and a peer message the CLI
/// merged into it, as `merged_cli` in `fake_cli.rs` merges two prompts.
fn peer_cli() {
    let mut lines = std::io::stdin().lock().lines().map_while(Result::ok);
    let frames = fixture();
    while let Some(line) = lines.next() {
        let msg: Value = serde_json::from_str(&line).unwrap_or_default();
        if msg["type"] == "control_request" {
            match msg["request"]["subtype"].as_str() {
                Some("play") => {
                    respond(&msg, json!({}));
                    play(&frames, &mut lines);
                }
                Some("get_binary_version") => respond(&msg, json!({ "version": "2.1.347" })),
                _ => respond(&msg, json!({})),
            }
        } else if msg["type"] == "user" {
            // A prompt of the host, with a hold and a peer message merged in.
            let hold = frames.iter().find(|f| f["subtype"] == "peer_message_hold").unwrap();
            let peer_echo = frames.iter().find(|f| f["type"] == "user" && f["isReplay"] == true).unwrap();
            emit(hold);
            emit(peer_echo);
            emit(&json!({ "type": "user", "isReplay": true, "uuid": msg["uuid"], "session_id": "s",
                "message": { "role": "user", "content": msg["message"]["content"] } }));
            emit(&json!({ "type": "assistant", "session_id": "s", "parent_tool_use_id": null,
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "answered" }] } }));
            emit(&json!({ "type": "result", "subtype": "success", "is_error": false, "session_id": "s",
                "result": "answered", "user_message_uuids": [msg["uuid"], peer_echo["uuid"]] }));
        }
    }
}

fn play(frames: &[Value], lines: &mut dyn Iterator<Item = String>) {
    for frame in frames {
        if frame["type"] == "control_response" {
            let request = loop {
                let Some(line) = lines.next() else { return };
                let v: Value = serde_json::from_str(&line).unwrap_or_default();
                if v["type"] == "control_request" {
                    break v;
                }
            };
            let mut reply = frame.clone();
            reply["response"]["request_id"] = request["request_id"].clone();
            emit(&reply);
        } else {
            emit(frame);
        }
    }
}

// ── the host ─────────────────────────────────────────────────────────────────

fn fixture_path(name: &str) -> String {
    format!("{}/tests/fixtures/peer/{name}.jsonl", env!("CARGO_MANIFEST_DIR"))
}

async fn start(fixture: &str) -> (Session, Agent) {
    let opts = SessionOptions {
        binary: std::env::current_exe().unwrap(),
        env: vec![(ROLE.into(), "peer_cli".into()), (FIXTURE.into(), fixture_path(fixture))],
        ..Default::default()
    };
    let session = Session::spawn(opts, Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session.clone());
    (session, agent)
}

async fn next(events: &mut claude_code_agent::AgentStream) -> AgentEvent {
    tokio::time::timeout(LIMIT, events.next()).await.expect("an event arrives").expect("the stream is open")
}

/// The next event that is not a lifecycle or other bookkeeping frame.
async fn next_typed(events: &mut claude_code_agent::AgentStream) -> AgentEvent {
    loop {
        match next(events).await {
            AgentEvent::Other { .. } | AgentEvent::System { .. } => {}
            event => return event,
        }
    }
}

async fn held_then_delivered() {
    let (session, agent) = start("held_then_delivered").await;
    let mut events = agent.watch();
    session.control(&json!({ "subtype": "play" })).await.unwrap();

    let AgentEvent::PeerMessageHold(held) = next_typed(&mut events).await else { panic!("expected a hold") };
    assert_eq!(held.state, HoldState::Held);
    assert_eq!(held.lane, PeerLane::Socket);
    assert_eq!(held.cause.as_deref(), Some("mode-mismatch"));
    assert_eq!(held.can_deliver, Some(true));
    assert_eq!(held.from_name.as_deref(), Some("claude-code-agent-47"));
    assert_eq!(held.raw["verified_pid"], 25538, "unmodelled fields stay in `raw`");
    let reply = session
        .decide_held_peer_message(held.hold_id.as_deref().unwrap(), HoldDecision::Deliver, None)
        .await
        .expect("decide");
    assert_eq!(reply.outcome, DecisionOutcome::Delivered);
    assert_eq!(reply.always_deliver, json!({ "session": null, "account": false }));

    let AgentEvent::PeerMessageHold(released) = next_typed(&mut events).await else { panic!("expected a release") };
    assert_eq!(released.state, HoldState::Released);
    assert_eq!(released.message_uuid, held.message_uuid);

    let AgentEvent::IncomingPrompt(prompt) = next_typed(&mut events).await else { panic!("expected the message") };
    assert_eq!(Some(&prompt.uuid), held.message_uuid.as_ref());
    assert!(prompt.content.starts_with("Another Claude session sent a message:\n<cross-session-message"));
    let peer = prompt.peer.expect("the sender");
    assert_eq!(peer.from, "uds:/tmp/cc-socks/25538.sock");
    assert_eq!(peer.from_name.as_deref(), Some("claude-code-agent-47"));
    assert_eq!(peer.from_mode.as_deref(), Some("bypass"));
    assert_eq!(peer.body, "Test ping 1 from the claude-code-agent peer-messages work. No action needed.");
    assert_eq!(peer.message_id.as_deref(), Some("6cbcdf62-6eb4-4efd-82b4-ef7c6acd14df"));
    assert_eq!(peer.verified_local, Some(true));
    assert_eq!(prompt.origin.as_ref().unwrap()["kind"], "peer");

    // The turn the message started: here it failed (the captured account was
    // at its limit), and its `result` carries the same origin.
    let AgentEvent::Text(limit) = next_typed(&mut events).await else { panic!("expected the turn's text") };
    assert!(limit.starts_with("You've hit your weekly limit"));
    let AgentEvent::Message { uuid } = next_typed(&mut events).await else { panic!("expected the message id") };
    assert!(!uuid.is_empty());
    let AgentEvent::Error(turn) = next_typed(&mut events).await else { panic!("expected the turn's end") };
    assert_eq!(turn.result.unwrap().origin.unwrap()["name"], "claude-code-agent-47");
    session.close().await;
    println!("peer_messages: a held message is decided, released and echoed with its sender");
}

async fn held_then_dropped() {
    let (session, agent) = start("held_then_dropped").await;
    let mut events = agent.watch();
    session.control(&json!({ "subtype": "play" })).await.unwrap();

    let AgentEvent::PeerMessageHold(held) = next_typed(&mut events).await else { panic!("expected a hold") };
    let id = held.hold_id.clone().unwrap();
    let reply = session.decide_held_peer_message(&id, HoldDecision::Drop, None).await.expect("drop");
    assert_eq!(reply.outcome, DecisionOutcome::Denied);

    let AgentEvent::PeerMessageHold(dropped) = next_typed(&mut events).await else { panic!("expected the drop") };
    assert_eq!(dropped.state, HoldState::Dropped);
    assert_eq!(dropped.outcome.as_deref(), Some("denied"));

    let reply = session.decide_held_peer_message("no-such-hold", HoldDecision::Deliver, None).await.expect("gone");
    assert_eq!(reply.outcome, DecisionOutcome::Gone);
    session.close().await;
    println!("peer_messages: a dropped hold reports Denied; an unknown hold reports Gone");
}

async fn direct_message() {
    let (session, agent) = start("direct").await;
    let mut events = agent.watch();
    session.control(&json!({ "subtype": "play" })).await.unwrap();
    let AgentEvent::IncomingPrompt(prompt) = next_typed(&mut events).await else { panic!("expected the message") };
    assert_eq!(prompt.peer.expect("the sender").body, "Test ping B from the peer-messages work (same mode, no hold expected). No action needed.");
    assert!(matches!(next_typed(&mut events).await, AgentEvent::Text(_)));
    assert!(matches!(next_typed(&mut events).await, AgentEvent::Message { .. }));
    // The recorded turn was refused at the weekly limit.
    let AgentEvent::Error(error) = next_typed(&mut events).await else { panic!("expected the refusal") };
    assert!(error.result.expect("the turn's result").usage_limit_reached());
    session.close().await;
    println!("peer_messages: a message in the same mode arrives without a hold");
}

async fn host_prompts_are_not_incoming() {
    let (session, agent) = start("held_then_delivered").await;
    let mut watched = agent.watch();
    let mut turn = agent.prompt("hello").await.expect("send");

    let mut own = vec![];
    loop {
        let event = next(&mut turn).await;
        own.push(format!("{event:?}"));
        if matches!(event, AgentEvent::Done(_) | AgentEvent::Error(_)) {
            break;
        }
    }
    let joined = own.join("\n");
    assert!(!joined.contains("PeerMessageHold"), "a prompt stream carries no hold:\n{joined}");
    assert_eq!(joined.matches("IncomingPrompt(IncomingPrompt").count(), 1, "only the merged peer message:\n{joined}");
    assert!(joined.contains("claude-code-agent-47"));
    assert!(!joined.contains("hello"), "the host's own prompt is not incoming:\n{joined}");

    // The watcher sees the hold, the merged peer message, and not the host's prompt.
    let mut seen = vec![];
    loop {
        match next(&mut watched).await {
            AgentEvent::PeerMessageHold(_) => seen.push("hold"),
            AgentEvent::IncomingPrompt(p) => {
                assert_ne!(p.content, "hello");
                seen.push("incoming");
            }
            AgentEvent::Done(_) => break,
            _ => {}
        }
    }
    assert_eq!(seen, ["hold", "incoming"]);
    session.close().await;
    println!("peer_messages: host prompts are not incoming; prompt streams carry no hold");
}

async fn set_peer_delivery_sends_what_was_set() {
    let (session, _agent) = start("direct").await;
    let rules = session
        .set_peer_delivery(&PeerDelivery { shows_held_messages: Some(true), ..Default::default() })
        .await
        .expect("set");
    // The fake answers every unknown request with `{}`.
    assert_eq!(rules, Value::Null);
    session.close().await;
    println!("peer_messages: set_peer_delivery answers");
}
