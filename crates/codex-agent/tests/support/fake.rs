//! A stand-in for `codex app-server`: the test binary run again, one scenario per process.

use std::io::{BufRead, Write};

use anyhow::{Context, Result, ensure};
use codex_agent::protocol::{
    AgentMessageDeltaNotification, ApprovalsReviewer, AskForApproval, CommandExecutionRequestApprovalParams,
    CommandExecutionStatus, InitializeResponse, ItemCompletedNotification, ItemStartedNotification, SandboxPolicy,
    SandboxPolicyWorkspaceWrite, SessionSource, Thread, ThreadItem, ThreadItemAgentMessage,
    ThreadItemCommandExecution, ThreadStartResponse, ThreadStatus, ThreadStatusIdle, Turn, TurnCompletedNotification,
    TurnStartResponse, TurnStatus,
};
use serde_json::{Value, json};

const THREAD: &str = "thread-1";
const TURN: &str = "turn-1";

fn send(message: &Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{message}")?;
    out.flush()?;
    Ok(())
}

fn receive(lines: &mut std::io::Lines<std::io::StdinLock<'_>>) -> Result<Option<Value>> {
    Ok(match lines.next() {
        Some(line) => Some(serde_json::from_str(&line?)?),
        None => None,
    })
}

fn notify(method: &str, params: impl serde::Serialize) -> Result<()> {
    send(&json!({ "method": method, "params": params }))
}

fn reply(request: &Value, result: impl serde::Serialize) -> Result<()> {
    send(&json!({ "id": request["id"], "result": result }))
}

fn command(status: CommandExecutionStatus) -> ThreadItem {
    ThreadItem::CommandExecution(ThreadItemCommandExecution::new(
        "true".into(),
        Vec::new(),
        "/tmp".into(),
        "call-1".into(),
        status,
    ))
}

fn started(item: ThreadItem) -> Result<()> {
    notify("item/started", ItemStartedNotification::new(item, 0, THREAD.into(), TURN.into()))
}

fn completed(item: ThreadItem) -> Result<()> {
    notify("item/completed", ItemCompletedNotification::new(0, item, THREAD.into(), TURN.into()))
}

fn delta() -> Result<()> {
    let delta = AgentMessageDeltaNotification::new("done".into(), "msg-1".into(), THREAD.into(), TURN.into());
    notify("item/agentMessage/delta", delta)
}

fn message() -> ThreadItem {
    ThreadItem::AgentMessage(ThreadItemAgentMessage::new("msg-1".into(), "done".into()))
}

fn finish() -> Result<()> {
    completed(message())?;
    let turn = Turn::new(TURN.into(), Vec::new(), TurnStatus::Completed);
    notify("turn/completed", TurnCompletedNotification::new(THREAD.into(), turn))
}

fn thread_response(params: &Value) -> Result<ThreadStartResponse> {
    let cwd = params["cwd"].as_str().unwrap_or("/tmp").to_owned();
    let thread = Thread::new(
        "0.179.0".into(),
        0,
        cwd.clone(),
        true,
        THREAD.into(),
        "mock".into(),
        String::new(),
        None,
        "session-1".into(),
        SessionSource::AppServer,
        ThreadStatus::Idle(ThreadStatusIdle::new()),
        Vec::new(),
        0,
    );
    let approval = match params.get("approvalPolicy") {
        Some(policy) => serde_json::from_value(policy.clone())?,
        None => AskForApproval::OnRequest,
    };
    Ok(ThreadStartResponse::new(
        approval,
        ApprovalsReviewer::User,
        cwd,
        "mock-model".into(),
        "mock".into(),
        SandboxPolicy::WorkspaceWrite(SandboxPolicyWorkspaceWrite::new()),
        thread,
    ))
}

pub fn run(scenario: &str) -> Result<()> {
    let mut lines = std::io::stdin().lock().lines();
    let mut overloaded = scenario == "early_and_unknown";
    while let Some(request) = receive(&mut lines)? {
        let params = &request["params"];
        match request["method"].as_str() {
            Some("initialize") => reply(
                &request,
                InitializeResponse::new("/tmp".into(), "unix".into(), "fake".into(), "codex-agent/0.179.0 (fake)".into()),
            )?,
            Some("thread/start") if overloaded => {
                overloaded = false;
                send(&json!({ "id": request["id"], "error": { "code": -32001, "message": "overloaded" } }))?;
            }
            Some("thread/resume") => {
                ensure!(params["threadId"] == THREAD && params["excludeTurns"] == true, "resume params: {params}");
                ensure!(params["approvalsReviewer"] == "user", "no reviewer: {params}");
                reply(&request, thread_response(params)?)?;
            }
            Some("thread/start") => {
                ensure!(params["approvalsReviewer"] == "user", "no reviewer: {params}");
                if scenario == "early_and_unknown" {
                    ensure!(params.get("serviceTier") == Some(&Value::Null), "serviceTier was not null: {params}");
                }
                reply(&request, thread_response(params)?)?;
            }
            Some("turn/start") => {
                let response = TurnStartResponse::new(Turn::new(TURN.into(), Vec::new(), TurnStatus::InProgress));
                match scenario {
                    "interrupt_at_approval" => {
                        reply(&request, response)?;
                        started(command(CommandExecutionStatus::InProgress))?;
                        let ask = CommandExecutionRequestApprovalParams::new("call-1".into(), 0, THREAD.into(), TURN.into());
                        send(&json!({ "id": "ask-1", "method": "item/commandExecution/requestApproval", "params": ask }))?;
                        let interrupt = receive(&mut lines)?.context("no interrupt")?;
                        ensure!(
                            interrupt["method"] == "turn/interrupt" && interrupt["params"]["turnId"] == TURN,
                            "not an interrupt: {interrupt}"
                        );
                        notify("serverRequest/resolved", json!({ "threadId": THREAD, "requestId": "ask-1" }))?;
                        completed(command(CommandExecutionStatus::Declined))?;
                        reply(&interrupt, json!({}))?;
                        let turn = Turn::new(TURN.into(), Vec::new(), TurnStatus::Interrupted);
                        notify("turn/completed", TurnCompletedNotification::new(THREAD.into(), turn))?;
                    }
                    "text_turn" | "resume" => {
                        reply(&request, response)?;
                        started(message())?;
                        delta()?;
                        finish()?;
                    }
                    "command_accepted" | "command_declined" => {
                        reply(&request, response)?;
                        started(command(CommandExecutionStatus::InProgress))?;
                        let ask = CommandExecutionRequestApprovalParams::new("call-1".into(), 0, THREAD.into(), TURN.into());
                        send(&json!({ "id": "ask-1", "method": "item/commandExecution/requestApproval", "params": ask }))?;
                        let answer = receive(&mut lines)?.context("no answer to the approval")?;
                        ensure!(answer["id"] == "ask-1", "not the approval's answer: {answer}");
                        let accepted = answer["result"]["decision"] == "accept";
                        ensure!(accepted || answer["result"]["decision"] == "decline", "no decision: {answer}");
                        completed(command(if accepted {
                            CommandExecutionStatus::Completed
                        } else {
                            CommandExecutionStatus::Declined
                        }))?;
                        finish()?;
                    }
                    "early_and_unknown" => {
                        started(message())?;
                        delta()?;
                        reply(&request, response)?;
                        let unknown = json!({ "type": "somethingNew", "id": "new-1" });
                        notify(
                            "item/completed",
                            json!({ "completedAtMs": 0, "item": unknown, "threadId": THREAD, "turnId": TURN }),
                        )?;
                        notify("something/new", json!({ "threadId": THREAD, "turnId": TURN }))?;
                        finish()?;
                    }
                    "eof_mid_turn" => {
                        reply(&request, response)?;
                        started(command(CommandExecutionStatus::InProgress))?;
                        return Ok(());
                    }
                    other => anyhow::bail!("no scenario {other}"),
                }
            }
            Some("thread/realtime/start") => {
                ensure!(params["transport"] == json!({ "type": "webrtc", "sdp": "offer" }), "transport: {params}");
                ensure!(params["threadId"] == THREAD && params["version"] == "v3", "params: {params}");
                let realtime = |name: &str, params: Value| {
                    let mut params = params;
                    params["threadId"] = json!(THREAD);
                    notify(&format!("thread/realtime/{name}"), params)
                };
                if scenario == "live_refused" {
                    reply(&request, json!({}))?;
                    realtime("error", json!({ "message": "no voice today" }))?;
                    continue;
                }
                // The answer may beat the reply.
                realtime("sdp", json!({ "sdp": "answer" }))?;
                reply(&request, json!({}))?;
                realtime("transcript/delta", json!({ "role": "user", "delta": "list" }))?;
                realtime("transcript/done", json!({ "role": "user", "text": "list the files" }))?;
                let handoff = json!({ "type": "handoff_request", "input_transcript": "list the files" });
                realtime("itemAdded", json!({ "item": handoff }))?;
                let turn = Turn::new(TURN.into(), Vec::new(), TurnStatus::InProgress);
                notify("turn/started", json!({ "threadId": THREAD, "turn": turn }))?;
                finish()?;
            }
            Some("thread/realtime/stop") => {
                reply(&request, json!({}))?;
                notify("thread/realtime/closed", json!({ "threadId": THREAD, "reason": "requested" }))?;
            }
            Some("turn/interrupt") => {
                let error = json!({ "code": -32600, "message": "no active turn to interrupt" });
                send(&json!({ "id": request["id"], "error": error }))?;
            }
            _ => {}
        }
    }
    Ok(())
}
