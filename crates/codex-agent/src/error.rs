use std::time::Duration;

use agent_process::ExitInfo;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The error object of a JSON-RPC reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    /// The JSON-RPC error code.
    pub code: i64,
    /// What the server says.
    pub message: String,
    /// Anything more it sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Why a call, a turn or a spawn failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The process could not be started.
    #[error("could not start the app-server: {0}")]
    Spawn(#[source] std::io::Error),
    /// The app-server is gone, or was closed.
    #[error("the app-server is gone")]
    Closed {
        /// How it ended, when that is known.
        exit: Option<ExitInfo>,
    },
    /// No reply in time.
    #[error("`{method}` got no reply in {after:?}")]
    Timeout {
        /// The method sent.
        method: String,
        /// How long was waited.
        after: Duration,
    },
    /// This server does not have the method.
    #[error("the app-server does not support `{method}`")]
    Unsupported {
        /// The method sent.
        method: String,
    },
    /// The server replied with an error.
    #[error("`{method}` failed: {} ({})", error.message, error.code)]
    Rpc {
        /// The method sent.
        method: String,
        /// The server's error.
        error: RpcError,
    },
    /// The thread was closed, archived, deleted or unsubscribed from during a
    /// turn, so the end of the turn will not arrive.
    #[error("the thread is gone")]
    ThreadGone,
    /// A spoken conversation failed, in the server's words.
    #[error("the conversation failed: {0}")]
    Live(String),
    /// What was to be sent did not serialize.
    #[error("json: {0}")]
    Encode(#[source] serde_json::Error),
    /// The reply did not decode.
    #[error("the reply to `{method}` did not decode: {source}")]
    Decode {
        /// The method sent.
        method: String,
        /// What did not fit.
        source: serde_json::Error,
    },
}
