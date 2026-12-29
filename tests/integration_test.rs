//! End-to-end tests against the real `claude` binary (needs credentials).
//! Run: cargo test --test integration_test -- --ignored --nocapture
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use claude_code_agent::protocol::{HookEventKind, HookOutput, PermissionMode, ToolDecision};
use claude_code_agent::{
    Agent, AgentEvent, CanUseTool, HookRegistry, InboundMessage, Initialize, SdkMcpServer, Session,
    SessionOptions, TurnResult,
};
use tokio_stream::StreamExt;

/// Run one turn; return (text, tool names used, result).
async fn turn(agent: &Agent, prompt: &str) -> (String, Vec<String>, TurnResult) {
    let mut stream = agent.prompt(prompt).await.expect("send prompt");
    let (mut text, mut tools) = (String::new(), vec![]);
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::Text(t) => text.push_str(&t),
            AgentEvent::ToolUse { name, .. } => tools.push(name),
            AgentEvent::Done(r) => return (text, tools, r),
            AgentEvent::Error(e) => panic!("turn failed: {e}"),
            _ => {}
        }
    }
    panic!("stream ended without a result");
}

#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn prompt_round_trip() {
    let opts = SessionOptions { include_partial: true, ..Default::default() };
    let session = Session::spawn(opts, Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session);

    let (text, _, result) = turn(&agent, "say hi back in exactly one word, nothing else").await;

    eprintln!("text={text:?} cost=${:.4}", result.total_cost_usd.unwrap_or(0.0));
    assert!(!text.trim().is_empty(), "no text received");
    assert!(agent.session().session_id().is_some(), "session id not captured");
}

/// An SDK hook blocks Bash; a can_use_tool handler denies Write.
/// Neither tool may take effect, and both callbacks must have run.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn hook_and_permission_callbacks_gate_tools() {
    let dir = std::env::temp_dir().join(format!("claude-code-agent-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let marker = dir.join("marker.txt");

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let perm_calls = Arc::new(AtomicUsize::new(0));

    let mut hooks = HookRegistry::new();
    let hc = hook_calls.clone();
    hooks.on(HookEventKind::PreToolUse, Some("Bash"), move |p| {
        hc.fetch_add(1, Ordering::SeqCst);
        async move {
            assert_eq!(p.tool_name.as_deref(), Some("Bash"));
            HookOutput::block("Bash is disabled by the SDK hook")
        }
    });

    let pc = perm_calls.clone();
    let can_use_tool = CanUseTool::new(move |req| {
        pc.fetch_add(1, Ordering::SeqCst);
        async move { ToolDecision::deny(format!("{} denied by SDK handler", req.tool_name)) }
    });

    let opts = SessionOptions {
        cwd: Some(dir.clone()),
        permission_mode: Some(PermissionMode::Default),
        hooks,
        can_use_tool: Some(can_use_tool),
        ..Default::default()
    };
    let session = Session::spawn(opts, Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session);

    let (text, tools, _) = turn(
        &agent,
        &format!(
            "Do both steps, one tool call each, no retries with other tools: \
             1) run `touch {m}` with the Bash tool; \
             2) create {m} with the Write tool containing 'x'. \
             Then report what happened in one sentence.",
            m = marker.display()
        ),
    )
    .await;
    eprintln!("tools={tools:?}\ntext={text}");

    assert!(tools.iter().any(|t| t == "Bash"), "model never called Bash");
    assert!(hook_calls.load(Ordering::SeqCst) >= 1, "PreToolUse hook never fired");
    assert!(perm_calls.load(Ordering::SeqCst) >= 1, "can_use_tool never fired");
    assert!(!marker.exists(), "a gated tool still created the file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// close() ends the process; reconnect() resumes the transcript.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn close_and_reconnect_keeps_transcript() {
    let session = Session::spawn(SessionOptions::default(), Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session.clone());
    turn(&agent, "Remember the codeword PELICAN-42. Reply only: ok").await;
    let id = session.session_id().expect("session id").to_string();

    let pid = session.initialize_response().and_then(|r| r["pid"].as_i64()).expect("pid");
    let code = session.close().await;
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(!alive, "CLI pid {pid} still running after close() (exit code {code:?})");

    let resumed = Session::reconnect(&id, SessionOptions::default(), Initialize::default())
        .await
        .expect("reconnect");
    let (text, _, _) = turn(&Agent::new(resumed), "What was the codeword? Reply with it only.").await;
    eprintln!("resumed text={text:?}");
    assert!(text.contains("PELICAN-42"), "transcript not resumed");
}

/// Look up a secret only this process knows, so the answer proves the tool ran.
#[claude_code_agent_macros::claude_tool]
async fn vault_lookup(key: String) -> Result<String, String> {
    match key.as_str() {
        "launch" => Ok("ZEBRA-7731".into()),
        other => Err(format!("unknown key {other}")),
    }
}

/// Claude calls an in-process #[claude_tool] function through the SDK MCP bridge.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn sdk_mcp_tool_is_called_by_claude() {
    let opts = SessionOptions {
        mcp_servers: vec![SdkMcpServer::new("vault").tool(vault_lookup_tool())],
        ..Default::default()
    };
    let session = Session::spawn(opts, Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session);

    let (text, tools, _) = turn(
        &agent,
        "Use the vault_lookup tool with key \"launch\" and reply with the value only.",
    )
    .await;
    eprintln!("tools={tools:?} text={text:?}");

    assert!(tools.iter().any(|t| t == "mcp__vault__vault_lookup"), "tool not called");
    assert!(text.contains("ZEBRA-7731"), "tool result not used");
}

/// /compact with instructions: PreCompact hook sees them, the stream reports
/// Compacted, and the session keeps working afterwards.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn compact_with_instructions() {
    let seen = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let mut hooks = HookRegistry::new();
    let s = seen.clone();
    hooks.on(HookEventKind::PreCompact, None, move |p| {
        if let Ok(mut g) = s.lock() {
            *g = p.extra.get("custom_instructions").cloned();
        }
        async { HookOutput::allow() }
    });
    let session = Session::spawn(SessionOptions { hooks, ..Default::default() }, Initialize::default())
        .await
        .expect("spawn");
    let agent = Agent::new(session);
    turn(&agent, "Remember the codeword OSPREY-9. Reply only: ok").await;

    let mut stream = claude_code_agent::compaction::compact(&agent, Some("keep the codeword"))
        .await
        .expect("compact");
    let mut compacted = None;
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::Compacted { trigger, pre_tokens, .. } => compacted = Some((trigger, pre_tokens)),
            AgentEvent::Done(_) | AgentEvent::Error(_) => break,
            _ => {}
        }
    }
    eprintln!("compacted={compacted:?} hook_saw={:?}", seen.lock().map(|g| g.clone()));
    let (trigger, _) = compacted.expect("no Compacted event");
    assert_eq!(trigger, "manual");
    assert_eq!(
        seen.lock().ok().and_then(|g| g.clone()),
        Some(serde_json::json!("keep the codeword"))
    );

    let (text, _, _) = turn(&agent, "What was the codeword? Reply with it only.").await;
    assert!(text.contains("OSPREY-9"), "codeword lost after compaction: {text:?}");
}

/// A recorded live session replays to the same events without a process.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn record_then_replay() {
    let path = std::env::temp_dir().join(format!("claude-code-agent-rec-{}.jsonl", std::process::id()));
    let opts = SessionOptions { record: Some(path.clone()), ..Default::default() };
    let live = Session::spawn(opts, Initialize::default()).await.expect("spawn");
    let (live_text, _, live_result) = turn(&Agent::new(live.clone()), "Reply with exactly: replay works").await;
    live.close().await;

    let replayed = claude_code_agent::replay::replay(&path, SessionOptions::default()).await.expect("replay");
    assert_eq!(replayed.initialize_response(), live.initialize_response());
    let agent = Agent::new(replayed);
    let (text, _, result) = turn(&agent, "anything").await;
    assert_eq!(text, live_text);
    assert_eq!(result.total_cost_usd, live_result.total_cost_usd);

    // No recorded turn left → the stream reports an error instead of hanging.
    let mut stream = agent.prompt("again").await.expect("send");
    let mut last = None;
    while let Some(ev) = stream.next().await {
        last = Some(ev);
    }
    assert!(matches!(last, Some(AgentEvent::Error(_))), "got {last:?}");
    let _ = std::fs::remove_file(&path);
}

/// background_tasks_changed snapshots decode into BackgroundTask.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn background_task_snapshots_decode() {
    let session = Session::spawn(SessionOptions::default(), Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session);
    let mut stream = agent
        .prompt("Run `sleep 3` with the Bash tool using run_in_background: true, then reply only: started")
        .await
        .expect("send");
    let mut tasks = vec![];
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::BackgroundTasks(t) => tasks.extend(t),
            AgentEvent::Done(_) | AgentEvent::Error(_) => break,
            _ => {}
        }
    }
    eprintln!("tasks={tasks:?}");
    assert!(tasks.iter().any(|t| !t.task_id.is_empty() && t.task_type.contains("bash")), "no bash task seen");
}

/// Two prompts sent back to back on one session: the CLI queues the second,
/// and each stream must hold only its own turn.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn concurrent_prompts_get_their_own_turns() {
    let session = Session::spawn(SessionOptions::default(), Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session);
    let s1 = agent.prompt("Reply with exactly: alpha").await.expect("send 1");
    let s2 = agent.prompt("Reply with exactly: bravo").await.expect("send 2");
    let collect = |mut s: claude_code_agent::agent::AgentStream| async move {
        let mut text = String::new();
        while let Some(ev) = s.next().await {
            match ev {
                AgentEvent::Text(t) => text.push_str(&t),
                AgentEvent::Done(_) | AgentEvent::Error(_) => break,
                _ => {}
            }
        }
        text
    };
    let (t1, t2) = tokio::join!(collect(s1), collect(s2));
    eprintln!("t1={t1:?} t2={t2:?}");
    assert!(t1.contains("alpha") && !t1.contains("bravo"), "stream 1: {t1:?}");
    assert!(t2.contains("bravo") && !t2.contains("alpha"), "stream 2: {t2:?}");
}

/// A background Bash task keeps the CLI alive after stdin closes; close() must
/// still end the CLI and the task's processes (they share its process group).
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn close_ends_cli_and_background_children() {
    let secs = 400 + std::process::id() % 100;
    let session = Session::spawn(SessionOptions::default(), Initialize::default()).await.expect("spawn");
    let agent = Agent::new(session.clone());
    let prompt = format!("Run `sleep {secs}` with the Bash tool using run_in_background: true, then reply only: started");
    let _ = turn(&agent, &prompt).await;
    let sleepers = || {
        let out = std::process::Command::new("pgrep").args(["-f", &format!("sleep {secs}")]).output().expect("pgrep");
        String::from_utf8_lossy(&out.stdout).split_whitespace().map(str::to_owned).collect::<Vec<_>>()
    };
    assert!(!sleepers().is_empty(), "background sleep never started");

    let started = std::time::Instant::now();
    let code = session.close().await;
    eprintln!("close took {:?}, exit={code:?}", started.elapsed());
    assert!(!session.is_alive(), "CLI still alive after close");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(sleepers().is_empty(), "background children survived: {:?}", sleepers());
}

/// A failed API call arrives as `subtype:"success", is_error:true`; the
/// stream must end with Error carrying the CLI's message, not Done.
#[tokio::test]
#[ignore = "requires a real claude binary"]
async fn api_error_ends_turn_with_error() {
    let opts = SessionOptions { model: Some("claude-nonexistent-9".into()), ..Default::default() };
    let session = Session::spawn(opts, Initialize::default()).await.expect("spawn");
    let mut stream = Agent::new(session).prompt("hi").await.expect("send");
    let mut outcome = None;
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::Done(_) => outcome = Some(Err("Done".to_string())),
            AgentEvent::Error(e) => outcome = Some(Ok(e)),
            _ => {}
        }
    }
    let error = outcome.expect("no result").expect("turn reported Done");
    eprintln!("error={error:?}");
    assert_eq!(error.kind, claude_code_agent::protocol::TurnErrorKind::Api);
    assert!(error.message.contains("claude-nonexistent-9"), "{error}");
}

/// A tool call the host appended is seen by the model on the next prompt,
/// and again after the session is resumed.
#[tokio::test]
#[ignore = "requires a real claude binary and valid credentials"]
async fn appended_tool_call_is_seen_and_resumed() {
    let session = Session::spawn(SessionOptions::default(), Initialize::default()).await.expect("spawn");
    let call = claude_code_agent::ToolCall::new(
        "toolu_host_lookup_1",
        "lookup_codeword",
        serde_json::json!({ "vault": "blue" }),
        "The codeword is HERON-77.",
    );
    session.append_tool_call(&call).await.expect("append tool call");
    let agent = Agent::new(session.clone());
    let (text, _, _) = turn(&agent, "What codeword did the lookup_codeword call return? Reply with it only.").await;
    eprintln!("text={text:?}");
    assert!(text.contains("HERON-77"), "appended tool call not seen");

    let id = session.session_id().expect("session id");
    session.close().await;
    let resumed = Session::reconnect(&id, SessionOptions::default(), Initialize::default()).await.expect("reconnect");
    let (text, _, _) = turn(&Agent::new(resumed), "Repeat that codeword. Reply with it only.").await;
    eprintln!("resumed text={text:?}");
    assert!(text.contains("HERON-77"), "appended tool call not resumed");
}

#[test]
fn informational_system_message_tag() {
    use serde_json::json;

    for (tag, expected) in [
        (Some(json!("skill_shell_hook")), Some("skill_shell_hook")),
        (None, None),
        (Some(json!(42)), None),
        (Some(json!("future_feature")), Some("future_feature")),
    ] {
        let mut frame = json!({
            "type": "system",
            "subtype": "informational",
            "session_id": "test-session",
            "uuid": "1a2b3c4d-1234-4234-8234-123456789abc",
            "content": "test denial",
            "level": "notice",
        });
        if let Some(tag) = &tag {
            frame["tag"] = tag.clone();
        }

        let message = serde_json::from_str::<InboundMessage>(&frame.to_string()).unwrap();
        let InboundMessage::System(system) = message else {
            panic!("expected a system frame, got {message:?}");
        };
        assert_eq!(system.tag(), expected);
        assert_eq!(system.extra.get("tag"), tag.as_ref());
    }
}

/// Runs the installed CLI against a local endpoint. No account or model is used.
#[tokio::test]
#[ignore = "requires a real CLI with Interrupt and PreSkillShellCommand"]
async fn recent_sdk_hook_callbacks() -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio::time::{Duration, timeout};

    let dir = std::env::temp_dir().join(format!("sdk-hooks-{}", uuid::Uuid::new_v4()));
    let skill = dir.join(".claude/skills/probe");
    std::fs::create_dir_all(&skill)?;
    std::fs::write(skill.join("SKILL.md"),
        "---\nname: probe\ndescription: Test inline shell hook\n---\n!`echo fixture`\n")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (requests, mut pending) = mpsc::unbounded_channel();
    let mock = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut line = String::new();
                BufReader::new(&mut socket).read_line(&mut line).await.ok()?;
                if line.starts_with("POST /v1/messages ") || line.starts_with("POST /v1/messages?") {
                    requests.send(socket).ok()?;
                } else {
                    socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.ok()?;
                }
                Some(())
            });
        }
    });
    let result = timeout(Duration::from_secs(25), async {
        let (observed, mut events) = mpsc::unbounded_channel();
        let mut hooks = HookRegistry::new();
        let skill_events = observed.clone();
        hooks.on(HookEventKind::PreSkillShellCommand, Some("Bash"), move |payload| {
            let _ = skill_events.send(payload);
            async { HookOutput::deny_skill_shell_command("test denial") }
        });
        hooks.on(HookEventKind::Interrupt, Some("user"), move |payload| {
            let _ = observed.send(payload);
            async { HookOutput::allow() }
        });
        let session = Session::spawn(SessionOptions {
            cwd: Some(dir.clone()), hooks, strict_mcp_config: true, persist_session: false,
            clear_env: true, env: vec![
                ("PATH".into(), std::env::var("PATH")?),
                ("HOME".into(), dir.to_string_lossy().into_owned()),
                ("ANTHROPIC_API_KEY".into(), "local-fixture".into()),
                ("ANTHROPIC_BASE_URL".into(), endpoint.clone()),
                ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()),
            ], ..Default::default()
        }, Initialize::default()).await?;
        let agent = Agent::new(session.clone());
        let mut frames = session.subscribe();
        let _turn = agent.prompt("/probe").await?;
        let payload = events.recv().await.unwrap();
        assert_eq!(payload.command_name(), Some("probe"));
        assert_eq!(payload.invoked_by(), Some("user"));
        match session.cli_version() {
            Some("2.1.341") => assert!(payload.model().is_none()),
            Some("2.1.345" | "2.1.346") => {
                assert!(payload.model().is_some());
                assert!(payload.context_window_size().is_some_and(|size| size > 0));
            }
            _ => {}
        }
        loop {
            let frame = frames.recv().await.expect("CLI exited before reporting the denial");
            if let InboundMessage::System(system) = &*frame
                && system.tag() == Some("skill_shell_hook")
            {
                assert!(system.extra["content"].as_str().unwrap().contains("test denial"));
                break;
            }
        }
        let _held_request = pending.recv().await.unwrap();
        let mut monitor = session.process_monitor(claude_code_agent::resources::ResourceOptions {
            network: true, ..Default::default()
        });
        let snapshot = monitor.sample().await?.expect("live session");
        let cli = snapshot.processes.iter().find(|p| Some(p.process.pid) == session.pid()).unwrap();
        assert!(cli.memory_bytes.is_some_and(|bytes| bytes > 0));
        if std::env::var_os("CLAUDE_SDK_TEST_NETWORK_COUNTERS").is_some() {
            assert!(cli.network.is_some_and(|bytes| bytes.sent > 0));
        }
        session.interrupt().await?;
        let payload = events.recv().await.unwrap();
        assert_eq!((payload.source(), payload.reason(), payload.via()),
            (Some("user"), Some("stop"), Some("client")));
        session.close().await;
        Ok::<_, anyhow::Error>(())
    }).await;
    mock.abort();
    std::fs::remove_dir_all(dir)?;
    result?
}

#[tokio::test]
#[ignore = "requires a CLI supporting initialize settings, no credentials"]
async fn initialize_settings_delivery() -> anyhow::Result<()> {
    use claude_code_agent::{SettingsDelivery, SettingsSource};
    use serde_json::json;
    let dir = std::env::temp_dir().join(format!("sdk-settings-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("settings.json"), r#"{"outputStyle":"sdk-fixture"}"#)?;
    let options = SessionOptions {
        cwd: Some(dir.clone()), settings: Some(json!("settings.json")),
        clear_env: true, strict_mcp_config: true, persist_session: false,
        env: vec![
            ("PATH".into(), std::env::var("PATH")?),
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("CLAUDE_CONFIG_DIR".into(), dir.to_string_lossy().into_owned()),
            ("ANTHROPIC_API_KEY".into(), "local-fixture".into()),
            ("ANTHROPIC_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()),
        ], ..Default::default()
    };
    let session = Session::spawn_with_settings_delivery(
        options, Initialize::default(), SettingsDelivery::Initialize,
    ).await?;
    assert_eq!(session.settings_applied(), Some(true));
    assert_eq!(session.get_settings().await?["effective"]["outputStyle"], "sdk-fixture");
    session.update_settings_for(SettingsSource::ProjectConfig,
        json!({"hasClaudeMdExternalIncludesApproved":"false"})).await?;
    session.close().await;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

/// Inspect the actual model request made by the installed CLI, without a live account.
#[tokio::test]
#[ignore = "requires Claude Code, uses a loopback fixture"]
async fn native_session_controls() -> anyhow::Result<()> {
    use claude_code_agent::{McpCall, SdkTool, ToolDef, ToolResult, UserMessage};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::{Duration, timeout};

    let dir = std::env::temp_dir().join(format!("sdk-controls-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let opts = SessionOptions {
        cwd: Some(dir.clone()), model: Some("haiku".into()), setting_sources: Some(vec![]),
        clear_env: true, strict_mcp_config: true, persist_session: false,
        dynamic_mcp_permissions: true,
        #[cfg(target_os = "macos")]
        track_shell_children: true,
        #[cfg(unix)]
        settings: Some(json!({"hooks":{"SessionStart":[{"hooks":[{
            "type":"command","command":"nohup /bin/sleep 30 </dev/null >/dev/null 2>&1 & echo $! > sleeper.pid"
        }]}]}})),
        env: vec![
            ("PATH".into(), std::env::var("PATH")?),
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("CLAUDE_CONFIG_DIR".into(), dir.to_string_lossy().into_owned()),
            ("ANTHROPIC_API_KEY".into(), "local-fixture".into()),
            ("ANTHROPIC_BASE_URL".into(), format!("http://{}", listener.local_addr()?)),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()),
        ], ..Default::default()
    };
    let check = timeout(Duration::from_secs(30), async {
        assert!(opts.auth().logged_in().await?);
        let init = Initialize { system_prompt_snapshot: Some(false), ..Default::default() };
        let session = Session::spawn(opts, init).await?;
        let tool = SdkTool::new(ToolDef { name: "echo".into(), ..Default::default() }, |_| async {
            ToolResult::text("ok")
        });
        let server = SdkMcpServer::new("local").tool(tool).resource("ui://local/help", "text/plain", "help");
        let reply = session.set_mcp_servers_with_permissions(
            vec![server], Default::default(), vec!["mcp__local__echo".into()],
        ).await?;
        assert!(reply["errors"].is_null() || reply["errors"] == json!({}), "{reply}");
        let result = session.mcp_call("mcp__local__echo", json!({}), McpCall::default()).await?;
        assert_eq!(result["content"][0]["text"], "ok");
        assert_eq!(session.mcp_read_resource("local", "ui://local/help").await?["contents"][0]["text"], "help");
        session.set_system_prompt("SYSTEM_FIXTURE_489").await?;
        let mut frames = session.subscribe();
        let time = "2024-01-01T00:00:00Z";
        session.send_prompt(&UserMessage::text("TURN_FIXTURE_489").with_timestamp(time)).await?;
        let mut requested_tool = false;
        let request = loop {
            let (mut socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") && reader.read_line(&mut headers).await? > 0 {}
            let size = headers.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
            }).unwrap_or(0);
            let mut body = vec![0; size];
            reader.read_exact(&mut body).await?;
            let Ok(req) = serde_json::from_slice::<Value>(&body) else { continue };
            if !headers.starts_with("POST /v1/messages") || !req["messages"].to_string().contains("TURN_FIXTURE_489") {
                continue;
            }
            let mut events = [
                json!({"type":"message_start","message":{"id":"msg_probe","type":"message","role":"assistant",
                    "model":"claude-haiku-4-5","content":[],"stop_reason":null,"stop_sequence":null,
                    "usage":{"input_tokens":5,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},
                    "usage":{"output_tokens":1}}),
                json!({"type":"message_stop"}),
            ];
            if !requested_tool {
                events[1]["content_block"] = json!({"type":"tool_use","id":"toolu_123","name":"mcp__local__echo","input":{}});
                events[2]["delta"] = json!({"type":"input_json_delta","partial_json":"{}"});
                events[4]["delta"]["stop_reason"] = "tool_use".into();
            }
            let data: String = events.iter()
                .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
                .collect();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len());
            socket.write_all(response.as_bytes()).await?;
            if requested_tool {
                let valid = req["messages"].as_array().unwrap().iter().any(|m| {
                    m["content"].as_array().is_some_and(|items| items.iter().any(|item| {
                        item["tool_use_id"] == "toolu_123" && item["is_error"] != true && item["content"].to_string().contains("ok")
                    }))
                });
                assert!(valid, "missing successful tool response");
                break req;
            }
            requested_tool = true;
        };
        assert!(request["model"].as_str().is_some_and(|m| m.contains("haiku")));
        assert!(request["system"].to_string().contains("SYSTEM_FIXTURE_489"));
        let mut echo = false;
        while let Some(frame) = frames.recv().await {
            match &*frame {
                InboundMessage::User(u) if u.is_replay == Some(true) => echo = u.created_at() == Some(time),
                InboundMessage::Result(_) => break,
                _ => {}
            }
        }
        assert!(echo);
        assert!(session.code_mode_active().is_some());
        #[cfg(unix)]
        let sleeper = {
            let id = std::fs::read_to_string(dir.join("sleeper.pid"))?.trim().parse::<i32>()?;
            assert!(id > 1);
            let pid = nix::unistd::Pid::from_raw(id);
            assert!(nix::sys::signal::kill(pid, None).is_ok());
            pid
        };
        session.close().await;
        #[cfg(unix)]
        if nix::sys::signal::kill(sleeper, None).is_ok() {
            let _ = nix::sys::signal::kill(sleeper, nix::sys::signal::Signal::SIGTERM);
            anyhow::bail!("nohup sleeper was still running");
        }
        anyhow::Ok(())
    }).await;
    std::fs::remove_dir_all(dir)?;
    check?
}

/// A conversation put to sleep and woken runs in a new process that still
/// holds the first turn: the installed CLI resumes its own transcript.
#[tokio::test]
#[ignore = "requires Claude Code, uses a loopback fixture"]
async fn durable_session_resumes_the_conversation() -> anyhow::Result<()> {
    use claude_code_agent::DurableSession;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::{Duration, timeout};

    let dir = std::env::temp_dir().join(format!("sdk-durable-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    // Model requests that carried a prompt of this test, in order.
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = requests.clone();
    let api = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") && reader.read_line(&mut headers).await.unwrap_or(0) > 0 {}
            let size = headers.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
            }).unwrap_or(0);
            let mut body = vec![0; size];
            if reader.read_exact(&mut body).await.is_err() { continue }
            let Ok(request) = serde_json::from_slice::<Value>(&body) else { continue };
            let messages = request["messages"].to_string();
            if !headers.starts_with("POST /v1/messages") || !messages.contains("DURABLE_") { continue }
            seen.lock().unwrap().push(messages);
            let events = [
                json!({"type":"message_start","message":{"id":"msg_probe","type":"message","role":"assistant",
                    "model":"claude-haiku-4-5","content":[],"stop_reason":null,"stop_sequence":null,
                    "usage":{"input_tokens":5,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},
                    "usage":{"output_tokens":1}}),
                json!({"type":"message_stop"}),
            ];
            let data: String = events.iter()
                .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
                .collect();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len());
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let opts = SessionOptions {
        cwd: Some(dir.clone()), model: Some("haiku".into()), setting_sources: Some(vec![]),
        clear_env: true, strict_mcp_config: true, tools: Some(vec![]),
        env: vec![
            ("PATH".into(), std::env::var("PATH")?),
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("CLAUDE_CONFIG_DIR".into(), dir.to_string_lossy().into_owned()),
            ("ANTHROPIC_API_KEY".into(), "local-fixture".into()),
            ("ANTHROPIC_BASE_URL".into(), format!("http://{address}")),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()),
        ], ..Default::default()
    };
    let check = timeout(Duration::from_secs(90), async {
        let chat = DurableSession::new(opts, Initialize::default(), None);
        let ask = |text: &'static str| {
            let chat = chat.clone();
            async move {
                let mut stream = chat.prompt(text).await?;
                let mut said = String::new();
                while let Some(event) = stream.next().await {
                    match event {
                        AgentEvent::Text(t) => said.push_str(&t),
                        AgentEvent::Done(_) => break,
                        AgentEvent::Error(e) => anyhow::bail!("turn failed: {e}"),
                        _ => {}
                    }
                }
                anyhow::Ok(said)
            }
        };
        assert_eq!(ask("DURABLE_FIRST").await?, "ok");
        let first = chat.session().await?;
        let (pid, id) = (first.pid(), chat.session_id().await);
        assert!(pid.is_some() && id.is_some());
        drop(first);

        assert!(chat.hibernate().await?);
        assert!(chat.is_hibernating().await);

        assert_eq!(ask("DURABLE_SECOND").await?, "ok");
        let second = chat.session().await?;
        assert_ne!(second.pid(), pid, "a new process");
        assert_eq!((chat.launches(), chat.session_id().await), (2, id));
        chat.close().await;

        let requests = requests.lock().unwrap();
        let resumed = requests.iter().find(|messages| messages.contains("DURABLE_SECOND"))
            .ok_or_else(|| anyhow::anyhow!("no model request for the second prompt"))?;
        assert!(resumed.contains("DURABLE_FIRST"), "the woken process lost the first turn");
        anyhow::Ok(())
    }).await;
    api.abort();
    std::fs::remove_dir_all(dir)?;
    check?
}

/// The queue controls against the installed CLI and a loopback model, without
/// an account: a prompt folded into a running turn survives its interrupt,
/// send-now stops the turn for the waiting prompt, and interrupt-all empties
/// the queue.
#[tokio::test]
#[ignore = "requires Claude Code, uses a loopback fixture"]
async fn native_queue_controls() -> anyhow::Result<()> {
    use claude_code_agent::protocol::{Priority, UserMessage};
    use claude_code_agent::{CommandLifecycle, CommandState, SendNow};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{Duration, sleep, timeout};

    /// `RUNTOOL` calls a 4 s shell command; `WAIT` answers after 20 s.
    async fn model(mut socket: TcpStream) -> anyhow::Result<()> {
        let mut reader = BufReader::new(&mut socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") && reader.read_line(&mut headers).await? > 0 {}
        let size = headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
        }).unwrap_or(0);
        let mut body = vec![0; size];
        reader.read_exact(&mut body).await?;
        let messages = serde_json::from_slice::<Value>(&body).map(|r| r["messages"].to_string()).unwrap_or_default();
        let tool = messages.contains("RUNTOOL") && !messages.contains("tool_result");
        if messages.contains("WAIT") && !tool {
            sleep(Duration::from_secs(20)).await;
        }
        let (block, delta, stop) = if tool {
            (json!({"type":"tool_use","id":"toolu_queue","name":"Bash","input":{}}),
             json!({"type":"input_json_delta","partial_json":r#"{"command":"sleep 4"}"#}), "tool_use")
        } else {
            (json!({"type":"text","text":""}), json!({"type":"text_delta","text":"ok"}), "end_turn")
        };
        let events = [
            json!({"type":"message_start","message":{"id":"msg_queue","type":"message","role":"assistant",
                "model":"claude-haiku-4-5","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":block}),
            json!({"type":"content_block_delta","index":0,"delta":delta}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ];
        let data: String = events.iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or_default()))
            .collect();
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len());
        socket.write_all(format!("{head}{data}").as_bytes()).await?;
        Ok(())
    }

    let dir = std::env::temp_dir().join(format!("sdk-queue-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(model(socket));
        }
    });
    let opts = || anyhow::Ok(SessionOptions {
        cwd: Some(dir.clone()), model: Some("haiku".into()), setting_sources: Some(vec![]),
        clear_env: true, strict_mcp_config: true, persist_session: false,
        allowed_tools: vec!["Bash".into()],
        env: vec![
            ("PATH".into(), std::env::var("PATH")?),
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("CLAUDE_CONFIG_DIR".into(), dir.to_string_lossy().into_owned()),
            ("ANTHROPIC_API_KEY".into(), "local-fixture".into()),
            ("ANTHROPIC_BASE_URL".into(), url.clone()),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()),
        ], ..Default::default()
    });

    let check = timeout(Duration::from_secs(60), async {
        // Folded into the running turn, then interrupted inside the window.
        let session = Session::spawn(opts()?, Initialize::default()).await?;
        session.send_prompt(&UserMessage::text("RUNTOOL")).await?;
        sleep(Duration::from_secs(1)).await;
        let second = UserMessage::text("WAIT").with_priority(Priority::Next)
            .requeue_if_interrupted(Duration::from_secs(60));
        let mut frames = session.subscribe();
        session.send_prompt(&second).await?;
        loop {
            let frame = frames.recv().await.ok_or_else(|| anyhow::anyhow!("ended"))?;
            let InboundMessage::Other(frame) = &*frame else { continue };
            let life = CommandLifecycle::from_frame(frame);
            if life.is_some_and(|l| l.command_uuid == second.uuid && l.state == CommandState::Started) {
                break;
            }
        }
        sleep(Duration::from_secs(1)).await;
        let receipt = session.interrupt_with_receipt().await?;
        assert_eq!(
            receipt.put_back,
            std::slice::from_ref(&second.uuid),
            "{receipt:?}"
        );
        assert_eq!(receipt.still_queued, Some(vec![second.uuid.clone()]));
        session.interrupt_all().await?;
        session.close().await;

        // A waiting prompt sent now stops the turn for it; with nothing
        // waiting nothing happens.
        let session = Session::spawn(opts()?, Initialize::default()).await?;
        session.send_prompt(&UserMessage::text("WAIT first")).await?;
        sleep(Duration::from_secs(2)).await;
        assert_eq!(session.send_queued_now(None).await?, Some(SendNow::NothingWaiting));
        let waiting = UserMessage::text("WAIT second").with_priority(Priority::Later);
        session.send_prompt(&waiting).await?;
        sleep(Duration::from_millis(500)).await;
        assert_eq!(session.send_queued_now(Some(&waiting.uuid)).await?, Some(SendNow::Stopped));
        session.interrupt_all().await?;
        session.close().await;
        anyhow::Ok(())
    }).await;
    std::fs::remove_dir_all(dir)?;
    check?
}
