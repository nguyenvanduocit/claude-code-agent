//! Replay tests — no CLI process, no API cost.
use claude_code_agent::replay::{replay, Recording};
use claude_code_agent::{Agent, AgentEvent, SessionOptions, TurnResult};
use tokio_stream::StreamExt;

/// Turn 1 is prompted; the CLI then starts a turn by itself (`origin` set, as
/// after a background task finishes, text "auto") before prompted turn 2.
const RECORDING: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"req_0","response":{"pid":1}}}
{"type":"system","subtype":"init","session_id":"s1","model":"m"}
{"type":"user","isReplay":true,"uuid":"rec-1","message":{"role":"user","content":"first"},"session_id":"s1"}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"one"}]},"session_id":"s1"}
{"type":"result","subtype":"success","session_id":"s1","total_cost_usd":0.1}
{"type":"system","subtype":"background_tasks_changed","tasks":[],"session_id":"s1"}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"auto"}]},"session_id":"s1"}
{"type":"result","subtype":"success","session_id":"s1","total_cost_usd":0.2,"origin":{"kind":"task-notification"}}
{"type":"user","isReplay":true,"uuid":"rec-2","message":{"role":"user","content":"second"},"session_id":"s1"}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"two"}]},"session_id":"s1"}
{"type":"result","subtype":"success","session_id":"s1","total_cost_usd":0.3}
{"type":"system","subtype":"compact_boundary","session_id":"s1","compact_metadata":{"trigger":"manual","pre_tokens":900}}
{"type":"user","isReplay":true,"uuid":"rec-3","message":{"role":"user","content":"/compact"},"session_id":"s1"}
{"type":"result","subtype":"success","session_id":"s1","total_cost_usd":0.4}
{"type":"result","subtype":"error_max_budget_usd","is_error":true,"session_id":"s1","user_message_uuids":["rec-4"]}
"#;

async fn turn(agent: &Agent, prompt: &str) -> (String, TurnResult) {
    let mut stream = agent.prompt(prompt).await.expect("send");
    let mut text = String::new();
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::Text(t) => text.push_str(&t),
            AgentEvent::Done(r) => return (text, r),
            AgentEvent::Error(e) => panic!("turn failed: {e}"),
            _ => {}
        }
    }
    panic!("stream ended without a result");
}

#[test]
fn cli_started_turn_stays_with_next_prompted_turn() {
    let rec = Recording::parse(RECORDING).expect("parse");
    assert_eq!(rec.turns.len(), 4);
    assert_eq!(rec.initialize_response["pid"], 1);
}

#[tokio::test]
async fn prompt_stream_holds_only_its_own_turn() {
    let path = std::env::temp_dir().join(format!("claude-code-agent-replay-{}.jsonl", std::process::id()));
    std::fs::write(&path, RECORDING).expect("write recording");

    let session = replay(&path, SessionOptions::default()).await.expect("replay");
    assert_eq!(session.initialize_response().map(|r| r["pid"].clone()), Some(1.into()));
    let agent = Agent::new(session);

    let (text, r1) = turn(&agent, "first").await;
    assert_eq!((text.as_str(), r1.total_cost_usd), ("one", Some(0.1)));

    let (text, r2) = turn(&agent, "second").await;
    assert_eq!((text.as_str(), r2.total_cost_usd), ("two", Some(0.3)));
    assert_eq!(agent.session().session_id().as_deref(), Some("s1"));

    // Slash command: the CLI echoes the prompt after the command's frames.
    let mut stream = agent.prompt("/compact").await.expect("send");
    let mut compacted = None;
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::Compacted { trigger, pre_tokens, .. } => compacted = Some((trigger, pre_tokens)),
            AgentEvent::Done(_) | AgentEvent::Error(_) => break,
            _ => {}
        }
    }
    assert_eq!(compacted, Some(("manual".to_string(), Some(900))));

    // Refused before it ran: no echo, only the result names the prompt.
    let mut stream = agent.prompt("over budget").await.expect("send");
    let end = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(ev) = stream.next().await {
            if let AgentEvent::Done(_) | AgentEvent::Error(_) = ev {
                return Some(ev);
            }
        }
        None
    })
    .await
    .expect("a refused prompt's stream must end");
    assert!(matches!(end, Some(AgentEvent::Error(_))), "got {end:?}");
    assert!(!agent.session().is_busy());
    let _ = std::fs::remove_file(&path);
}

/// A stream kept after its `Done`, without being polled to `None`, holds
/// neither the session nor the frames of later turns.
#[tokio::test]
async fn finished_stream_lets_go_of_the_session() {
    let path = std::env::temp_dir().join(format!("claude-code-agent-finished-{}.jsonl", std::process::id()));
    std::fs::write(&path, RECORDING).expect("write recording");
    let session = replay(&path, SessionOptions::default()).await.expect("replay");
    let weak = session.downgrade();
    let agent = Agent::new(session);
    let mut stream = agent.prompt("first").await.expect("send");
    while let Some(ev) = stream.next().await {
        if matches!(ev, AgentEvent::Done(_)) {
            break;
        }
    }
    drop(agent);
    assert!(weak.upgrade().is_none(), "the finished stream still holds the session");
    assert!(stream.next().await.is_none());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn unchecked_action_errors_keep_the_cli_diagnostic() {
    use claude_code_agent::protocol::{ResultMessage, TurnErrorKind};
    let diagnostic = "Auto mode could not check Bash. [auto_mode_unchecked]";
    for subtype in ["success", "error_during_execution"] {
        let frame: ResultMessage = serde_json::from_value(serde_json::json!({
            "subtype": subtype, "is_error": true, "result": "Earlier assistant text",
            "errors": ["earlier diagnostic", diagnostic]
        })).unwrap();
        assert!(!frame.is_success());
        assert_eq!(frame.error_kind(), TurnErrorKind::AutoModeUnchecked);
        assert_eq!(frame.error_message(), diagnostic);
    }
    let frame: ResultMessage = serde_json::from_value(serde_json::json!({
        "subtype":"success", "is_error":true, "result":"API error",
        "errors":["something else"]
    })).unwrap();
    assert_eq!(frame.error_kind(), TurnErrorKind::Api);
    assert_eq!(frame.error_message(), "API error");
}

#[test]
fn bash_hook_keeps_tool_and_subagent_identity_separate() {
    use claude_code_agent::HookEventPayload;
    let mut frame = serde_json::json!({
        "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "tool-1",
        "agent_type": "reviewer"
    });
    let main: HookEventPayload = serde_json::from_value(frame.clone()).unwrap();
    assert_eq!(main.agent_id(), None);
    assert_eq!(main.agent_type(), Some("reviewer"));
    frame["agent_id"] = "agent-2".into();
    let child: HookEventPayload = serde_json::from_value(frame).unwrap();
    assert_eq!(child.agent_id(), Some("agent-2"));
    assert_eq!(child.tool_use_id.as_deref(), Some("tool-1"));
}

#[test]
fn common_hook_metadata_is_optional_and_preserves_wire_values() {
    use claude_code_agent::HookEventPayload;
    let mut frame = serde_json::json!({"hook_event_name": "Stop"});
    let empty: HookEventPayload = serde_json::from_value(frame.clone()).unwrap();
    assert_eq!((empty.transcript_path(), empty.prompt_id(), empty.permission_mode(), empty.effort_level()),
               (None, None, None, None));

    frame["transcript_path"] = "session.jsonl".into();
    frame["prompt_id"] = "prompt-123".into();
    frame["permission_mode"] = "default".into();
    frame["effort"] = serde_json::json!({"level": "future-level"});
    let hook: HookEventPayload = serde_json::from_value(frame).unwrap();
    assert_eq!(hook.transcript_path(), Some("session.jsonl"));
    assert_eq!(hook.prompt_id(), Some("prompt-123"));
    assert_eq!(hook.permission_mode(), Some("default"));
    assert_eq!(hook.effort_level(), Some("future-level"));
    assert_eq!(hook.extra["effort"]["level"], "future-level");
}

#[test]
fn result_and_permission_metadata_survive_decoding() {
    use claude_code_agent::{CanUseToolRequest, ResultMessage, UncheckedReason};
    use serde_json::json;
    let raw: ResultMessage = serde_json::from_value(json!({
        "terminal_reason":"five_hour_line_reached",
        "permission_denials":[
            {"auto_mode_unchecked":"nobody_to_ask"}, {"auto_mode_unchecked":"future"},
            {"auto_mode_unchecked":"no_verdict"}, {"auto_mode_unchecked":"no_check_in_session"}, {}
        ]
    })).unwrap();
    let result = TurnResult::from(&raw);
    assert!(raw.five_hour_line_reached() && result.five_hour_line_reached());
    assert_eq!(raw.unchecked_reason(0), Some(UncheckedReason::NobodyToAsk));
    assert_eq!(result.unchecked_reason(0), Some(UncheckedReason::NobodyToAsk));
    assert_eq!(result.unchecked_reason(1), Some(UncheckedReason::Other("future")));
    assert_eq!(result.unchecked_reason(2), Some(UncheckedReason::NoVerdict));
    assert_eq!(result.unchecked_reason(3), Some(UncheckedReason::NoCheckInSession));
    assert_eq!(result.unchecked_reason(4), None);
    assert_eq!(result.unchecked_reason(5), None);
    let request: CanUseToolRequest = serde_json::from_value(json!({
        "tool_name":"Read", "input":{}, "non_blocking":true, "auto_mode_unchecked":true
    })).unwrap();
    assert!(request.non_blocking() && request.auto_mode_unchecked());
}

/// A recording with the CLI's control requests: a hook callback, a
/// permission request that was answered, and one the CLI withdrew.
const CONTROLS: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"req_0","response":{}}}
{"type":"user","isReplay":true,"uuid":"rec-1","message":{"role":"user","content":[{"type":"text","text":"list files"}]},"session_id":"s1"}
{"type":"control_request","request_id":"cli-1","request":{"subtype":"hook_callback","callback_id":"hook_0","input":{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}}}
{"type":"control_request","request_id":"cli-2","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}
{"type":"control_request","request_id":"cli-3","request":{"subtype":"can_use_tool","tool_name":"Never","input":{}}}
{"type":"control_cancel_request","request_id":"cli-3"}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"listed"}]},"session_id":"s1"}
{"type":"result","subtype":"success","session_id":"s1"}
{"type":"user","isReplay":true,"uuid":"rec-2","message":{"role":"user","content":"again"},"session_id":"s1"}
{"type":"result","subtype":"success","session_id":"s1"}
"#;

#[tokio::test]
async fn controls_run_the_host_handlers_again() {
    use claude_code_agent::protocol::{HookEventKind, HookOutput, ToolDecision};
    use claude_code_agent::replay::{replay_with, ReplayOptions};
    use claude_code_agent::{CanUseTool, HookRegistry};
    use std::sync::{Arc, Mutex};

    let path = std::env::temp_dir().join(format!("claude-code-agent-controls-{}.jsonl", std::process::id()));
    std::fs::write(&path, CONTROLS).expect("write recording");
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let options = || {
        let mut hooks = HookRegistry::new();
        let seen = calls.clone();
        hooks.on(HookEventKind::PreToolUse, Some("Bash"), move |payload| {
            let seen = seen.clone();
            async move {
                let command = payload.tool_input.as_ref().map(|input| input["command"].clone()).unwrap_or_default();
                seen.lock().expect("lock").push(format!("hook {command}"));
                HookOutput::allow()
            }
        });
        let seen = calls.clone();
        SessionOptions {
            hooks,
            can_use_tool: Some(CanUseTool::new(move |request| {
                let seen = seen.clone();
                async move {
                    // The withdrawn request is delivered and then cancelled;
                    // a handler stuck on it must not hold up the replay.
                    if request.tool_name == "Never" {
                        std::future::pending::<()>().await;
                    }
                    seen.lock().expect("lock").push(format!("permission {}", request.tool_name));
                    ToolDecision::allow()
                }
            })),
            ..Default::default()
        }
    };

    let how = ReplayOptions { controls: true, verify_prompts: true };
    let agent = Agent::new(replay_with(&path, options(), how).await.expect("replay"));
    let (text, _) = tokio::time::timeout(std::time::Duration::from_secs(10), turn(&agent, "list files"))
        .await
        .expect("the turn ends");
    assert_eq!(text, "listed");
    assert_eq!(*calls.lock().expect("lock"), ["hook \"ls\"", "permission Bash"]);

    // A prompt the recording does not hold at this point fails, and the
    // recorded turn stays for the right prompt.
    let mut stream = agent.prompt("something else").await.expect("send");
    let mut error = None;
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::Error(e) => error = Some(e.message),
            AgentEvent::Done(_) => break,
            _ => {}
        }
        if error.is_some() {
            break;
        }
    }
    let error = error.expect("diverged prompt fails");
    assert!(error.contains("replay diverged at turn 1"), "{error}");
    turn(&agent, "again").await;

    // Without `controls` the handlers stay untouched, as before.
    calls.lock().expect("lock").clear();
    let agent = Agent::new(replay(&path, options()).await.expect("replay"));
    assert_eq!(turn(&agent, "anything").await.0, "listed");
    assert!(calls.lock().expect("lock").is_empty());
    let _ = std::fs::remove_file(path);
}
