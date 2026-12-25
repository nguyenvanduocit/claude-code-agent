//! Turns against a fake app-server (this binary run again) and, with
//! `CODEX_AGENT_REAL=1`, against the installed `codex` with a mock model. The real
//! run sees no login: its environment is cleared and its homes are scratch.

#[path = "support/fake.rs"]
mod fake;
#[path = "support/mock_model.rs"]
mod mock_model;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use codex_agent::protocol::{
    AskForApproval, CommandExecutionApprovalDecision, CommandExecutionRequestApprovalParams, CommandExecutionStatus,
    SandboxMode, ServerNotification, ThreadItem, ThreadStartParams, TurnStatus, UserInput, UserInputText,
};
use codex_agent::wire::{Nullable, RequestId};
use codex_agent::{
    Error, Handler, HandlerFuture, Server, ServerOptions, Turn, TurnEvent, TurnOutcome, Verdict,
};

const FAKE: &str = "CODEX_AGENT_FAKE";
const DEADLINE: Duration = Duration::from_secs(30);

fn main() -> Result<()> {
    if let Ok(scenario) = std::env::var(FAKE) {
        return fake::run(&scenario);
    }
    let real = std::env::var_os("CODEX_AGENT_REAL").is_some();
    let shared = ["text_turn", "command_accepted", "command_declined"];
    let fake_only = ["early_and_unknown", "eof_mid_turn"];
    let names = shared.iter().chain(fake_only.iter().filter(|_| !real));
    let runtime = tokio::runtime::Runtime::new()?;
    for name in names {
        runtime
            .block_on(async { tokio::time::timeout(DEADLINE, scenario(name, real)).await })
            .with_context(|| format!("{name}: over {DEADLINE:?}"))?
            .with_context(|| (*name).to_owned())?;
        println!("{name}: ok ({})", if real { "real" } else { "fake" });
    }
    Ok(())
}

/// Accepts commands and counts them.
struct Accept(AtomicUsize);

impl Handler for Accept {
    fn command_approval(
        &self,
        _: RequestId,
        _: CommandExecutionRequestApprovalParams,
    ) -> HandlerFuture<'_, CommandExecutionApprovalDecision> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Verdict::Answer(CommandExecutionApprovalDecision::Accept) })
    }
}

/// What one scenario runs in; the directories live as long as it does.
struct Setup {
    options: ServerOptions,
    cwd: PathBuf,
    record: PathBuf,
    dirs: tempfile::TempDir,
    model: Option<mock_model::MockModel>,
    /// Connections that went to the proxy, which nothing should.
    proxied: Arc<AtomicUsize>,
}

fn setup(name: &str, real: bool) -> Result<Setup> {
    let dirs = tempfile::tempdir()?;
    // The server reports resolved paths, and macOS's temp dir is behind a link.
    let root = dirs.path().canonicalize()?;
    let (home, codex_home, cwd) = (root.join("home"), root.join("codex-home"), root.join("work"));
    for dir in [&home, &codex_home, &cwd] {
        std::fs::create_dir(dir)?;
    }
    let record = root.join("record.jsonl");
    let mut options = ServerOptions::default();
    options.record = Some(record.clone());
    options.close_grace = Duration::from_secs(5);
    let proxied = Arc::new(AtomicUsize::new(0));
    let model = if real {
        let model = mock_model::start(name.starts_with("command"))?;
        write_config(&codex_home, &model.url)?;
        let sink = TcpListener::bind("127.0.0.1:0")?;
        let proxy = format!("http://{}", sink.local_addr()?);
        let count = proxied.clone();
        std::thread::spawn(move || {
            for connection in sink.incoming() {
                count.fetch_add(1, Ordering::SeqCst);
                drop(connection);
            }
        });
        options.env_clear = true;
        options.envs = vec![("PATH".into(), std::env::var_os("PATH").context("no PATH")?), ("HOME".into(), home.into())];
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            options.envs.push((key.into(), proxy.clone().into()));
        }
        options.envs.push(("NO_PROXY".into(), "127.0.0.1,localhost".into()));
        options.codex_home = Some(codex_home);
        options.on_stderr = Some(Arc::new(|line: &str| eprintln!("codex: {line}")));
        Some(model)
    } else {
        options.program = std::env::current_exe()?;
        options.envs = vec![(FAKE.into(), name.into())];
        None
    };
    Ok(Setup { options, cwd, record, dirs, model, proxied })
}

fn write_config(codex_home: &Path, url: &str) -> Result<()> {
    let config = format!(
        r#"model = "mock-model"
model_provider = "mock"
check_for_update_on_startup = false
cli_auth_credentials_store = "file"
[features]
plugins = false
unified_exec = true
[analytics]
enabled = false
[otel]
metrics_exporter = "none"
[shell_environment_policy]
inherit = "core"
[model_providers.mock]
name = "mock"
base_url = "{url}"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
supports_websockets = false
"#
    );
    Ok(std::fs::write(codex_home.join("config.toml"), config)?)
}

/// Every event of a turn, and how it ended.
async fn drive(turn: &mut Turn) -> (Vec<TurnEvent>, Option<Error>) {
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        match event {
            Ok(event) => events.push(event),
            Err(error) => return (events, Some(error)),
        }
    }
    (events, None)
}

fn completed(events: &[TurnEvent]) -> Result<&TurnOutcome> {
    match events.last() {
        Some(TurnEvent::Completed(outcome)) => {
            ensure!(outcome.turn.status == TurnStatus::Completed, "status {:?}", outcome.turn.status);
            Ok(outcome)
        }
        other => bail!("the turn did not complete: {other:?}"),
    }
}

async fn scenario(name: &str, real: bool) -> Result<()> {
    let mut setup = setup(name, real)?;
    let accept = Arc::new(Accept(AtomicUsize::new(0)));
    if name == "command_accepted" {
        setup.options.handler = accept.clone();
    }
    let (server, _events) = Server::spawn(std::mem::take(&mut setup.options)).await?;
    let pid = server.pid().context("no pid")?;

    let mut params = ThreadStartParams::new();
    params.cwd = Nullable::Value(setup.cwd.to_string_lossy().into_owned());
    params.approval_policy = Nullable::Value(AskForApproval::Untrusted);
    params.sandbox = Nullable::Value(SandboxMode::WorkspaceWrite);
    if name == "early_and_unknown" {
        params.service_tier = Nullable::Null;
    }
    let thread = server.start_thread(params).await?;
    ensure!(thread.mismatches().is_empty(), "mismatches: {:?}", thread.mismatches());
    let mut turn = thread.start_turn(vec![UserInput::Text(UserInputText::new("go".into()))]).await?;
    let (events, error) = drive(&mut turn).await;

    let probe = setup.cwd.join("probe.txt");
    match name {
        "text_turn" => {
            let outcome = completed(&events)?;
            ensure!(outcome.final_text() == Some("done"), "final text {:?}", outcome.final_text());
            ensure!(
                events.iter().any(|e| matches!(e, TurnEvent::Notification(n)
                    if matches!(**n, ServerNotification::ItemAgentMessageDelta(_)))),
                "no delta"
            );
            ensure!(outcome.items.iter().all(|i| !matches!(i, ThreadItem::Unknown(_))), "unknown item");
        }
        "command_accepted" | "command_declined" => {
            let outcome = completed(&events)?;
            let wanted = if name == "command_accepted" {
                ensure!(accept.0.load(Ordering::SeqCst) == 1, "the handler was not asked once");
                CommandExecutionStatus::Completed
            } else {
                CommandExecutionStatus::Declined
            };
            let status = outcome.items.iter().find_map(|i| match i {
                ThreadItem::CommandExecution(c) => Some(c.status.clone()),
                _ => None,
            });
            ensure!(status == Some(wanted), "command status {status:?}");
            if name == "command_declined" {
                ensure!(!probe.exists(), "a declined command ran");
            } else if real {
                let nonce = std::fs::read_to_string(&probe).context("no probe.txt")?;
                ensure!(!nonce.is_empty(), "the shell did not inherit the scope variable");
            }
        }
        "early_and_unknown" => {
            let outcome = completed(&events)?;
            let methods: Vec<&str> = events
                .iter()
                .filter_map(|e| match e {
                    TurnEvent::Notification(n) => Some(n.method()),
                    _ => None,
                })
                .collect();
            ensure!(
                methods == ["item/started", "item/agentMessage/delta", "item/completed", "something/new", "item/completed"],
                "events {methods:?}"
            );
            ensure!(outcome.items.iter().any(|i| matches!(i, ThreadItem::Unknown(_))), "no unknown item");
        }
        "eof_mid_turn" => {
            ensure!(matches!(events.last(), Some(TurnEvent::Abandoned(i)) if i.id() == Some("call-1")), "{events:?}");
            ensure!(matches!(error, Some(Error::Closed { .. })), "error {error:?}");
            ensure!(turn.next().await.is_none(), "an event after the end");
        }
        other => bail!("no scenario {other}"),
    }
    ensure!(name == "eof_mid_turn" || error.is_none(), "turn error {error:?}");

    server.close().await.context("close did not end the server")?;
    #[cfg(unix)]
    ensure!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err(),
        "the server is still running"
    );
    if name == "text_turn" {
        let record = std::fs::read_to_string(&setup.record)?;
        ensure!(record.contains(r#""dir":"in""#) && record.contains(r#""dir":"out""#), "record: {record}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&setup.record)?.permissions().mode() & 0o777;
            ensure!(mode == 0o600, "record mode {mode:o}");
        }
    }
    if let Some(model) = &setup.model {
        let paths = model.paths.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let proxied = setup.proxied.load(Ordering::SeqCst);
        println!("server {:?}, model requests {paths:?}, proxy connections: {proxied}", server.version());
        ensure!(proxied == 0, "{proxied} connections reached the proxy");
    }
    drop(setup.dirs);
    Ok(())
}
