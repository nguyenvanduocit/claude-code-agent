//! Session behaviour against a fake CLI, on every platform. Needs no real
//! CLI: this executable doubles as the fake one (`ROLE` picks what it does).
//!
//! - `close()` ends the CLI, a child in its group, and (Unix) a child in a
//!   process group of its own, as the real CLI starts hooks and Bash tools,
//!   both when the CLI outlives stdin EOF and when it exits on it. A line
//!   that is not UTF-8 does not stop the reader; requests after `close()`
//!   fail with `Closed`.
//! - One `result` answering two merged prompts ends both turns.
//! - Two sessions sharing an `SdkMcpServer` cancel only their own calls,
//!   and tool handlers see their session's id.
//! - A prompt dropped before it is written does not leave `is_busy()` set,
//!   and a control request times out even when stdin is full.
//! - Control requests fail fast once the CLI exits, even while a process it
//!   started holds stdout open.
//! - `append_tool_call` writes the `tool_use` frame, then a context-only
//!   `tool_result` with the same id, returns once the CLI's empty `result`
//!   answers it, and is refused while a turn runs.
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use claude_code_agent::protocol::{AssistantBlock, InboundMessage, ToolDef};
use claude_code_agent::{
    Agent, Initialize, SdkMcpServer, SdkTool, Session, SessionError, SessionOptions, ToolContext, ToolResult,
};

const ROLE: &str = "CLAUDE_SDK_TEST_ROLE";
const PID_FILE: &str = "CLAUDE_SDK_TEST_PID_FILE";
const WHO: &str = "CLAUDE_SDK_TEST_WHO";
const ORIGINAL_UUID: &str = "00000000-0000-4000-8000-000000000001";
const REPLACEMENT_UUID: &str = "00000000-0000-4000-8000-000000000002";

#[path = "fixtures/extensions.rs"]
mod extensions;

fn main() {
    match std::env::var(ROLE).as_deref() {
        #[cfg(feature = "multi-account")]
        Ok("accounts") => accounts_cli(),
        #[cfg(feature = "runtime")]
        Ok("runtime_cli") => runtime_cli(),
        #[cfg(unix)]
        Ok("orphan") => extensions::orphan(),
        #[cfg(unix)]
        Ok("orphan_parent") => extensions::orphan_parent(),
        Ok("auth") => extensions::auth(),
        Ok("controls") => extensions::controls(),
        Ok("settings_cli") => settings_cli(),
        Ok("cli") => tree_cli(true),
        Ok("eof_cli") => tree_cli(false),
        Ok("activity_cli") => activity_cli(),
        Ok("merged_cli") => merged_cli(),
        Ok("mcp_cli") => mcp_cli(),
        Ok("hung_cli") => {
            handshake();
            std::thread::sleep(Duration::from_secs(600));
        }
        Ok("held_cli") => held_cli(),
        Ok("append_cli") => append_cli(),
        Ok("supersedes_cli") => supersedes_cli(),
        Ok("live_rules_cli") => live_rules_cli(),
        Ok("sleeper") => std::thread::sleep(Duration::from_secs(600)),
        Ok("idle_cli") => {
            handshake();
            // A prompt is never answered; an interrupt first echoes the last one, as the CLI does.
            let mut held = None;
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                let msg: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                if msg["type"] == "user" {
                    held = Some(msg);
                    continue;
                }
                if msg["request"]["subtype"] == "interrupt"
                    && let Some(mut echo) = held.take()
                {
                    echo["session_id"] = "s".into();
                    echo["isReplay"] = true.into();
                    emit(&echo);
                }
                answer(&line);
            }
        }
        Ok("slow_cli") => {
            std::fs::write(std::env::var(PID_FILE).unwrap(), std::process::id().to_string()).unwrap();
            std::thread::sleep(Duration::from_secs(600));
        }
        _ => {
            let rt = tokio::runtime::Runtime::new().unwrap();
            #[cfg(unix)]
            rt.block_on(extensions::check_orphans());
            rt.block_on(extensions::checks());
            rt.block_on(close_ends_process_tree("cli"));
            rt.block_on(close_ends_process_tree("eof_cli"));
            rt.block_on(detach_then_adopt_keeps_the_cli());
            rt.block_on(permission_rules_live_follows_the_init_frame());
            #[cfg(feature = "multi-account")]
            rt.block_on(account_switching());
            #[cfg(feature = "runtime")]
            rt.block_on(runtime_turns());
            rt.block_on(settings_handshake());
            rt.block_on(observe_activity());
            rt.block_on(merged_prompts_end_together());
            rt.block_on(mcp_cancel_stays_in_its_session());
            rt.block_on(hung_cli_does_not_wedge_the_session());
            rt.block_on(exit_fails_requests_while_stdout_is_held());
            rt.block_on(append_tool_call_pairs_and_waits());
            rt.block_on(assistant_frames_preserve_supersession());
            rt.block_on(pool_ends_idle_and_abandoned_sessions());
        }
    }
}

// ── fake CLI roles ───────────────────────────────────────────────────────────

fn emit(line: &serde_json::Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").unwrap();
    out.flush().unwrap();
}

/// Answer `line` if it is a control request.
fn answer(line: &str) {
    let msg: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    if msg["type"] != "control_request" {
        return;
    }
    let payload = match msg["request"]["subtype"].as_str() {
        Some("get_binary_version") => serde_json::json!({ "version": "2.1.300" }),
        _ => serde_json::json!({}),
    };
    emit(&serde_json::json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": msg["request_id"], "response": payload },
    }));
}

/// Answer `initialize` and `get_binary_version`.
fn handshake() {
    let mut lines = std::io::stdin().lock().lines();
    for i in 0..2 {
        let line = lines.next().unwrap().unwrap();
        if i == 0 && let Ok(expected) = std::env::var("TEST_APPEND_PROMPT") {
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["request"]["appendSystemPrompt"], expected);
        }
        answer(&line);
    }
}

fn sleeper() -> std::process::Command {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.env(ROLE, "sleeper");
    cmd
}

/// Start a child in the CLI's group and (Unix) one in a group of its own,
/// write their pids, write a line that is not UTF-8, answer control
/// requests, then on stdin EOF wait for the children (`outlive_eof`) or exit.
fn tree_cli(outlive_eof: bool) {
    let mut children = vec![sleeper().spawn().unwrap()];
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        children.push(sleeper().process_group(0).spawn().unwrap());
    }
    let pids: Vec<String> = children.iter().map(|c| c.id().to_string()).collect();
    std::fs::write(std::env::var(PID_FILE).unwrap(), pids.join(" ")).unwrap();
    for out in [&mut std::io::stdout() as &mut dyn Write, &mut std::io::stderr()] {
        out.write_all(b"\xff\xfe not utf-8\n").unwrap();
        out.flush().unwrap();
    }
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        answer(&line);
    }
    if outlive_eof {
        for child in &mut children {
            let _ = child.wait();
        }
    }
}

/// Take two prompts, then end both with one `result`, as the CLI does when
/// it merges prompts sent close together into one turn.
fn merged_cli() {
    handshake();
    let mut uuids = vec![];
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        if msg["type"] == "user" {
            uuids.push(msg["uuid"].clone());
        }
        if uuids.len() == 2 {
            break;
        }
    }
    for uuid in &uuids {
        emit(&serde_json::json!({ "type": "user", "isReplay": true, "uuid": uuid,
            "message": { "role": "user", "content": "hi" } }));
    }
    emit(&serde_json::json!({ "type": "result", "subtype": "success", "is_error": false,
        "user_message_uuids": uuids }));
    for _ in std::io::stdin().lock().lines().map_while(Result::ok) {}
}

/// Session `sess-<WHO>` calls tool `slow` with JSON-RPC id 0 (as every CLI's
/// first call is); session A cancels its request 0 right after.
fn mcp_cli() {
    handshake();
    let who = std::env::var(WHO).unwrap();
    emit(&serde_json::json!({ "type": "system", "subtype": "init", "session_id": format!("sess-{who}") }));
    let mcp = |id: &str, message: serde_json::Value| {
        serde_json::json!({ "type": "control_request", "request_id": id,
            "request": { "subtype": "mcp_message", "server_name": "srv", "message": message } })
    };
    emit(&mcp("m1", serde_json::json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/call",
        "params": { "name": "slow", "arguments": { "who": who } } })));
    if who == "A" {
        emit(&mcp("m2", serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": 0 } })));
    }
    for _ in std::io::stdin().lock().lines().map_while(Result::ok) {}
}

/// Start a child that inherits stdout, leave the next request unanswered
/// for a moment, then exit.
#[expect(clippy::zombie_processes, reason = "the child must outlive this fake CLI to hold stdout open")]
fn held_cli() {
    handshake();
    let child = sleeper().spawn().unwrap();
    std::fs::write(std::env::var(PID_FILE).unwrap(), child.id().to_string()).unwrap();
    std::thread::sleep(Duration::from_millis(1000));
}

/// List `permission_rules_live_reply_v1` only in the `system` init frame of a
/// turn, and write every permission rules request to `PID_FILE`, one per line.
fn live_rules_cli() {
    handshake();
    let mut file = std::fs::File::create(std::env::var(PID_FILE).unwrap()).unwrap();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        if msg["type"] == "user" {
            emit(&serde_json::json!({ "type": "system", "subtype": "init", "session_id": "s",
                "capabilities": ["permission_rules_live_reply_v1"] }));
            emit(&serde_json::json!({ "type": "result", "subtype": "success", "is_error": false,
                "user_message_uuids": [msg["uuid"]] }));
        }
        if msg["request"]["subtype"] == "list_permission_rules" {
            writeln!(file, "{}", msg["request"]).unwrap();
        }
        answer(&line);
    }
}

/// `liveReply` goes out only once the CLI has listed the capability, which a
/// detach and adopt keeps.
async fn permission_rules_live_follows_the_init_frame() {
    let file = pid_file("live_rules_cli");
    let env = [(PID_FILE, file.display().to_string())];
    let session = Session::spawn(opts("live_rules_cli", &env), Initialize::default()).await.expect("spawn");
    assert!(!session.supports("permission_rules_live_reply_v1"));
    assert!(session.permission_rules_live().await.is_err());

    let mut frames = session.subscribe();
    session.send_prompt(&claude_code_agent::protocol::UserMessage::text("go")).await.expect("send");
    let turn = async { while !matches!(&*frames.recv().await.expect("frame"), InboundMessage::Result(_)) {} };
    tokio::time::timeout(Duration::from_secs(10), turn).await.expect("the turn ends");
    session.permission_rules_live().await.expect("live rules");

    let (detached, pipes) = session.detach().await.expect("detach");
    let adopted = Session::adopt(detached, pipes, opts("live_rules_cli", &env)).await.expect("adopt");
    assert!(adopted.supports("permission_rules_live_reply_v1"), "the capability was lost");
    adopted.permission_rules().await.expect("stored rules");

    // The refused call sent nothing.
    let sent: Vec<serde_json::Value> = std::fs::read_to_string(&file)
        .expect("requests")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect();
    assert_eq!(sent, [
        serde_json::json!({ "subtype": "list_permission_rules", "liveReply": true }),
        serde_json::json!({ "subtype": "list_permission_rules" }),
    ]);
    adopted.close().await;
}

/// Write every frame after the handshake to `PID_FILE`, one per line. End a
/// context-only user message with an empty `result`, as the CLI does; leave
/// a prompt that starts a turn unanswered.
fn append_cli() {
    handshake();
    let file = std::env::var(PID_FILE).unwrap();
    let mut seen = String::new();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        seen.push_str(&line);
        seen.push('\n');
        std::fs::write(&file, &seen).unwrap();
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        if msg["type"] == "user" && msg["shouldQuery"] == false {
            emit(&serde_json::json!({ "type": "result", "subtype": "success", "is_error": false,
                "num_turns": 0, "user_message_uuids": [msg["uuid"]] }));
        }
    }
}

fn supersedes_cli() {
    handshake();
    let mut lines = std::io::stdin().lock().lines().map_while(Result::ok);
    // Wait for a prompt so the receiver is subscribed before emitting frames.
    let prompt: serde_json::Value = serde_json::from_str(&lines.next().unwrap()).unwrap();
    assert_eq!(prompt["type"], "user");

    let frame = |text| serde_json::json!({
        "type": "assistant",
        "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] },
        "parent_tool_use_id": null,
        "session_id": "test-session"
    });
    let mut original = frame("withdrawn");
    original["uuid"] = serde_json::json!(ORIGINAL_UUID);
    emit(&original);
    let mut replacement = frame("replacement");
    replacement["uuid"] = serde_json::json!(REPLACEMENT_UUID);
    replacement["supersedes"] = serde_json::json!([ORIGINAL_UUID]);
    emit(&replacement);
    emit(&frame("legacy"));
    for _ in lines {}
}

// ── checks ───────────────────────────────────────────────────────────────────

fn opts(role: &str, extra: &[(&str, String)]) -> SessionOptions {
    let mut env = vec![(ROLE.to_string(), role.to_string())];
    env.extend(extra.iter().map(|(k, v)| ((*k).to_string(), v.clone())));
    SessionOptions { binary: std::env::current_exe().unwrap(), env, ..Default::default() }
}

async fn assistant_frames_preserve_supersession() {
    let session = Session::spawn(opts("supersedes_cli", &[]), Initialize::default()).await.unwrap();
    let mut frames = session.subscribe();
    session
        .send(&serde_json::json!({ "type": "user", "message": { "role": "user", "content": "hi" } }))
        .await
        .unwrap();

    let mut transcript = std::collections::HashMap::new();
    for (uuid, supersedes, text) in [
        (Some(ORIGINAL_UUID), &[][..], "withdrawn"),
        (Some(REPLACEMENT_UUID), &[ORIGINAL_UUID][..], "replacement"),
        (None, &[][..], "legacy"),
    ] {
        let frame = tokio::time::timeout(Duration::from_secs(5), frames.recv()).await.unwrap().unwrap();
        let InboundMessage::Assistant(message) = frame.as_ref() else {
            panic!("expected assistant frame, got {frame:?}");
        };
        assert_eq!(message.uuid.as_deref(), uuid);
        assert_eq!(message.supersedes, supersedes);
        let [AssistantBlock::Text { text: actual_text }] = message.message.content.as_slice() else {
            panic!("expected one text block, got {:?}", message.message.content);
        };
        assert_eq!(actual_text, text);
        for id in &message.supersedes {
            transcript.remove(id);
        }
        if let Some(id) = &message.uuid {
            transcript.insert(id.clone(), actual_text.clone());
        }
    }
    assert_eq!(
        transcript,
        std::collections::HashMap::from([(REPLACEMENT_UUID.to_owned(), "replacement".to_owned())])
    );
    session.close().await;
}

fn pid_file(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("claude-code-agent-{name}-{}.pid", std::process::id()))
}

/// A detached CLI is adopted again: same process, and `close()` still ends it.
async fn detach_then_adopt_keeps_the_cli() {
    let session = Session::spawn(opts("idle_cli", &[]), Initialize::default()).await.expect("spawn idle cli");
    let pid = session.pid().expect("cli pid");
    // The idle CLI never ends a turn, so this prompt is still in flight at the detach.
    session.send_prompt(&claude_code_agent::protocol::UserMessage::text("held")).await.expect("send");
    let (detached, pipes) = session.detach().await.expect("detach");
    assert!(matches!(session.interrupt().await, Err(SessionError::Closed)));
    drop(session);
    let json = serde_json::to_value(&detached).expect("serialize");
    let mut keys: Vec<&str> = json.as_object().expect("object").keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, [
        "capabilities", "cli_version", "code_mode_active", "dynamic_grants", "initialize_response", "model",
        "next_request_id", "pid", "prompts", "retire", "session_id", "stdout",
    ]);
    let detached = serde_json::from_value(json).expect("deserialize");
    let adopted = Session::adopt(detached, pipes, opts("idle_cli", &[])).await.expect("adopt");
    assert_eq!(adopted.pid(), Some(pid));
    assert!(alive(pid));
    assert!(adopted.is_busy(), "the prompt in flight was lost across the detach");
    let mut frames = adopted.subscribe();
    adopted.interrupt().await.expect("the adopted CLI answers");
    let echo = tokio::time::timeout(Duration::from_secs(10), frames.recv()).await.expect("echo in time").expect("echo");
    assert!(matches!(&*echo, InboundMessage::User(user) if user.host_sent), "not the host's own prompt: {echo:?}");
    adopted.close().await;
    wait_for(|| (!alive(pid)).then_some(()));
}

async fn close_ends_process_tree(role: &str) {
    let file = pid_file(role);
    let session = Session::spawn(opts(role, &[(PID_FILE, file.display().to_string())]), Initialize::default())
        .await
        .expect("spawn fake cli");
    let cli_pid = session.pid().expect("cli pid");
    let children: Vec<u32> = wait_for(|| {
        let pids: Vec<u32> = std::fs::read_to_string(&file).ok()?.split_whitespace().filter_map(|p| p.parse().ok()).collect();
        (!pids.is_empty()).then_some(pids)
    });
    let mut all = children.clone();
    all.push(cli_pid);
    assert!(all.iter().all(|&p| alive(p)), "processes did not start");
    session.interrupt().await.expect("the reader outlives a line that is not UTF-8");
    session.close().await;
    let _ = std::fs::remove_file(&file);
    wait_for(|| all.iter().all(|&p| !alive(p)).then_some(()));
    let after = session.interrupt().await;
    assert!(matches!(after, Err(SessionError::Closed)), "got {after:?}");
    println!("fake_cli ({role}): close() ended the CLI ({cli_pid}) and its children {children:?}");
}

async fn merged_prompts_end_together() {
    let session = Session::spawn(opts("merged_cli", &[]), Initialize::default()).await.expect("spawn merged cli");
    let agent = Agent::new(session.clone());
    let streams = [agent.prompt("a").await.expect("send a"), agent.prompt("b").await.expect("send b")];
    for mut stream in streams {
        let end = tokio::time::timeout(Duration::from_secs(5), async {
            use tokio_stream::StreamExt;
            while let Some(ev) = stream.next().await {
                if matches!(ev, claude_code_agent::AgentEvent::Done(_) | claude_code_agent::AgentEvent::Error(_)) {
                    return Some(ev);
                }
            }
            None
        })
        .await
        .expect("merged turn must end");
        assert!(matches!(end, Some(claude_code_agent::AgentEvent::Done(_))), "got {end:?}");
    }
    assert!(!session.is_busy(), "one result answering two prompts must end both");
    session.close().await;
    println!("fake_cli: one result for two merged prompts ends both and leaves is_busy() false");
}

async fn mcp_cancel_stays_in_its_session() {
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let tool_log = log.clone();
    let tool = SdkTool::with_context(ToolDef { name: "slow".into(), ..Default::default() }, move |args, ctx: ToolContext| {
        let log = tool_log.clone();
        let who = args["who"].as_str().unwrap_or("?").to_string();
        log.lock().unwrap().push(format!("{who} in {}", ctx.session_id.unwrap_or_default()));
        let finished = Finished(log, who, false);
        async move {
            let mut finished = finished;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            finished.2 = true;
            ToolResult::text("done")
        }
    });
    let server = SdkMcpServer::new("srv").tool(tool);
    let spawn = |who: &str| {
        let mut o = opts("mcp_cli", &[(WHO, who.to_string())]);
        o.mcp_servers = vec![server.clone()];
        Session::spawn(o, Initialize::default())
    };
    let (a, b) = tokio::join!(spawn("A"), spawn("B"));
    let (a, b) = (a.expect("spawn A"), b.expect("spawn B"));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let mut seen = log.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen, ["A cancelled", "A in sess-A", "B done", "B in sess-B"]);
    a.close().await;
    b.close().await;
    println!("fake_cli: MCP cancel stayed in its session; tools saw their session ids");
}

/// Logs `<who> done` or, when dropped unfinished (cancelled), `<who> cancelled`.
struct Finished(Arc<Mutex<Vec<String>>>, String, bool);

impl Drop for Finished {
    fn drop(&mut self) {
        let outcome = if self.2 { "done" } else { "cancelled" };
        self.0.lock().unwrap().push(format!("{} {outcome}", self.1));
    }
}

async fn hung_cli_does_not_wedge_the_session() {
    let mut o = opts("hung_cli", &[]);
    o.control_timeout = Duration::from_secs(1);
    let session = Session::spawn(o, Initialize::default()).await.expect("spawn hung cli");
    // The CLI reads nothing more: fill the pipe and the stdin queue.
    let noise = serde_json::json!({ "type": "noise", "pad": "x".repeat(100_000) });
    while tokio::time::timeout(Duration::from_millis(200), session.send(&noise)).await.is_ok() {}

    let agent = Agent::new(session.clone());
    let dropped = tokio::time::timeout(Duration::from_millis(200), agent.prompt("hi")).await;
    assert!(dropped.is_err(), "prompt should block on the full stdin");
    assert!(!session.is_busy(), "a prompt dropped before its write must not count as in flight");

    let started = Instant::now();
    let interrupted = tokio::time::timeout(Duration::from_secs(10), session.interrupt()).await;
    assert!(
        matches!(interrupted, Ok(Err(SessionError::ControlTimeout(_)))),
        "interrupt() must time out on a full stdin, got {interrupted:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    session.close().await;
    println!("fake_cli: a hung CLI times out control requests and keeps is_busy() right");
}

async fn exit_fails_requests_while_stdout_is_held() {
    let file = pid_file("held");
    let mut o = opts("held_cli", &[(PID_FILE, file.display().to_string())]);
    o.control_timeout = Duration::from_secs(20);
    let session = Session::spawn(o, Initialize::default()).await.expect("spawn held cli");
    // Sent while the CLI runs; it exits without answering.
    let started = Instant::now();
    let reply = session.interrupt().await;
    let waited = started.elapsed();
    let holder: u32 = wait_for(|| std::fs::read_to_string(&file).ok()?.trim().parse().ok());
    kill(holder);
    let _ = std::fs::remove_file(&file);
    assert!(matches!(reply, Err(SessionError::ProcessExited { .. })), "got {reply:?}");
    assert!(waited < Duration::from_secs(4), "waited {waited:?} for a request to a dead CLI");
    println!("fake_cli: requests fail fast after exit while stdout is held open");
}

// ── helpers ──────────────────────────────────────────────────────────────────

async fn append_tool_call_pairs_and_waits() {
    let file = pid_file("append_cli");
    let session = Session::spawn(opts("append_cli", &[(PID_FILE, file.display().to_string())]), Initialize::default())
        .await
        .expect("spawn append cli");
    let call = claude_code_agent::ToolCall::new("toolu_page_1", "open_form", serde_json::json!({ "id": 7 }), "{\"form\":{}}");
    tokio::time::timeout(Duration::from_secs(5), session.append_tool_call(&call))
        .await
        .expect("append must return once the empty result answers it")
        .expect("append tool call");
    assert!(!session.is_busy(), "an appended message must not stay in flight");
    let frames: Vec<serde_json::Value> =
        std::fs::read_to_string(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(frames.len(), 2, "got {frames:?}");
    assert_eq!(frames[0]["type"], "assistant");
    assert_eq!(frames[0]["message"]["content"][0]["type"], "tool_use");
    assert_eq!(frames[0]["message"]["content"][0]["id"], "toolu_page_1");
    assert_eq!(frames[1]["type"], "user");
    assert_eq!(frames[1]["shouldQuery"], false);
    assert_eq!(frames[1]["message"]["content"][0]["tool_use_id"], "toolu_page_1");

    let agent = Agent::new(session.clone());
    let _turn = agent.prompt("a turn that never ends").await.expect("send prompt");
    let refused = session.append_tool_call(&call).await;
    assert!(matches!(refused, Err(SessionError::Busy)), "got {refused:?}");
    session.close().await;
    let _ = std::fs::remove_file(&file);
    println!("fake_cli: append_tool_call sends a paired tool_use/tool_result, waits for its result, refuses while busy");
}

/// An idle pooled session is closed after `idle_timeout`, and a cancelled
/// `warm` ends the CLI it was still starting.
async fn pool_ends_idle_and_abandoned_sessions() {
    use claude_code_agent::{PoolConfig, SessionPool};
    let pool = SessionPool::new(PoolConfig {
        max_sessions: 2,
        options: opts("idle_cli", &[]),
        idle_timeout: Some(Duration::from_millis(300)),
    });
    let lease = pool.acquire().await.expect("acquire");
    let pid = lease.pid().expect("pid");
    drop(lease);
    assert!(alive(pid), "a returned session stays for the next checkout");
    tokio::task::spawn_blocking(move || wait_for(|| (!alive(pid)).then_some(()))).await.unwrap();
    // The pool still serves checkouts after its idle sessions expired.
    let lease = pool.acquire().await.expect("acquire after expiry");
    assert_ne!(lease.pid(), Some(pid));
    lease.close().await;

    let file = pid_file("slow");
    let _ = std::fs::remove_file(&file);
    let slow = SessionPool::new(PoolConfig {
        max_sessions: 1,
        options: opts("slow_cli", &[(PID_FILE, file.display().to_string())]),
        idle_timeout: None,
    });
    let abandoned = tokio::time::timeout(Duration::from_millis(1500), slow.warm(1)).await;
    assert!(abandoned.is_err(), "the CLI never answers initialize");
    let started: u32 = std::fs::read_to_string(&file).expect("the CLI started").trim().parse().unwrap();
    tokio::task::spawn_blocking(move || wait_for(|| (!alive(started)).then_some(()))).await.unwrap();
    let _ = std::fs::remove_file(&file);
    println!("fake_cli: the pool closes idle sessions on time and ends a cancelled warm-up's CLI");
}

fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    // A zombie of another parent counts as gone once `ps` stops listing it
    // as running.
    let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
}

#[cfg(unix)]
fn kill(pid: u32) {
    let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
}

#[cfg(windows)]
fn kill(pid: u32) {
    let _ = std::process::Command::new("taskkill").args(["/PID", &pid.to_string(), "/F"]).status();
}

/// Exercise lifecycle observation with a real child, a loopback TCP connection
/// and CLI task frames. The PID is deliberately unrelated to the task ID.
fn activity_cli() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    client.write_all(&[3; 16384]).unwrap();
    peer.read_exact(&mut [0; 16384]).unwrap();
    let mut child = sleeper().spawn().unwrap();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
        let req = &frame["request"];
        match req["subtype"].as_str() {
            Some("initialize") => {
                assert_eq!(req["askWhenAutoModeCannotCheck"], true);
                assert!(std::env::args().any(|arg| arg == "--allow-account-switch"));
                assert_eq!(std::env::var("BASH_DEFAULT_BACKGROUND_TIMEOUT_MS").unwrap(), "1234");
            }
            Some("mcp_call") => {
                assert_eq!(req["soft_error_result"], true);
                for subtype in ["task_started", "task_progress", "task_updated"] {
                    emit(&serde_json::json!({"type":"system","subtype":subtype,"session_id":"unit",
                        "run_id":"run-A","task_id":"child-task","parent_task_id":"parent",
                        "patch":{"status":"paused"}}));
                }
            }
            Some("stop_task") => {
                assert_eq!(req["task_id"], "child-task");
                child.kill().unwrap();
                child.wait().unwrap();
                emit(&serde_json::json!({"type":"system","subtype":"task_notification",
                    "session_id":"unit","task_id":"child-task","run_id":"run-A","status":"stopped"}));
            }
            _ => {}
        }
        answer(&line);
    }
    let _ = child.kill();
    let _ = child.wait();
}

async fn observe_activity() {
    use claude_code_agent::{ChildProcessEvent, McpCall, SessionState, TaskStage};
    use claude_code_agent::resources::ResourceOptions;
    use tokio_stream::StreamExt;
    tokio::time::timeout(Duration::from_secs(20), async {
        let session = Session::spawn(SessionOptions {
            allow_account_switch: true, bash_default_background_timeout: Some(Duration::from_millis(1234)),
            ..opts("activity_cli", &[])
        }, Initialize { ask_when_auto_mode_cannot_check: Some(true), ..Default::default() }).await.unwrap();
        let root = session.pid().unwrap();
        let state = session.watch_state();
        let mut tasks = Box::pin(session.watch_tasks());
        let mut children = Box::pin(session.watch_children(Duration::from_millis(50)).unwrap());
        let Some(ChildProcessEvent::Observed(child)) = children.next().await else { panic!("missing child") };
        assert_eq!(child.parent_pid, root);
        let mut monitor = session.process_monitor(ResourceOptions { network: true, ..Default::default() });
        let first = monitor.sample().await.unwrap().unwrap();
        let row = first.processes.iter().find(|p| p.process.pid == root).unwrap();
        assert!(row.memory_bytes.unwrap() > 0);
        assert!(row.disk.is_some() && row.cpu_time_ms.is_some() && row.cpu_percent.is_none());
        assert!(first.processes.iter().any(|p| p.process.pid == child.pid));
        if std::env::var_os("CLAUDE_SDK_TEST_NETWORK_COUNTERS").is_some() {
            let net = row.network.expect("loopback connection should be visible");
            assert!(net.received >= 16384 && net.sent >= 16384);
        }
        tokio::time::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL).await;
        let second = monitor.sample().await.unwrap().unwrap();
        assert!(second.processes.iter().any(|p| p.process.pid == root && p.cpu_percent.is_some()));
        let mut observer = session.subscribe_bounded(1);
        session.mcp_call("test", serde_json::json!({}), McpCall {
            soft_error_result: true, ..Default::default()
        }).await.unwrap();
        assert!(observer.recv().await.is_some());
        assert!(observer.recv().await.is_none());
        assert!(observer.lagged());
        for stage in [TaskStage::Started, TaskStage::Progress, TaskStage::Updated] {
            let frame = tasks.next().await.unwrap();
            assert_eq!(frame.stage, stage);
            assert_eq!(frame.parent_task_id.as_deref(), Some("parent"));
            assert_eq!(frame.run_id.as_deref(), Some("run-A"));
            if stage == TaskStage::Updated { assert_eq!(frame.status.as_deref(), Some("paused")); }
        }
        session.stop_task("child-task").await.unwrap();
        assert_eq!(tasks.next().await.unwrap().status.as_deref(), Some("stopped"));
        loop {
            if let ChildProcessEvent::NoLongerObserved(gone) = children.next().await.unwrap() {
                assert_eq!((gone.pid, gone.start_time), (child.pid, child.start_time));
                break;
            }
        }
        let lean = session.process_monitor(ResourceOptions {
            cpu: false, memory: false, disk: false, network: false,
        });
        let mut samples = Box::pin(lean.track(Duration::from_secs(60)).unwrap());
        let only_identity = samples.next().await.unwrap().unwrap();
        assert!(only_identity.processes.iter().all(|p| p.cpu_time_ms.is_none()
            && p.memory_bytes.is_none() && p.disk.is_none() && p.network.is_none()));
        assert_eq!(*state.borrow(), SessionState::Running);
        session.close().await;
        assert_eq!(*state.borrow(), SessionState::Exited { code: Some(0) });
        assert!(children.next().await.is_none() && monitor.sample().await.unwrap().is_none());
        assert!(samples.next().await.is_none());
    }).await.expect("activity observer timed out");
}

fn settings_cli() {
    let args: Vec<_> = std::env::args().collect();
    let mut lines = std::io::stdin().lock().lines();
    let init: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    let request = &init["request"];
    assert_eq!(request["subtype"], "initialize");
    let mode = std::env::var(WHO).unwrap();
    let mut payload = serde_json::json!({});
    if mode == "argv" {
        assert!(args.windows(2).any(|pair| pair[0] == "--settings" && pair[1].contains("fixture")));
        assert!(request.get("settings").is_none());
    } else {
        assert!(args.iter().any(|arg| arg == "--initialize-fields=settings"));
        assert!(!args.iter().any(|arg| arg == "--settings" || arg.contains("fixture")));
        assert_eq!(request["settings"]["outputStyle"], "fixture");
        if mode != "missing" {
            payload["settings_applied"] = serde_json::json!(mode == "true");
        }
    }
    emit(&serde_json::json!({"type":"control_response", "response":{
        "subtype":"success", "request_id":init["request_id"], "response":payload
    }}));
    for line in lines {
        let line = line.unwrap();
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        if msg["request"]["subtype"] == "update_settings" {
            emit(&serde_json::json!({"type":"control_response", "response":{
                "subtype":"success", "request_id":msg["request_id"], "response":msg["request"]
            }}));
        } else {
            answer(&line);
        }
    }
}

async fn settings_handshake() {
    use claude_code_agent::{SettingsDelivery, SettingsSource};
    use serde_json::json;
    for mode in ["argv", "true", "false", "missing"] {
        let mut options = opts("settings_cli", &[(WHO, mode.into())]);
        options.settings = Some(json!({"outputStyle":"fixture"}));
        let init = Initialize::default();
        let result = if mode == "argv" {
            Session::spawn(options, init).await
        } else {
            Session::spawn_with_settings_delivery(options, init, SettingsDelivery::Initialize).await
        };
        if matches!(mode, "false" | "missing") {
            assert!(matches!(result, Err(SessionError::InitializeSettings(_))));
            continue;
        }
        let session = result.unwrap();
        assert_eq!(session.settings_applied(), (mode == "true").then_some(true));
        for (local, source) in [(true, "localSettings"), (false, "userSettings")] {
            assert_eq!(session.update_settings(local, json!({})).await.unwrap()["source"], source);
        }
        let settings = json!({"hasClaudeMdExternalIncludesApproved":"false"});
        let sent = session.update_settings_for(SettingsSource::ProjectConfig, settings.clone()).await.unwrap();
        assert_eq!(sent["source"], "projectConfig");
        assert_eq!(sent["settings"], settings);
        session.close().await;
    }
}

#[cfg(feature = "multi-account")]
fn accounts_cli() {
    use serde_json::json;
    handshake();
    let mut token = std::env::var("CLAUDE_CODE_OAUTH_TOKEN").unwrap();
    let mut turns = 0;
    let mut last = String::new();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        if msg["type"] == "update_environment_variables" {
            assert_eq!(msg["variables"]["CLAUDE_CODE_OAUTH_TOKEN"], "fixture-b");
            let ok = last != "deny";
            if ok {
                token = "fixture-b".into();
            }
            emit(&json!({"type":"control_response","response":{
                "subtype":if ok {"success"} else {"error"}, "request_id":msg["request_id"]
            }}));
        } else if msg["request"]["subtype"] == "get_usage" {
            emit(&json!({"type":"control_response","response":{"subtype":"success",
                "request_id":msg["request_id"],"response":{"rate_limits":{"seven_day":{"utilization":35}}}}}));
        } else if msg["type"] == "user" {
            turns += 1;
            last = msg["message"]["content"][0]["text"].as_str().unwrap().to_owned();
            emit(&json!({"type":"user","isReplay":true,"uuid":msg["uuid"],"message":msg["message"]}));
            if last == "hang" {
                continue;
            }
            let rejected = token == "fixture-a" && last != "hello";
            if rejected && last == "auth" {
                emit(&json!({"type":"assistant","error":"authentication_failed","message":{"role":"assistant",
                    "content":[{"type":"text","text":"synthetic refusal"}]}}));
            } else if rejected {
                if last == "lazy" {
                    emit(&json!({"type":"assistant","error":"rate_limit","message":{"role":"assistant",
                        "content":[{"type":"text","text":"synthetic refusal"}]}}));
                }
                if last == "delta" {
                    emit(&json!({"type":"stream_event","event":{"type":"content_block_delta",
                        "delta":{"type":"input_json_delta","partial_json":"{"}}}));
                }
                if last == "partial" {
                    emit(&json!({"type":"assistant","message":{"role":"assistant",
                        "content":[{"type":"text","text":"partial reply"}]}}));
                }
                emit(&json!({"type":"rate_limit_event","rate_limit_info":{
                    "status":"rejected","rateLimitType":"five_hour","utilization":1.0,"resetsAt":4102444800_u64
                }}));
            }
            emit(&json!({"type":"result","subtype":"success","is_error":rejected,
                "result":format!("{turns}-{last}"),"usage":{"input_tokens":3,"output_tokens":1}}));
        } else {
            answer(&line);
        }
    }
}

#[cfg(feature = "multi-account")]
async fn account_switching() {
    use claude_code_agent::multi_account::{AccountConfig, AccountManager, Error, Event};
    let manager = AccountManager::with_initialize(
        opts("accounts", &[("TEST_APPEND_PROMPT", "common".into())]),
        Initialize { append_system_prompt: Some("common".into()), ..Default::default() },
    );
    let mut config = AccountConfig::new("a", "A", "fixture-a");
    config.max_live_sessions = Some(1);
    config.idle_timeout = Some(Duration::from_millis(250));
    manager.add(config).unwrap();
    let mut held = manager.conversation(None);
    held.switch_to("a").await.unwrap();
    assert_eq!(manager.prompt("hello").await.unwrap_err(), Error::SessionLimit);
    assert_eq!(manager.check("a").await.unwrap_err(), Error::SessionLimit);
    assert_eq!(manager.remove("a"), Err(Error::Busy));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match manager.check("a").await {
                Err(Error::SessionLimit) => tokio::time::sleep(Duration::from_millis(20)).await,
                result => { result.unwrap(); break; }
            }
        }
    }).await.unwrap();
    assert_eq!(held.prompt("hello").await.unwrap_err(), Error::Interrupted);
    manager.shutdown().await;

    let lazy = AccountManager::new(opts("accounts", &[]));
    lazy.set_account_provider(|request| async move {
        use claude_code_agent::multi_account::AccountReason;
        let id = match request.reason {
            AccountReason::Unavailable => {
                assert!(request.tried.is_empty());
                "a"
            }
            AccountReason::AuthenticationFailed => unreachable!(),
            AccountReason::RateLimited => {
                assert_eq!(request.previous.as_deref(), Some("a"));
                assert_eq!(request.tried, ["a"]);
                "b"
            }
        };
        Ok(Some(AccountConfig::new(id, id, format!("fixture-{id}"))))
    })
    .unwrap();
    let mut lazy_chat = lazy.conversation(None);
    assert_eq!(lazy_chat.prompt("lazy").await.unwrap().result.as_deref(), Some("2-lazy"));
    assert_eq!(lazy_chat.account_id(), Some("b"));
    assert_eq!(lazy.list().len(), 2);
    lazy.shutdown().await;

    let managed = AccountManager::new(opts("accounts", &[]));
    for id in ["a", "b"] {
        managed.add(AccountConfig::new(id, id, format!("fixture-{id}"))).unwrap();
    }
    let mut auth_chat = managed.conversation(Some("a"));
    assert_eq!(auth_chat.prompt("auth").await.unwrap().result.as_deref(), Some("2-auth"));
    assert!(!managed.list()[0].enabled);
    assert!(tokio::time::timeout(Duration::from_millis(100), auth_chat.prompt("hang")).await.is_err());
    assert_eq!(managed.list()[1].running, 0);
    assert_eq!(auth_chat.prompt("next").await.unwrap_err(), Error::Interrupted);
    managed.shutdown().await;

    for (scenario, include_partial) in [("retry", false), ("partial", false), ("partial", true), ("delta", true), ("deny", false)] {
        let manager = AccountManager::new(SessionOptions { include_partial, ..opts("accounts", &[]) });
        let mut events = manager.subscribe();
        for id in ["a", "b"] {
            manager.add(AccountConfig::new(id, id, format!("fixture-{id}"))).unwrap();
        }
        let monitor = manager.clone();
        let watcher = tokio::spawn(async move { monitor.monitor(Duration::from_secs(300)).await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while manager.list()[1].last_checked.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(manager.list()[0].quota["seven_day"].utilization, Some(0.35));
        let mut chat = manager.conversation(Some("a"));
        assert_eq!(chat.prompt("hello").await.unwrap().result.as_deref(), Some("1-hello"));
        let result = chat.prompt(scenario).await;
        match scenario {
            "partial" | "delta" => assert_eq!(result.unwrap_err(), Error::Limited),
            "deny" => assert_eq!(result.unwrap_err(), Error::Switch),
            _ => {
                assert_eq!(result.unwrap().result.as_deref(), Some("3-retry"));
                assert_eq!(chat.account_id(), Some("b"));
                assert_eq!(chat.prompt("next").await.unwrap().result.as_deref(), Some("4-next"));
                assert_eq!(manager.list()[1].input_tokens, 6);
            }
        }
        let status = manager.list();
        assert_eq!((status[0].succeeded, status[0].failed, status[0].rate_limits), (1, 1, 1));
        assert_eq!(status[0].cooldown_until, Some(std::time::UNIX_EPOCH + Duration::from_secs(4102444800)));
        let mut switches = 0;
        while let Ok(event) = events.try_recv() {
            assert!(!format!("{event:?}").contains("fixture-"));
            if let Event::Switched { conversation, from, to } = event {
                assert_eq!(conversation, chat.id());
                assert_eq!((from.as_str(), to.as_str()), ("a", "b"));
                switches += 1;
            }
        }
        assert_eq!(switches, usize::from(scenario == "retry"));
        manager.shutdown().await;
        watcher.await.unwrap().unwrap();
    }
}

#[cfg(feature = "runtime")]
fn runtime_cli() {
    use serde_json::json;
    let args: Vec<_> = std::env::args().collect();
    let arg = |key: &str| args.windows(2).find(|p| p[0] == key).map(|p| p[1].as_str());
    assert_eq!(arg("--max-budget-usd"), Some("0.5"));
    assert_eq!(arg("--model"), Some("opus"));
    assert!(args.iter().all(|v| v != "--worktree"));
    assert!(args.iter().any(|v| v == "--fork-session"));
    assert_eq!(arg("--resume"), Some("source"));
    assert_eq!(arg("--resume-session-at"), Some("point"));
    handshake();
    let mut compacted = false;
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        if msg["request"]["subtype"] == "get_context_usage" {
            emit(&json!({"type":"control_response","response":{"subtype":"success",
                "request_id":msg["request_id"],"response":{"totalTokens":95,"maxTokens":100}}}));
        } else if msg["type"] == "user" {
            let text = msg["message"]["content"][0]["text"].as_str().unwrap();
            emit(&json!({"type":"user","isReplay":true,"uuid":msg["uuid"],"message":msg["message"]}));
            if text.starts_with("/compact ") {
                compacted = true;
            } else {
                assert!(compacted);
            }
            if text == "repeat" {
                for id in ["call1","call2"] {
                    emit(&json!({"type":"assistant","message":{"role":"assistant","content":[
                        {"type":"tool_use","id":id,"name":"Read","input":{"file_path":"same"}}]}}));
                }
            }
            emit(&json!({"type":"result","session_id":"fork","subtype":"success","result":text,
                "total_cost_usd":0.125,"usage":{"input_tokens":10,"output_tokens":5}}));
        } else {
            answer(&line);
        }
    }
}

#[cfg(feature = "runtime")]
async fn runtime_turns() {
    use claude_code_agent::runtime::{Checkpoint, Complexity, ContextPolicy, Error, Job, Runtime};
    let dir = tempfile::tempdir().unwrap();
    let mut options = opts("runtime_cli", &[("TEST_APPEND_PROMPT", "role".into())]);
    options.record = Some(dir.path().join("trace.jsonl"));
    let rt = Runtime::start(Default::default(), options).await.unwrap();
    let mut job = Job::new("branch").branch(Checkpoint { session: "source".into(), message: Some("point".into()) });
    job.context = Some(ContextPolicy::default());
    job.append_system_prompt = Some("role".into());
    job.cap = 500_000;
    job.complexity = Complexity::Complex;
    let result = rt.run(job.clone()).await.unwrap();
    assert_eq!(result.session.as_deref(), Some("fork"));
    assert_eq!(result.text, "branch");
    let recording = claude_code_agent::replay::Recording::load(result.recording.unwrap()).await.unwrap();
    assert_eq!(recording.turns.len(), 2);
    assert_eq!((result.cost, result.tokens), (125_000, 15));
    job.prompt = "repeat".into();
    job.loop_limit = 2;
    assert_eq!(rt.run(job).await, Err(Error::Loop));
    rt.shutdown().await.unwrap();
}
