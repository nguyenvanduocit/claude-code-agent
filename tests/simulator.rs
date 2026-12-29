//! The scripted CLI: in process, over TCP, and as the `claude-sim` binary.
//! Needs no real CLI.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use claude_code_agent::protocol::{HookEventKind, HookOutput, ToolDecision, TurnErrorKind};
use claude_code_agent::simulator::{Fault, Script, Simulator, Step, Turn};
use claude_code_agent::{Agent, AgentEvent, CanUseTool, HookRegistry, Initialize, Session, SessionOptions};
use serde_json::json;
use tokio_stream::StreamExt;

const LIMIT: Duration = Duration::from_secs(20);

/// The turn's text and how it ended: `Ok` for a result, `Err` for an error.
async fn turn(agent: &Agent, prompt: &str) -> (String, Result<(), TurnErrorKind>) {
    let mut stream = agent.prompt(prompt).await.expect("send");
    let mut text = String::new();
    let end = tokio::time::timeout(LIMIT, async {
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::Text(t) => text.push_str(&t),
                AgentEvent::Done(_) => return Ok(()),
                AgentEvent::Error(e) => return Err(e.kind),
                _ => {}
            }
        }
        Err(TurnErrorKind::SessionClosed)
    })
    .await
    .expect("the turn ends");
    (text, end)
}

async fn connect(sim: &Simulator, opts: SessionOptions) -> Session {
    sim.connect(opts, Initialize::default()).await.expect("connect")
}

#[tokio::test]
async fn plays_turns_and_reports_a_clean_host() {
    let sim = Simulator::new(
        Script::new()
            .turn(Turn::reply("one"))
            .turn(Turn::new().text("$prompt").result(json!({ "total_cost_usd": 0.5 })))
            .control("get_usage", json!({ "windows": [] })),
    );
    let session = connect(&sim, SessionOptions::default()).await;
    assert_eq!(session.cli_version(), Some("0.0.0-sim"));
    assert_eq!(session.get_usage(true).await.expect("usage"), json!({ "windows": [] }));
    let agent = Agent::new(session.clone());

    assert_eq!(turn(&agent, "first").await, ("one".into(), Ok(())));
    assert_eq!(session.session_id().as_deref(), Some("sim-session"));
    assert_eq!(turn(&agent, "echo me").await, ("echo me".into(), Ok(())));
    // Past the script: an error result, not a hang.
    assert_eq!(turn(&agent, "third").await.1, Err(TurnErrorKind::Execution));
    assert!(!session.is_busy());
    assert_eq!(session.close().await, Some(0));

    let report = sim.report();
    assert_eq!(report.violations, vec![]);
    assert_eq!(report.turns_played, 2);
    assert_eq!(report.prompts.len(), 3);
    assert_eq!(report.requests[..2], ["initialize", "get_binary_version"]);
}

#[tokio::test]
async fn host_handlers_answer_scripted_control_requests() {
    let hooked = Arc::new(AtomicUsize::new(0));
    let mut hooks = HookRegistry::new();
    let count = hooked.clone();
    hooks.on(HookEventKind::PreToolUse, Some("Bash"), move |payload| {
        let count = count.clone();
        async move {
            assert_eq!(payload.tool_name.as_deref(), Some("Bash"));
            count.fetch_add(1, Ordering::Relaxed);
            HookOutput::block("no shell")
        }
    });
    let opts = SessionOptions {
        hooks,
        can_use_tool: Some(CanUseTool::new(|request| async move {
            if request.tool_name == "Read" { ToolDecision::allow() } else { ToolDecision::deny("read-only") }
        })),
        ..Default::default()
    };
    let sim = Simulator::new(Script::new().turn(
        Turn::new()
            .request(json!({
                "subtype": "hook_callback", "callback_id": "hook_0",
                "input": { "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": { "command": "ls" } },
            }))
            .request(json!({ "subtype": "can_use_tool", "tool_name": "Read", "input": { "file_path": "a" } }))
            .request(json!({ "subtype": "can_use_tool", "tool_name": "Write", "input": {} }))
            .text("done"),
    ));
    let session = connect(&sim, opts).await;
    assert_eq!(turn(&Agent::new(session.clone()), "go").await, ("done".into(), Ok(())));
    session.close().await;

    let report = sim.report();
    assert_eq!(hooked.load(Ordering::Relaxed), 1);
    assert_eq!(report.responses.len(), 3);
    assert_eq!(report.responses[0]["response"]["decision"], "block");
    assert_eq!(report.responses[1]["response"]["behavior"], "allow");
    assert_eq!(report.responses[1]["response"]["updatedInput"], json!({ "file_path": "a" }));
    assert_eq!(report.responses[2]["response"]["behavior"], "deny");
    assert_eq!(report.violations, vec![]);
}

#[tokio::test]
async fn faults_end_turns_without_hanging_the_host() {
    // A line that is not UTF-8 and a huge frame do not stop the reader.
    let sim = Simulator::new(
        Script::new()
            .turn(Turn::new().fault(Fault::Garbage).fault(Fault::Oversize(1 << 20)).text("still here"))
            .turn(Turn::new().text("half").fault(Fault::Exit(7))),
    );
    let session = connect(&sim, SessionOptions::default()).await;
    let agent = Agent::new(session.clone());
    assert_eq!(turn(&agent, "a").await, ("still here".into(), Ok(())));
    let (text, end) = turn(&agent, "b").await;
    assert_eq!((text.as_str(), end.is_err()), ("half", true));
    let mut state = session.watch_state();
    tokio::time::timeout(LIMIT, state.wait_for(|s| !session.is_alive() && *s != claude_code_agent::SessionState::Running))
        .await
        .expect("exit seen")
        .expect("state");
    assert!(!session.is_busy());
    assert_eq!(session.close().await, Some(7));

    // A frame cut short before its newline.
    let sim = Simulator::new(Script::new().turn(Turn::new().fault(Fault::Partial)));
    let session = connect(&sim, SessionOptions::default()).await;
    assert!(turn(&Agent::new(session.clone()), "a").await.1.is_err());
    assert_eq!(session.close().await, Some(1));

    // A frame over the host's limit ends the session instead of filling memory.
    let sim = Simulator::new(Script::new().turn(Turn::new().fault(Fault::Oversize(4096)).text("unseen")));
    let session = connect(&sim, SessionOptions { max_frame_bytes: Some(1024), ..Default::default() }).await;
    assert_eq!(turn(&Agent::new(session.clone()), "a").await, (String::new(), Err(TurnErrorKind::SessionClosed)));
    session.close().await;

    // A CLI that stops answering: control requests time out, close() returns.
    let sim = Simulator::new(Script::new().turn(Turn::new().fault(Fault::Hang)));
    let session = connect(&sim, SessionOptions::default()).await;
    let agent = Agent::new(session.clone());
    let mut stream = agent.prompt("a").await.expect("send");
    let silent = tokio::time::timeout(Duration::from_millis(200), async {
        while let Some(event) = stream.next().await {
            if matches!(event, AgentEvent::Done(_) | AgentEvent::Error(_)) {
                break;
            }
        }
    });
    assert!(silent.await.is_err(), "a hung turn has no end");
    assert!(session.is_busy());
    assert_eq!(tokio::time::timeout(LIMIT, session.close()).await.expect("close returns"), Some(0));
}

#[tokio::test]
async fn interrupt_ends_only_the_running_turn() {
    let sim = Simulator::new(
        Script::new()
            .turn(Turn::new().text("started").request(json!({ "subtype": "can_use_tool", "tool_name": "Bash", "input": {} })))
            .turn(Turn::reply("next")),
    );
    let asked = Arc::new(tokio::sync::Notify::new());
    let notify = asked.clone();
    let opts = SessionOptions {
        // Never answers: the interrupt withdraws the request.
        can_use_tool: Some(CanUseTool::new(move |_| {
            let notify = notify.clone();
            async move {
                notify.notify_one();
                std::future::pending().await
            }
        })),
        ..Default::default()
    };
    let session = connect(&sim, opts).await;
    let agent = Agent::new(session.clone());
    let mut first = agent.prompt("slow").await.expect("send");
    let second = tokio::spawn({
        let agent = Agent::new(session.clone());
        async move { turn(&agent, "queued").await }
    });
    tokio::time::timeout(LIMIT, asked.notified()).await.expect("permission asked");
    session.interrupt().await.expect("interrupt");
    let end = tokio::time::timeout(LIMIT, async {
        loop {
            match first.next().await {
                Some(AgentEvent::Error(e)) => return Some(e.kind),
                Some(AgentEvent::Done(_)) | None => return None,
                Some(_) => {}
            }
        }
    })
    .await
    .expect("first ends");
    assert_eq!(end, Some(TurnErrorKind::Execution));
    assert_eq!(second.await.expect("join"), ("next".into(), Ok(())));
    session.close().await;
    assert_eq!(sim.report().violations, vec![]);
}

/// A small deterministic generator, so a failing seed can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

/// Random scripts: whatever the CLI does, every prompt's stream ends, the
/// session is not left busy, and `close()` returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn random_scripts_never_wedge_the_session() {
    let seeds: u64 = std::env::var("SIM_SEEDS").ok().and_then(|n| n.parse().ok()).unwrap_or(60);
    for seed in 1..=seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut script = Script::new();
        let turns = 1 + rng.next(5);
        let mut fatal = false;
        for _ in 0..turns {
            let mut turn = Turn::new();
            turn.echo = rng.next(8) != 0;
            turn.init = rng.next(4) != 0;
            for _ in 0..rng.next(6) {
                turn = match rng.next(12) {
                    0..=3 => turn.text("t"),
                    4 => turn.fault(Fault::Garbage),
                    5 => turn.step(Step::Raw("not json".into())),
                    6 => turn.step(Step::Raw(r#"{"type":"assistant","message":7}"#.into())),
                    7 => turn.step(Step::Raw(r#"{"type":"result","subtype":3}"#.into())),
                    8 => turn.request(json!({ "subtype": "can_use_tool", "tool_name": "Bash", "input": {} })),
                    9 => turn.request(json!({ "subtype": "nonsense" })),
                    10 => turn.delay(Duration::from_millis(rng.next(3))),
                    _ => turn.emit(json!({ "type": "system", "subtype": "task_started", "session_id": "$session_id" })),
                };
            }
            match rng.next(10) {
                0 => {
                    turn = turn.fault(Fault::Exit(3));
                    fatal = true;
                }
                1 => {
                    turn = turn.fault(Fault::Partial);
                    fatal = true;
                }
                2 => turn = turn.result(json!({ "subtype": "error_max_turns", "is_error": true })),
                _ => {}
            }
            script = script.turn(turn);
            if fatal {
                break;
            }
        }
        let prompts = script.turns.len() + usize::from(!fatal);
        let described = serde_json::to_string(&script).unwrap_or_default();
        let sim = Simulator::new(script);
        let opts = SessionOptions {
            can_use_tool: Some(CanUseTool::new(|_| async { ToolDecision::allow() })),
            ..Default::default()
        };
        let session = connect(&sim, opts).await;
        let agent = Agent::new(session.clone());
        // All sent at once: the CLI queues them.
        let mut streams = vec![];
        for n in 0..prompts {
            match agent.prompt(format!("p{n}")).await {
                Ok(stream) => streams.push(stream),
                Err(_) => break,
            }
        }
        for mut stream in streams {
            let ended = tokio::time::timeout(LIMIT, async {
                while let Some(event) = stream.next().await {
                    if matches!(event, AgentEvent::Done(_) | AgentEvent::Error(_)) {
                        return true;
                    }
                }
                false
            })
            .await;
            assert_eq!(ended, Ok(true), "seed {seed}: a stream did not end with Done or Error");
        }
        assert!(!session.is_busy(), "seed {seed}: prompts left in flight after {described}");
        tokio::time::timeout(LIMIT, session.close()).await.unwrap_or_else(|_| panic!("seed {seed}: close hung"));
        // A stray `result` line ends a stream early, so `close()` can come
        // while the CLI still waits for an answer; that one rule is expected.
        let mut violations = sim.report().violations;
        violations.retain(|v| v.rule != "request-answered");
        assert_eq!(violations, vec![], "seed {seed}: {described}");
    }
}

/// A CLI on the other end of a socket, as it would be behind SSH.
#[tokio::test]
async fn session_runs_over_a_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let sim = Simulator::new(Script::new().turn(Turn::reply("remote")));
    let remote = tokio::spawn({
        let sim = sim.clone();
        async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let (read, write) = socket.into_split();
            sim.serve(read, write).await
        }
    });
    let (read, write) = tokio::net::TcpStream::connect(address).await.expect("connect").into_split();
    let exit = async move { remote.await.ok() };
    let session = Session::connect_io(read, write, exit, SessionOptions::default(), Initialize::default())
        .await
        .expect("handshake");
    assert_eq!(turn(&Agent::new(session.clone()), "hi").await, ("remote".into(), Ok(())));
    assert_eq!(tokio::time::timeout(LIMIT, session.close()).await.expect("close"), Some(0));
    assert_eq!(sim.report().violations, vec![]);
}

/// The checker names what a wrong host did.
#[tokio::test]
async fn protocol_violations_are_reported() {
    let sim = Simulator::new(Script::new().turn(Turn::new().request(json!({ "subtype": "can_use_tool" }))));
    let input = [
        r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"too early"}}"#,
        "not json",
        r#"{"type":"control_request","request_id":"a","request":{"subtype":"initialize"}}"#,
        r#"{"type":"control_request","request_id":"a","request":{"subtype":"initialize"}}"#,
        r#"{"type":"control_request","request":{}}"#,
        r#"{"type":"control_response","response":{"subtype":"done","request_id":"nobody"}}"#,
        r#"{"type":"user","uuid":"u1","message":{"role":"assistant"}}"#,
    ]
    .join("\n");
    let code = tokio::time::timeout(LIMIT, sim.serve(input.as_bytes(), tokio::io::sink())).await.expect("ends");
    assert_eq!(code, 0);
    let rules: Vec<String> = sim.report().violations.into_iter().map(|v| v.rule).collect();
    assert_eq!(rules, [
        "initialize-first", "frame-json", "request-id", "initialize-once", "request-id", "request-subtype",
        "response-subtype", "response-match", "user-shape", "user-uuid", "request-answered",
    ]);
}

/// The binary stands in for `claude`: a real process, launched as any
/// harness would launch the CLI.
#[tokio::test]
async fn binary_replaces_the_cli() {
    let dir = std::env::temp_dir().join(format!("claude-sim-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let (script, report) = (dir.join("script.json"), dir.join("report.json"));
    std::fs::write(&script, r#"{
        "version": "9.9.9",
        "turns": [
            { "steps": [{ "text": "from the binary" }, { "result": { "total_cost_usd": 0.25 } }] },
            { "steps": [{ "fault": { "exit": 4 } }] }
        ]
    }"#)
    .expect("script");
    let opts = SessionOptions {
        binary: env!("CARGO_BIN_EXE_claude-sim").into(),
        resume: Some("earlier".into()),
        env: vec![
            ("CLAUDE_SIM_SCRIPT".into(), script.to_string_lossy().into_owned()),
            ("CLAUDE_SIM_REPORT".into(), report.to_string_lossy().into_owned()),
        ],
        ..Default::default()
    };
    let session = Session::spawn(opts, Initialize::default()).await.expect("spawn");
    assert_eq!(session.cli_version(), Some("9.9.9"));
    let agent = Agent::new(session.clone());
    assert_eq!(turn(&agent, "hi").await, ("from the binary".into(), Ok(())));
    assert!(turn(&agent, "die").await.1.is_err());
    assert_eq!(session.close().await, Some(4));

    let report: claude_code_agent::simulator::Report =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("report written")).expect("report json");
    assert_eq!(report.violations, vec![]);
    assert_eq!(report.launches[0].resume.as_deref(), Some("earlier"));
    assert_eq!(report.prompts.len(), 2);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn live_permission_rules_require_current_worker_support() {
    let sim = Simulator::new(
        Script::new()
            .turn(Turn::new().emit(json!({
                "type": "system", "subtype": "init", "session_id": "$session_id",
                "capabilities": ["permission_rules_live_reply_v1"]
            })))
            .turn(Turn::reply("next"))
            .control("list_permission_rules", json!({"withheld": true})),
    );
    let session = connect(&sim, SessionOptions::default()).await;
    let agent = Agent::new(session.clone());
    assert!(session.permission_rules_live().await.is_err());
    assert_eq!(turn(&agent, "first").await.1, Ok(()));
    assert_eq!(session.permission_rules_live().await.expect("live"), json!({"withheld": true}));
    assert_eq!(turn(&agent, "second").await.1, Ok(()));
    assert!(session.permission_rules_live().await.is_err());
    assert_eq!(sim.report().requests.iter().filter(|r| *r == "list_permission_rules").count(), 1);
    session.close().await;
}

/// A scripted CLI whose first turn lists `capabilities` in its init frame.
fn queue_script(capabilities: &[&str]) -> Script {
    let init = json!({ "type": "system", "subtype": "init", "session_id": "sim-session", "capabilities": capabilities });
    Script::new().turn(Turn::new().emit(init).text("ok").result(json!({})))
}

fn code_of(error: claude_code_agent::SessionError) -> Option<String> {
    match error {
        claude_code_agent::SessionError::ControlError { code, .. } => code,
        other => panic!("not a control error: {other}"),
    }
}

#[tokio::test]
async fn capability_in_the_initialize_answer_alone_does_not_send_live_requests() {
    let mut script = queue_script(&[]);
    script.initialize = json!({ "capabilities": ["permission_rules_live_reply_v1"] });
    let sim = Simulator::new(script);
    let session = connect(&sim, SessionOptions::default()).await;
    assert!(session.supports("permission_rules_live_reply_v1"));
    let error = session.permission_rules_live().await.expect_err("no init frame yet");
    assert_eq!(code_of(error).as_deref(), Some("unsupported_capability"));
    session.close().await;
    assert!(!sim.report().requests.iter().any(|r| r == "list_permission_rules"));
}

#[tokio::test]
async fn send_queued_now_is_refused_without_the_capability() {
    let sim = Simulator::new(queue_script(&["interrupt_receipt_v1"]));
    let session = connect(&sim, SessionOptions::default()).await;
    let agent = Agent::new(session.clone());
    assert_eq!(turn(&agent, "go").await.1, Ok(()));
    let error = session.send_queued_now(None).await.expect_err("a plain interrupt would go out");
    assert_eq!(code_of(error).as_deref(), Some("unsupported_capability"));
    session.close().await;
    assert!(!sim.report().requests.iter().any(|r| r == "interrupt"));
}

#[tokio::test]
async fn interrupt_answers_are_read() {
    use claude_code_agent::{InterruptReceipt, SendNow};
    let reply = json!({ "still_queued": ["b"], "put_back": ["b"], "send_now": "stopped", "cancelled": [] });
    let sim = Simulator::new(queue_script(&["interrupt_send_now_v1"]).control("interrupt", reply));
    let session = connect(&sim, SessionOptions::default()).await;
    let agent = Agent::new(session.clone());
    assert_eq!(turn(&agent, "go").await.1, Ok(()));
    let receipt = session.interrupt_with_receipt().await.expect("receipt");
    assert_eq!(receipt, InterruptReceipt { still_queued: Some(vec!["b".into()]), put_back: vec!["b".into()] });
    assert_eq!(session.send_queued_now(Some("b")).await.expect("send now"), Some(SendNow::Stopped));
    session.interrupt_all().await.expect("the CLI cancelled the queue");
    session.close().await;
}

#[tokio::test]
async fn interrupt_all_reports_a_kept_queue() {
    let sim = Simulator::new(queue_script(&[]).control("interrupt", json!({})));
    let session = connect(&sim, SessionOptions::default()).await;
    assert_eq!(session.interrupt_with_receipt().await.expect("receipt").still_queued, None);
    let error = session.interrupt_all().await.expect_err("nothing was cancelled");
    assert_eq!(code_of(error).as_deref(), Some("unsupported_capability"));
    session.close().await;
}

#[test]
fn requeue_window_and_lifecycle_frames() {
    use claude_code_agent::protocol::UserMessage;
    use claude_code_agent::{CommandLifecycle, CommandState};
    let plain = serde_json::to_value(UserMessage::text("a")).expect("json");
    assert!(plain.get("requeue_if_interrupted_within_ms").is_none());
    let kept = UserMessage::text("a").requeue_if_interrupted(Duration::from_secs(5));
    assert_eq!(serde_json::to_value(kept).expect("json")["requeue_if_interrupted_within_ms"], 5000);
    let frame = json!({ "type": "command_lifecycle", "command_uuid": "u", "state": "started" });
    let read = CommandLifecycle::from_frame(&frame).expect("lifecycle");
    assert_eq!((read.command_uuid.as_str(), read.state), ("u", CommandState::Started));
    assert_eq!(CommandLifecycle::from_frame(&json!({ "type": "system" })), None);
}
