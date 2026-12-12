#![cfg(feature = "proxy")]

use claude_code_agent::proxy::{Action, Direction};
use claude_code_agent::{HookOutput, HookRegistry, Proxy};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

fn connect(
    proxy: Proxy,
) -> (
    BufReader<DuplexStream>,
    BufReader<DuplexStream>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (host, from_host) = tokio::io::duplex(4096);
    let (cli, from_cli) = tokio::io::duplex(4096);
    let (host_in, host_out) = tokio::io::split(from_host);
    let (cli_out, cli_in) = tokio::io::split(from_cli);
    let task = tokio::spawn(async move { proxy.relay(host_in, host_out, cli_in, cli_out).await });
    (BufReader::new(host), BufReader::new(cli), task)
}

async fn write(pipe: &mut BufReader<DuplexStream>, value: Value) {
    pipe.write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

async fn read(pipe: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), pipe.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn private_hooks_share_initialize_and_leave_host_control_alone() {
    let mut hooks = HookRegistry::new();
    hooks.on_pre_tool_use(|input| async move {
        if input.tool_name.as_deref() == Some("Slow") {
            std::future::pending::<()>().await;
        }
        HookOutput::block("read only")
    });
    let (mut host, mut cli, task) = connect(Proxy::default().hooks(hooks));
    let matcher = json!({"hookCallbackIds":["hook_0"],"future_field":42});
    write(
        &mut host,
        json!({"type":"control_request","request_id":"init","request":{
            "subtype":"initialize","hooks":{"PreToolUse":[matcher],"Future":[{}]},"unknown":true
        }}),
    )
    .await;
    let init = read(&mut cli).await;
    assert_eq!(init["request_id"], "init");
    assert_eq!(init["request"]["unknown"], true);
    let cfg = &init["request"]["hooks"];
    assert_eq!(cfg["Future"], json!([{}]));
    assert_eq!(cfg["PreToolUse"][0], matcher);
    let local = cfg["PreToolUse"][1]["hookCallbackIds"][0].as_str().unwrap();
    assert_ne!(local, "hook_0");
    let callback = |id: &str, cb: &str, tool: &str| {
        json!({
            "type":"control_request","request_id":id,"request":{
                "subtype":"hook_callback","callback_id":cb,
                "input":{"hook_event_name":"PreToolUse","tool_name":tool}
            }
        })
    };
    write(&mut cli, callback("pending", local, "Slow")).await;
    let own = callback("host", "hook_0", "Read");
    write(&mut cli, own.clone()).await;
    assert_eq!(read(&mut host).await, own);
    write(
        &mut cli,
        json!({"type":"control_cancel_request","request_id":"pending"}),
    )
    .await;
    let cancel = json!({"type":"control_cancel_request","request_id":"host"});
    write(&mut cli, cancel.clone()).await;
    assert_eq!(read(&mut host).await, cancel);
    write(&mut cli, callback("fast", local, "Write")).await;
    let reply = read(&mut cli).await;
    assert_eq!(reply["type"], "control_response");
    assert_eq!(reply["response"]["request_id"], "fast");
    assert_eq!(reply["response"]["response"]["decision"], "block");
    cli.shutdown().await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn filters_chain_reply_and_preserve_raw_lines_and_eof() {
    let proxy = Proxy::default()
        .intercept(|d, mut frame| async move {
            Ok(match (d, frame["type"].as_str()) {
                (Direction::ToClaude, Some("user")) => {
                    frame["modified"] = true.into();
                    Action::Replace(frame)
                }
                (Direction::ToHarness, Some("hidden")) => Action::Drop,
                (Direction::ToHarness, Some("ping")) => Action::Reply(json!({"type":"pong"})),
                _ => Action::Forward,
            })
        })
        .intercept(|_, frame| async move {
            Ok(if frame["modified"] == true {
                Action::Replace(json!({"type":"edited"}))
            } else {
                Action::Forward
            })
        });
    let (mut host, mut cli, task) = connect(proxy);
    write(&mut host, json!({"type":"user"})).await;
    assert_eq!(read(&mut cli).await["type"], "edited");
    write(&mut cli, json!({"type":"ping"})).await;
    assert_eq!(read(&mut cli).await["type"], "pong");
    let raw = b"\xff\n\n { \"future\": 1 }\r\npartial";
    host.write_all(raw).await.unwrap();
    host.shutdown().await.unwrap();
    let mut buf = vec![];
    cli.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, raw);
    write(&mut cli, json!({"type":"hidden"})).await;
    cli.write_all(raw).await.unwrap();
    cli.shutdown().await.unwrap();
    buf.clear();
    host.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, raw);
    task.await.unwrap().unwrap();
}

#[test]
fn rejects_recursive_target() {
    let exe = env!("CARGO_BIN_EXE_claude-proxy");
    let out = std::process::Command::new(exe)
        .env("CLAUDE_PROXY_BIN", exe)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("recursive"));
}

#[cfg(unix)]
#[tokio::test]
async fn executable_preserves_cli_contract_and_filters_stream_json() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Stdio};
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&dir).unwrap();
    let script = |name: &str, body: &str| {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let cli = script(
        "fake cli",
        r#"
echo "$TEST_ENV" >&2
if [ "$1" = "--version" ]; then echo 2.1.346; exit 0; fi
if [ "$1" = "--output-format=stream-json" ]; then
    IFS= read -r line
    [ "$line" = "plain text" ]
    echo '{"edited":true}'
    exit 0
fi
[ "$4" = "space here" ]
IFS= read -r line
echo "$line"
exit 23"#,
    );
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_claude-proxy"));
    cmd.current_dir(&dir)
        .env("CLAUDE_PROXY_BIN", cli)
        .env("TEST_ENV", "diagnostic")
        .env("CLAUDE_PROXY_PLUGIN", dir.join("missing"))
        .arg("--version");
    let version = cmd.output().await.unwrap();
    assert_eq!(version.stdout, b"2.1.346\n");
    let plugin = script(
        "filter",
        r#"
while IFS= read -r line; do
  case "$line" in
    *to_claude*) echo '{"action":"replace","frame":{"edited":true}}' ;;
    *to_harness*edited*) echo '{"action":"replace","frame":{"done":true}}' ;;
    *) exit 2 ;;
  esac
done"#,
    );
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_claude-proxy"))
        .current_dir(&dir)
        .env("CLAUDE_PROXY_BIN", "./fake cli")
        .env("CLAUDE_PROXY_PLUGIN", &plugin)
        .env("TEST_ENV", "diagnostic")
        .args([
            "--input-format=stream-json",
            "--output-format",
            "stream-json",
            "space here",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"{}\n").await.unwrap();
    // The proxy must exit even with the harness side of stdin open.
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(out.stderr, b"diagnostic\n");
    assert_eq!(out.status.code(), Some(23));
    assert_eq!(out.stdout, b"{\"done\":true}\n");

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_claude-proxy"))
        .current_dir(&dir)
        .env("CLAUDE_PROXY_BIN", "./fake cli")
        .env("CLAUDE_PROXY_PLUGIN", plugin)
        .env("TEST_ENV", "diagnostic")
        .arg("--output-format=stream-json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"plain text\n")
        .await
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"{\"done\":true}\n");
}

#[tokio::test]
async fn borrowed_filters_observe_replacements_and_forward_original_bytes() {
    let proxy = Proxy::default()
        .intercept_ref(|_, frame| {
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok(if frame["type"] == "edit" {
                    Action::Replace(json!({"edited":true}))
                } else {
                    Action::Forward
                })
            })
        })
        .intercept_ref(|_, frame| {
            Box::pin(async move {
                assert!(frame["edited"] == true || frame["type"] == "raw");
                Ok(Action::Forward)
            })
        })
        .intercept(|_, _| async { Ok(Action::Forward) });
    let (mut host, mut cli, task) = connect(proxy);
    write(&mut host, json!({"type":"edit"})).await;
    assert_eq!(read(&mut cli).await, json!({"edited":true}));
    let raw = b" { \"type\" : \"raw\" }\r\n";
    cli.write_all(raw).await.unwrap();
    let mut bytes = Vec::new();
    host.read_until(b'\n', &mut bytes).await.unwrap();
    assert_eq!(bytes, raw);
    cli.shutdown().await.unwrap();
    task.await.unwrap().unwrap();
}
