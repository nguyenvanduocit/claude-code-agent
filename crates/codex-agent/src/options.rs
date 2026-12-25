use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::handler::{DeclineAll, Handler};
use crate::protocol::ClientInfo;

/// How to start the app-server.
#[non_exhaustive]
pub struct ServerOptions {
    /// The `codex` program.
    pub program: PathBuf,
    /// Arguments before `app-server`, such as `-c` overrides.
    pub args: Vec<OsString>,
    /// `CODEX_HOME`; `None` leaves the CLI's own default.
    pub codex_home: Option<PathBuf>,
    /// Environment variables to add.
    pub envs: Vec<(OsString, OsString)>,
    /// Whether to drop the host's environment.
    pub env_clear: bool,
    /// The working directory of the server.
    pub cwd: Option<PathBuf>,
    /// Who the client says it is.
    pub client_info: ClientInfo,
    /// Whether to use methods and fields Codex marks experimental.
    pub experimental_api: bool,
    /// Answers the server's requests.
    pub handler: Arc<dyn Handler>,
    /// Gets every stderr line.
    pub on_stderr: Option<agent_process::StderrSink>,
    /// A JSONL file that gets every frame, prompts and command output included.
    pub record: Option<PathBuf>,
    /// How long closing waits after closing stdin and after each signal.
    pub close_grace: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            program: "codex".into(),
            args: Vec::new(),
            codex_home: None,
            envs: Vec::new(),
            env_clear: false,
            cwd: None,
            client_info: ClientInfo::new("codex-agent".into(), env!("CARGO_PKG_VERSION").into()),
            experimental_api: true,
            handler: Arc::new(DeclineAll),
            on_stderr: None,
            record: None,
            close_grace: Duration::from_secs(15),
        }
    }
}
