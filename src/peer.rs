//! Prompts the host did not send, and messages from other Claude Code
//! sessions.
//!
//! A turn can start from a prompt that came from somewhere else than the
//! host: another session on this machine (`SendMessage`, over the CLI's
//! socket), Remote Control, or a loop or schedule wakeup. The CLI echoes such
//! a prompt as a `user` frame with `isReplay: true` and a `uuid` the host
//! never sent. [`IncomingPrompt`] is that echo. When another session sent it,
//! [`IncomingPrompt::peer`] says who.
//!
//! The CLI may also hold a peer message until the user approves it
//! (`system`/`peer_message_hold`, [`PeerMessageHold`]). The host answers with
//! `Session::decide_held_peer_message` and sets standing rules with
//! `Session::set_peer_delivery`.
//!
//! Frames read from Claude Code 2.1.347; see `PROTOCOL.md`.
use serde_json::{json, Value};

use crate::protocol::{InboundUserMessage, SystemMessage};

/// A message another Claude Code session sent.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PeerMessage {
    /// Sender address, e.g. `uds:/tmp/cc-socks/25538.sock`. Reply with it as
    /// `SendMessage`'s `to`.
    pub from: String,
    /// The sender's session name.
    pub from_name: Option<String>,
    /// The sender's permission mode (`from-mode`: `default`, `bypass`, …).
    pub from_mode: Option<String>,
    /// What the sender wrote, without the envelope the model sees.
    pub body: String,
    /// The sender's id for the message (`origin.msg_id`).
    pub message_id: Option<String>,
    /// The CLI checked the sender's process on this machine
    /// (`origin.verifiedLocal`). `None` when the CLI did not say.
    pub verified_local: Option<bool>,
}

/// A prompt the host did not send, as the CLI echoed it when its turn began.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct IncomingPrompt {
    /// The prompt's uuid. For a peer message it is the `message_uuid` of the
    /// `peer_message_hold` frames about it.
    pub uuid: String,
    /// The text the model sees. For a peer message that is the whole wrapped
    /// text: a preface, the `<cross-session-message>` envelope and the
    /// CLI's instructions to the model. Use `peer.body` for the sender's
    /// words.
    pub content: String,
    /// Set when another Claude Code session sent it.
    pub peer: Option<PeerMessage>,
    /// `loop_wakeup` or `schedule_wakeup` when a wakeup started the turn.
    pub wakeup_source: Option<String>,
    /// The frame's `origin` object verbatim (`{"kind":"peer",…}`), for
    /// kinds this SDK does not model.
    pub origin: Option<Value>,
}

impl IncomingPrompt {
    /// The prompt behind `frame`, if it is one: an echo (`isReplay`) of the
    /// main thread that the host did not send. A prompt sent with
    /// `Agent::prompt` or `Session::send_prompt` is never one.
    pub(crate) fn from_frame(frame: &InboundUserMessage) -> Option<Self> {
        if frame.is_replay != Some(true)
            || frame.host_sent
            || frame.parent_tool_use_id.is_some()
            || frame.is_command_output()
        {
            return None;
        }
        let content = frame.text();
        let origin = frame.origin.clone().filter(|o| !o.is_null());
        let peer = peer_message(origin.as_ref(), &content);
        Some(Self { uuid: frame.uuid.clone()?, content, peer, wakeup_source: frame.wakeup_source.clone(), origin })
    }
}

/// The sender, from `origin` when `kind` is `peer`, otherwise from the
/// `<cross-session-message>` envelope in the text.
fn peer_message(origin: Option<&Value>, content: &str) -> Option<PeerMessage> {
    let field = |o: &Value, k: &str| o.get(k).and_then(Value::as_str).map(str::to_owned);
    if let Some(o) = origin.filter(|o| o.get("kind").and_then(Value::as_str) == Some("peer")) {
        let envelope = envelope(content);
        return Some(PeerMessage {
            from: field(o, "from").or_else(|| envelope.as_ref().map(|e| e.from.clone()))?,
            from_name: field(o, "name").or_else(|| envelope.as_ref().and_then(|e| e.from_name.clone())),
            from_mode: field(o, "fromMode").or_else(|| envelope.as_ref().and_then(|e| e.from_mode.clone())),
            body: field(o, "body").or_else(|| envelope.map(|e| e.body)).unwrap_or_default(),
            message_id: field(o, "msg_id"),
            verified_local: o.get("verifiedLocal").and_then(Value::as_bool),
        });
    }
    envelope(content)
}

const OPEN: &str = "<cross-session-message";
const CLOSE: &str = "</cross-session-message>";

/// Parse the first `<cross-session-message from="…" from-name="…"
/// from-mode="…">body</cross-session-message>` of `text`.
fn envelope(text: &str) -> Option<PeerMessage> {
    let start = text.find(OPEN)? + OPEN.len();
    // Attribute values are quoted and may hold `>`; find the tag's end
    // outside quotes.
    let mut quoted = false;
    let tag_end = text[start..].char_indices().find_map(|(i, c)| match c {
        '"' => {
            quoted = !quoted;
            None
        }
        '>' if !quoted => Some(i),
        _ => None,
    })?;
    let attrs = &text[start..start + tag_end];
    let rest = &text[start + tag_end + 1..];
    let body = rest.find(CLOSE).map_or(rest, |end| &rest[..end]);
    let body = body.strip_prefix('\n').unwrap_or(body);
    let body = body.strip_suffix('\n').unwrap_or(body);
    Some(PeerMessage {
        from: attr(attrs, "from")?,
        from_name: attr(attrs, "from-name"),
        from_mode: attr(attrs, "from-mode"),
        body: body.to_owned(),
        message_id: None,
        verified_local: None,
    })
}

/// The value of `name="…"` in a tag's attributes (not `from-name` for `from`).
fn attr(attrs: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let mut from = 0;
    while let Some(i) = attrs[from..].find(&needle) {
        let at = from + i;
        let boundary = attrs[..at].chars().next_back().is_none_or(char::is_whitespace);
        let value = at + needle.len();
        if boundary {
            let end = attrs[value..].find('"')?;
            return Some(attrs[value..value + end].to_owned());
        }
        from = value;
    }
    None
}

/// Where a peer message arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PeerLane {
    /// The cross-session socket: another session on this machine.
    Socket,
    /// Remote Control.
    Bridge,
    /// The host's own stdin.
    Stdin,
    /// A lane this SDK does not know.
    Other(String),
}

/// What happened to a held peer message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HoldState {
    /// Waiting for a decision.
    Held,
    /// Let through; it will reach the model.
    Released,
    /// Refused or expired; it never reaches the model.
    Dropped,
    /// A state this SDK does not know.
    Other(String),
}

/// `system`/`peer_message_hold`: the CLI holds, releases or drops a message
/// another session (or Remote Control) sent.
///
/// A held message is delivered or dropped with
/// `Session::decide_held_peer_message(hold_id, …)`. When a message is let
/// through, a [`IncomingPrompt`] follows with `uuid == message_uuid`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PeerMessageHold {
    /// Held, released or dropped.
    pub state: HoldState,
    /// The message's uuid: the `IncomingPrompt::uuid` it gets once delivered.
    pub message_uuid: Option<String>,
    /// Where it arrived.
    pub lane: PeerLane,
    /// Sender address.
    pub from: String,
    /// Sender session name.
    pub from_name: Option<String>,
    /// Why it is held: `mode-mismatch`, `no-mode-asserted`, `mode-unknown`,
    /// `explicit-setting`, `managed-setting`, `repo-setting`,
    /// `invalid-setting` or `bypass-default`.
    pub cause: Option<String>,
    /// How a dropped message ended: `expired`, `refused`, `dropped`,
    /// `discarded` or `denied` (the user's drop).
    pub outcome: Option<String>,
    /// Why it was refused: `rate-limited`, `duplicate`, `hop-loop`,
    /// `hop-runaway`, `queue-full` or `unverified`.
    pub reason: Option<String>,
    /// Pass to `Session::decide_held_peer_message`.
    pub hold_id: Option<String>,
    /// Whether the host may deliver it (`false`: the policy forbids it).
    pub can_deliver: Option<bool>,
    /// `mine` or `anyone`: the widest "always deliver" rule offered.
    pub always_scope: Option<String>,
    /// The whole frame, for fields this SDK does not model
    /// (`session_class`, `verified_pid`, the `set_peer_delivery` preview, …).
    pub raw: Value,
}

impl PeerMessageHold {
    /// The hold behind a `system` frame; `None` for another subtype.
    pub(crate) fn from_frame(frame: &SystemMessage) -> Option<Self> {
        if frame.subtype != "peer_message_hold" {
            return None;
        }
        let raw = serde_json::to_value(frame).ok()?;
        let text = |k: &str| frame.extra.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            state: match text("state").as_deref() {
                Some("held") => HoldState::Held,
                Some("released") => HoldState::Released,
                Some("dropped") => HoldState::Dropped,
                other => HoldState::Other(other.unwrap_or_default().to_owned()),
            },
            message_uuid: text("message_uuid"),
            lane: match text("lane").as_deref() {
                Some("socket") => PeerLane::Socket,
                Some("bridge") => PeerLane::Bridge,
                Some("stdin") => PeerLane::Stdin,
                other => PeerLane::Other(other.unwrap_or_default().to_owned()),
            },
            from: text("from").unwrap_or_default(),
            from_name: text("from_name"),
            cause: text("cause"),
            outcome: text("outcome"),
            reason: text("reason"),
            hold_id: text("hold_id"),
            can_deliver: frame.extra.get("can_deliver").and_then(Value::as_bool),
            always_scope: text("always_scope"),
            raw,
        })
    }
}

/// The host's decision on a held message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldDecision {
    /// Let it reach the model.
    Deliver,
    /// Refuse it (the sender is told it was denied).
    Drop,
}

impl HoldDecision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Deliver => "deliver",
            Self::Drop => "drop",
        }
    }
}

/// Whose messages a standing "always deliver" rule covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryScope {
    /// The user's own sessions.
    Mine,
    /// Any session.
    Anyone,
}

impl DeliveryScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mine => "mine",
            Self::Anyone => "anyone",
        }
    }
}

/// The mode the rule is made in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleMadeIn {
    /// A session that asks its user for permission.
    Prompting,
    /// A session in bypass mode.
    Bypass,
}

impl RuleMadeIn {
    fn as_str(self) -> &'static str {
        match self {
            Self::Prompting => "prompting",
            Self::Bypass => "bypass",
        }
    }
}

/// A standing rule made with a decision: from now on deliver without asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlwaysDeliver {
    /// Whose messages.
    pub scope: DeliveryScope,
    /// The mode the rule is made in.
    pub made_in: RuleMadeIn,
}

/// The CLI's answer to `decide_held_peer_message`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum DecisionOutcome {
    /// The message was let through.
    Delivered,
    /// Still waiting: more is needed before it can be delivered.
    Waiting,
    /// Dropped by the user's decision (the reply to [`HoldDecision::Drop`]).
    Denied,
    /// The policy refuses delivery.
    Refused,
    /// Already dropped.
    Dropped,
    /// The hold cannot be decided by the host.
    NotDecidable,
    /// No such hold: decided already, expired or never existed.
    Gone,
    /// An outcome this SDK does not know.
    Other(String),
}

/// The reply to `decide_held_peer_message`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DecisionReply {
    /// What happened.
    pub outcome: DecisionOutcome,
    /// The standing rules now in force, as the CLI reports them
    /// (`{"session":…,"account":bool}`).
    pub always_deliver: Value,
}

impl DecisionReply {
    pub(crate) fn from_response(v: &Value) -> Self {
        let outcome = match v.get("outcome").and_then(Value::as_str) {
            Some("delivered") => DecisionOutcome::Delivered,
            Some("waiting") => DecisionOutcome::Waiting,
            Some("denied") => DecisionOutcome::Denied,
            Some("refused") => DecisionOutcome::Refused,
            Some("dropped") => DecisionOutcome::Dropped,
            Some("not-decidable") => DecisionOutcome::NotDecidable,
            Some("gone") => DecisionOutcome::Gone,
            other => DecisionOutcome::Other(other.unwrap_or_default().to_owned()),
        };
        Self { outcome, always_deliver: v.get("always_deliver").cloned().unwrap_or(Value::Null) }
    }
}

pub(crate) fn decide_request(hold_id: &str, decision: HoldDecision, always: Option<AlwaysDeliver>) -> Value {
    let mut req = json!({ "subtype": "decide_held_peer_message", "hold_id": hold_id, "decision": decision.as_str() });
    if let Some(a) = always {
        req["always"] = json!({ "scope": a.scope.as_str(), "made_in": a.made_in.as_str() });
    }
    req
}

/// A standing rule for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRule {
    /// Whose messages.
    pub scope: DeliveryScope,
    /// The mode the rule is made in.
    pub made_in: RuleMadeIn,
    /// The session the rule is for.
    pub session_id: String,
}

/// Arguments of `set_peer_delivery`. A field left `None` is not sent, so the
/// CLI keeps that setting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerDelivery {
    /// Whether the CLI announces held messages (`peer_message_hold` frames
    /// with `state: held`) to the host so the host can ask its user.
    pub shows_held_messages: Option<bool>,
    /// `Some(Some(rule))` sets the session's rule; `Some(None)` clears it.
    pub session: Option<Option<SessionRule>>,
    /// Deliver messages from the account's own sessions without asking.
    pub account: Option<bool>,
}

impl PeerDelivery {
    pub(crate) fn request(&self) -> Value {
        let mut req = json!({ "subtype": "set_peer_delivery" });
        if let Some(v) = self.shows_held_messages {
            req["shows_held_messages"] = v.into();
        }
        match &self.session {
            None => {}
            Some(None) => req["session"] = Value::Null,
            Some(Some(r)) => {
                req["session"] = json!({
                    "scope": r.scope.as_str(), "made_in": r.made_in.as_str(), "session_id": r.session_id,
                });
            }
        }
        if let Some(v) = self.account {
            req["account"] = v.into();
        }
        req
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const WRAPPED: &str = "Another Claude session sent a message:\n<cross-session-message from=\"uds:/tmp/cc-socks/1.sock\" from-name=\"a>b\" from-mode=\"bypass\">\nline one\nline two\n</cross-session-message>\n\nThis came from another Claude session.";

    #[test]
    fn envelope_gives_the_sender_and_the_unwrapped_body() {
        let m = envelope(WRAPPED).expect("envelope");
        assert_eq!(m.from, "uds:/tmp/cc-socks/1.sock");
        assert_eq!(m.from_name.as_deref(), Some("a>b"));
        assert_eq!(m.from_mode.as_deref(), Some("bypass"));
        assert_eq!(m.body, "line one\nline two");
    }

    #[test]
    fn envelope_without_a_name_and_text_without_an_envelope() {
        let m = envelope("<cross-session-message from=\"x\">\nhi\n</cross-session-message>").expect("envelope");
        assert_eq!((m.from.as_str(), m.from_name, m.from_mode, m.body.as_str()), ("x", None, None, "hi"));
        assert_eq!(envelope("plain prompt"), None);
        // `from-name` is not `from`.
        assert_eq!(envelope("<cross-session-message from-name=\"n\">\nb\n</cross-session-message>"), None);
    }

    fn frame(extra: Value) -> InboundUserMessage {
        let mut f = json!({ "type": "user", "isReplay": true, "uuid": "u1", "message": { "role": "user", "content": [
            { "type": "text", "text": "wake up" }] } });
        f.as_object_mut().expect("object").extend(extra.as_object().expect("object").clone());
        serde_json::from_value(f).expect("frame")
    }

    #[test]
    fn only_echoes_the_host_did_not_send_are_incoming() {
        // A wakeup: no origin, no envelope.
        let p = IncomingPrompt::from_frame(&frame(json!({ "wakeup_source": "loop_wakeup" }))).expect("incoming");
        assert_eq!((p.content.as_str(), p.peer, p.wakeup_source.as_deref()), ("wake up", None, Some("loop_wakeup")));
        // Remote Control or anything else foreign: incoming, no sender.
        assert_eq!(IncomingPrompt::from_frame(&frame(json!({}))).expect("incoming").peer, None);
        // What `set_model` printed, as Claude Code 2.1.358 echoes it: no turn follows.
        let printed = json!({
            "message": { "role": "user", "content": "<local-command-stdout>Set model to `sonnet`</local-command-stdout>" },
            "local_command_run": { "command": "model", "args": "sonnet" },
        });
        assert_eq!(IncomingPrompt::from_frame(&frame(printed)), None);
        // Not an echo, a subagent's, or the host's own.
        assert_eq!(IncomingPrompt::from_frame(&frame(json!({ "isReplay": false }))), None);
        assert_eq!(IncomingPrompt::from_frame(&frame(json!({ "parent_tool_use_id": "t" }))), None);
        let mut own = frame(json!({}));
        own.host_sent = true;
        assert_eq!(IncomingPrompt::from_frame(&own), None);
    }

    #[test]
    fn requests_carry_only_what_was_set() {
        assert_eq!(
            decide_request("h", HoldDecision::Deliver, Some(AlwaysDeliver { scope: DeliveryScope::Mine, made_in: RuleMadeIn::Bypass })),
            json!({"subtype":"decide_held_peer_message","hold_id":"h","decision":"deliver","always":{"scope":"mine","made_in":"bypass"}}),
        );
        assert_eq!(decide_request("h", HoldDecision::Drop, None)["decision"], "drop");
        assert_eq!(PeerDelivery::default().request(), json!({"subtype":"set_peer_delivery"}));
        let clear = PeerDelivery { session: Some(None), account: Some(false), ..Default::default() };
        assert_eq!(clear.request(), json!({"subtype":"set_peer_delivery","session":null,"account":false}));
    }
}
