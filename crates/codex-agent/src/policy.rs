//! Rules with no I/O: how long to wait, what to retry, what an error means.

use std::time::Duration;

use serde_json::{Value, json};

use crate::error::RpcError;

pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const OVERLOADED: i64 = -32001;
const INVALID_REQUEST: i64 = -32600;
const ATTEMPTS: u32 = 5;

/// The default wait for a method's reply; `None` waits as long as it takes.
pub(crate) fn default_timeout(method: &str) -> Option<Duration> {
    match method {
        "command/exec" | "turn/interrupt" | "thread/sample" | "thread/guardianReview" | "mcpServer/tool/call" | "userVerification/enroll"
        | "userVerification/verify" => None,
        "thread/start" | "thread/resume" | "thread/fork" | "plugin/install" | "marketplace/add"
        | "marketplace/upgrade" => Some(Duration::from_secs(120)),
        _ => Some(Duration::from_secs(60)),
    }
}

/// How long to wait before sending again after `error` on attempt number
/// `attempt` (from 1), or `None` to give up. `jitter` is any number.
pub(crate) fn retry_after(method: &str, error: &RpcError, attempt: u32, jitter: u32) -> Option<Duration> {
    let busy = error.code == OVERLOADED || (method == "thread/resume" && error.message.contains("is closing"));
    if !busy || attempt >= ATTEMPTS {
        return None;
    }
    let base = 100_u64 << attempt.saturating_sub(1).min(8);
    Some(Duration::from_millis(base + u64::from(jitter) % (base / 2)))
}

/// Whether the server does not know `method`. A bad value inside params also says
/// `unknown variant`, so the method itself has to be the unknown one.
pub(crate) fn is_unsupported(method: &str, error: &RpcError) -> bool {
    error.code == INVALID_REQUEST && error.message.contains(&format!("unknown variant `{method}`"))
}

/// Whether an interrupt failed only because the turn it names is not running: none
/// is, or another one, which is not ours to stop.
pub(crate) fn turn_is_over(error: &RpcError) -> bool {
    error.code == INVALID_REQUEST
        && (error.message.contains("no active turn to interrupt") || error.message.contains("expected active turn id"))
}

/// The version in `codex-agent/0.179.0 (…)`.
pub(crate) fn parse_version(user_agent: &str) -> Option<&str> {
    let (_, rest) = user_agent.split_once('/')?;
    rest.split(' ').next().filter(|v| !v.is_empty())
}

/// `major.minor`.
pub(crate) fn release(version: &str) -> Option<(&str, &str)> {
    let mut parts = version.trim().split('.');
    Some((parts.next()?, parts.next()?))
}

/// The refusal of a request, in the shape its method takes. `Err` is the error
/// reply, for methods with no way to say no.
pub(crate) fn refusal(method: &str) -> Result<Value, RpcError> {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            Ok(json!({ "decision": "decline" }))
        }
        "item/permissions/requestApproval" => Ok(json!({ "permissions": {}, "scope": "turn" })),
        "item/tool/requestUserInput" => Ok(json!({ "answers": {} })),
        "mcpServer/elicitation/request" => Ok(json!({ "action": "decline", "content": null, "_meta": null })),
        _ => Err(RpcError { code: -32601, message: "declined by the client".into(), data: None }),
    }
}

/// A requested thread setting the server reports differently.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingMismatch {
    /// The wire name of the setting.
    pub field: &'static str,
    /// What was sent.
    pub requested: Value,
    /// What the server reported.
    pub effective: Value,
}

/// A requested setting as Codex reports it back, or `None` when it cannot be told.
fn echoed(field: &str, wanted: &Value) -> Option<Value> {
    let mut wanted = wanted.clone();
    match field {
        // A relative path comes back resolved against the server's directory.
        "cwd" if !wanted.as_str().is_some_and(|p| std::path::Path::new(p).is_absolute()) => return None,
        "approvalsReviewer" if wanted == "guardian_subagent" => wanted = json!("auto_review"),
        "approvalPolicy" => {
            if let Some(granular) = wanted.get_mut("granular").and_then(Value::as_object_mut) {
                for key in ["skill_approval", "request_permissions"] {
                    granular.entry(key).or_insert(json!(false));
                }
            }
        }
        _ => {}
    }
    Some(wanted)
}

/// Compare `thread/start` params with its response.
pub(crate) fn mismatches(requested: &Value, effective: &Value) -> Vec<SettingMismatch> {
    ["model", "approvalPolicy", "approvalsReviewer", "cwd", "sandbox"]
        .into_iter()
        .filter_map(|field| {
            let wanted = requested.get(field).filter(|v| !v.is_null())?;
            let wanted = &echoed(field, wanted)?;
            let got = &effective[field];
            // The request names a sandbox mode, the response a policy.
            let same = if field == "sandbox" {
                let kind = match wanted.as_str() {
                    Some("read-only") => Some("readOnly"),
                    Some("workspace-write") => Some("workspaceWrite"),
                    Some("danger-full-access") => Some("dangerFullAccess"),
                    _ => None,
                };
                got["type"].as_str() == kind
            } else {
                got == wanted
            };
            (!same).then(|| SettingMismatch { field, requested: wanted.clone(), effective: got.clone() })
        })
        .collect()
}
