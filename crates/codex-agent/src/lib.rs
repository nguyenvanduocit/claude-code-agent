//! A client for `codex app-server`.

mod control;
mod error;
mod handler;
mod live;
mod options;
mod policy;
pub mod protocol;
mod record;
mod rpc;
mod server;
mod settings;
mod thread;
mod turn;
mod voice;
pub mod wire;

pub use agent_process::{ExitInfo, StderrSink};
pub use control::{InterruptOutcome, TurnControl};
pub use error::{Error, RpcError};
pub use handler::{Handler, HandlerFuture, Verdict};
pub use live::{Live, LiveControl, LiveEvent, Speaker};
pub use options::ServerOptions;
pub use policy::SettingMismatch;
pub use server::{Events, Server, Timeout};
pub use settings::Settings;
pub use thread::Thread;
pub use turn::{ThreadEnd, Turn, TurnEvent, TurnOutcome, Turns};
pub use voice::{LocalVoice, VoiceError, VoiceLevels};
