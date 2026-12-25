//! A client for `codex app-server`.

mod error;
mod options;
mod policy;
pub mod protocol;
mod record;
mod rpc;
mod server;
pub mod wire;

pub use agent_process::{ExitInfo, StderrSink};
pub use error::{Error, RpcError};
pub use options::ServerOptions;
pub use server::{Events, Server, Timeout};
