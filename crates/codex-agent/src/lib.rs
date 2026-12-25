//! A client for `codex app-server`.

mod error;
mod handler;
mod options;
mod policy;
pub mod protocol;
mod record;
mod rpc;
mod server;
mod thread;
mod turn;
pub mod wire;

pub use agent_process::{ExitInfo, StderrSink};
pub use error::{Error, RpcError};
pub use handler::{Handler, HandlerFuture, Verdict};
pub use options::ServerOptions;
pub use policy::SettingMismatch;
pub use server::{Events, Server, Timeout};
pub use thread::Thread;
pub use turn::{Turn, TurnEvent, TurnOutcome};
