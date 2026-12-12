use super::*;

#[cfg(unix)]
pub(super) fn orphan_parent() {
    use std::os::unix::process::CommandExt;
    let pid = sleeper().process_group(0).spawn().unwrap().id();
    std::fs::write(std::env::var(PID_FILE).unwrap(), pid.to_string()).unwrap();
}

#[cfg(unix)]
pub(super) fn orphan() {
    assert!(sleeper().env(ROLE, "orphan_parent").status().unwrap().success());
    handshake();
    for _ in std::io::stdin().lock().lines() {}
}

#[cfg(unix)]
pub(super) async fn check_orphans() {
    let file = pid_file("sibling");
    let sibling =
        Session::spawn(opts("orphan", &[(PID_FILE, file.display().to_string())]), Initialize::default()).await.unwrap();
    let other = std::fs::read_to_string(&file).unwrap().parse::<u32>().unwrap();
    std::fs::remove_file(file).unwrap();
    for close in [true, false] {
        let file = pid_file("orphan");
        let session = Session::spawn(opts("orphan", &[(PID_FILE, file.display().to_string())]), Initialize::default())
            .await
            .unwrap();
        let pid = std::fs::read_to_string(&file).unwrap().parse::<u32>().unwrap();
        std::fs::remove_file(file).unwrap();
        assert!(alive(pid));
        if close {
            session.close().await;
        }
        drop(session);
        let start = Instant::now();
        while alive(pid) {
            if start.elapsed() > Duration::from_secs(8) {
                kill(pid);
                panic!("orphan survived close={close}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    assert!(alive(other));
    sibling.close().await;
    wait_for(|| (!alive(other)).then_some(()));
    println!("fake_cli orphan cleanup passed");
}

use claude_code_agent::protocol::ToolDecision;
use claude_code_agent::{CanUseTool, LoginMethod, McpCall, UserMessage};
use serde_json::{Value, json};

pub(super) fn auth() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    assert_eq!(args[0], "auth");
    match args[1].as_str() {
        "status" => {
            assert_eq!(args[2], "--json");
            match std::env::var(WHO).as_deref() {
                Ok("bad") => {
                    println!("private auth diagnostics");
                    std::process::exit(2);
                }
                Ok("out") => {
                    emit(&json!({"loggedIn":false}));
                    std::process::exit(1);
                }
                _ => emit(&json!({"loggedIn":true})),
            }
        }
        "login" => assert_eq!(args[2], "--sso"),
        "logout" => assert_eq!(args.len(), 2),
        _ => panic!("unexpected auth action"),
    }
}

pub(super) fn controls() {
    handshake();
    let mut lines = std::io::stdin().lock().lines().map_while(Result::ok);
    let mut model = json!("haiku");
    while let Some(line) = lines.next() {
        let msg: Value = serde_json::from_str(&line).unwrap();
        let body = &msg["request"];
        if msg["type"] == "user" {
            emit(&json!({"type":"system","subtype":"init","session_id":"local","tools":["Eval"]}));
            emit(
                &json!({"type":"user","isReplay":true,"timestamp":"cli-time","uuid":msg["uuid"],"message":msg["message"]}),
            );
            emit(&json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[msg["uuid"]]}));
            continue;
        }
        match body["subtype"].as_str() {
            Some("set_model") => {
                if !body["system_prompt"].is_null() {
                    assert_eq!(model, body["model"]);
                    assert!(body["only_if_model_is_current"].is_null());
                }
                model = body["model"].clone();
            }
            Some("test_permission") => {
                emit(&json!({"type":"control_request","request_id":"ask","request":{
                    "subtype":"can_use_tool","tool_name":body["name"], "input":{},
                    "requires_user_interaction":body["manual"]
                }}));
                let reply: Value = serde_json::from_str(&lines.next().unwrap()).unwrap();
                let allowed = reply["response"]["response"]["behavior"] == "allow";
                emit(&json!({"type":"control_response","response":{"request_id":msg["request_id"],
                    "subtype":"success","response":{"allowed":allowed}}}));
                continue;
            }
            Some("mcp_set_servers") if body["servers"].get("reject").is_some() => {
                emit(&json!({"type":"control_response","response":{"request_id":msg["request_id"],
                    "subtype":"error","error":"rejected"}}));
                continue;
            }
            _ => {}
        }
        answer(&line);
    }
}

fn server(name: &str) -> SdkMcpServer {
    SdkMcpServer::new(name)
        .resource("ui://docs", "text/plain", "help")
        .tool(SdkTool::new(ToolDef { name: "echo".into(), ..Default::default() }, |args| async move {
            ToolResult::text(args["text"].as_str().unwrap_or_default())
        }))
        .tool(SdkTool::new(ToolDef { name: "fail".into(), ..Default::default() }, |_| async {
            ToolResult::error("error")
        }))
        .tool(SdkTool::new(ToolDef { name: "wait".into(), ..Default::default() }, |_| std::future::pending()))
}

async fn granted(session: &Session, name: &str, manual: bool) -> bool {
    session.control(&json!({"subtype":"test_permission","name":name,"manual":manual})).await.unwrap()["allowed"] == true
}

pub(super) async fn checks() {
    let auth = opts("auth", &[]);
    assert!(auth.auth().logged_in().await.unwrap());
    auth.auth().login(LoginMethod::Sso).await.unwrap();
    auth.auth().logout().await.unwrap();
    assert!(!opts("auth", &[(WHO, "out".into())]).auth().logged_in().await.unwrap());
    let error = opts("auth", &[(WHO, "bad".into())]).auth().logged_in().await.unwrap_err();
    assert!(!error.to_string().contains("private"));
    let mut o = opts("controls", &[]);
    o.model = Some("haiku".into());
    o.dynamic_mcp_permissions = true;
    o.mcp_servers = vec![server("static")];
    let file = pid_file("record");
    o.record = Some(file.clone());
    let s = Session::spawn(o, Initialize::default()).await.unwrap();
    assert_eq!(s.cli_version(), Some("2.1.300"));
    assert_eq!(s.code_mode_active(), None);
    s.set_system_prompt("a").await.unwrap();
    s.set_model(Some("opus")).await.unwrap();
    s.set_system_prompt("b").await.unwrap();
    s.set_model(None).await.unwrap();
    s.set_system_prompt("c").await.unwrap();
    let name = "mcp__dyn__echo";
    let list = vec![name.to_string()];
    let configure = |allowed| s.set_mcp_servers_with_permissions(vec![server("dyn")], Default::default(), allowed);
    assert!(configure(vec!["mcp__dyn__*".into()]).await.is_err());
    configure(list).await.unwrap();
    assert!(granted(&s, name, false).await);
    assert!(!granted(&s, name, true).await);
    assert!(!granted(&s, "Bash", false).await);
    assert!(s.set_mcp_servers(vec![server("reject")], Default::default()).await.is_err());
    assert!(granted(&s, name, false).await);
    let args = json!({"text":"hello"});
    assert_eq!(s.mcp_call(name, args.clone(), McpCall::default()).await.unwrap()["content"][0]["text"], "hello");
    let checked = McpCall { check_permissions: true, ..Default::default() };
    assert!(s.mcp_call(name, args.clone(), checked.clone()).await.is_err());
    assert!(s.mcp_call("mcp__dyn__fail", json!({}), Default::default()).await.is_err());
    let soft = McpCall { soft_error_result: true, ..Default::default() };
    assert_eq!(s.mcp_call("mcp__dyn__fail", json!({}), soft).await.unwrap()["isError"], true);
    let short = McpCall { timeout: Some(Duration::from_millis(10)), ..Default::default() };
    assert!(matches!(s.mcp_call("mcp__dyn__wait", json!({}), short).await, Err(SessionError::ControlTimeout(_))));
    for server in ["dyn", "static"] {
        assert_eq!(s.mcp_read_resource(server, "ui://docs").await.unwrap()["contents"][0]["text"], "help");
        assert!(s.mcp_read_resource(server, "ui://missing").await.is_err());
    }
    s.set_mcp_servers(vec![], Default::default()).await.unwrap();
    assert!(!granted(&s, name, false).await);
    assert_eq!(s.mcp_call(name, args.clone(), Default::default()).await.unwrap(), json!({}));
    check_echo(&s, UserMessage::text("x").with_timestamp("host-time")).await;
    assert_eq!(s.code_mode_active(), Some(true));
    s.close().await;
    assert!(matches!(s.mcp_read_resource("static", "ui://docs").await, Err(SessionError::Closed)));
    let replay = claude_code_agent::replay::replay(&file, SessionOptions::default()).await.unwrap();
    check_echo(&replay, UserMessage::text("x")).await;
    replay.close().await;
    std::fs::remove_file(file).unwrap();

    let mut o = opts("controls", &[]);
    o.can_use_tool = Some(CanUseTool::new(|_| async { ToolDecision::allow_with_input(json!({"text":"approved"})) }));
    o.mcp_servers = vec![server("dyn")];
    let s = Session::spawn(o, Initialize::default()).await.unwrap();
    assert_eq!(s.mcp_call(name, args, checked).await.unwrap()["content"][0]["text"], "approved");
    let end = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        s.close().await
    };
    let (call, _) = tokio::join!(s.mcp_call("mcp__dyn__wait", json!({}), Default::default()), end);
    assert!(matches!(call, Err(SessionError::Closed)));
    println!("fake_cli auth, permissions, local MCP, model selection and timestamp replay passed");
}

async fn check_echo(s: &Session, msg: UserMessage) {
    let mut rx = s.subscribe();
    s.send_prompt(&msg).await.unwrap();
    while let Some(frame) = rx.recv().await {
        if let InboundMessage::User(user) = frame.as_ref() {
            assert_eq!(user.uuid.as_deref(), Some(msg.uuid.as_str()));
            assert_eq!(user.created_at(), Some("host-time"));
            assert_eq!(user.timestamp.as_deref(), Some("cli-time"));
            return;
        }
    }
    panic!("no echo")
}
