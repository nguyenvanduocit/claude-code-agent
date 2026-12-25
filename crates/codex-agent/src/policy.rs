//! Rules with no I/O: how long to wait, what to retry, what an error means.

use std::time::Duration;

use crate::error::RpcError;

pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const OVERLOADED: i64 = -32001;
const INVALID_REQUEST: i64 = -32600;
const ATTEMPTS: u32 = 5;

/// The default wait for a method's reply; `None` waits as long as it takes.
pub(crate) fn default_timeout(method: &str) -> Option<Duration> {
    match method {
        "command/exec" | "turn/interrupt" | "thread/sample" | "mcpServer/tool/call" | "userVerification/enroll"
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
