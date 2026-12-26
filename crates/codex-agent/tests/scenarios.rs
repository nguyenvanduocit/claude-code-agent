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
use tokio::sync::Notify;
use codex_agent::protocol::{
    AskForApproval, CommandExecutionApprovalDecision, CommandExecutionRequestApprovalParams, CommandExecutionStatus,
    SandboxMode, ServerNotification, ThreadItem, ThreadResumeParams, ThreadStartParams, TurnStatus, UserInput, UserInputText,
};
use codex_agent::wire::{Nullable, RequestId};
use codex_agent::{
    Error, Handler, HandlerFuture, InterruptOutcome, LiveEvent, Server, ServerOptions, Speaker, Thread, Turn, TurnEvent,
    TurnOutcome, Verdict,
};

const FAKE: &str = "CODEX_AGENT_FAKE";
const DEADLINE: Duration = Duration::from_secs(30);

fn main() -> Result<()> {
    if let Ok(scenario) = std::env::var(FAKE) {
        return fake::run(&scenario);
    }
    let real = std::env::var_os("CODEX_AGENT_REAL").is_some();
    let shared = ["text_turn", "command_accepted", "command_declined", "interrupt_at_approval", "resume"];
    let fake_only = ["early_and_unknown", "eof_mid_turn", "live", "live_refused"];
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
    cwd: PathBuf,
    record: PathBuf,
    home: PathBuf,
    codex_home: PathBuf,
    /// Set for the real `codex` only.
    proxy: Option<String>,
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
    let proxied = Arc::new(AtomicUsize::new(0));
    let model = if real {
        let model = mock_model::start(name.starts_with("command") || name == "interrupt_at_approval")?;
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
        Some((model, proxy))
    } else {
        None
    };
    let (proxy, model) = match model {
        Some((model, proxy)) => (Some(proxy), Some(model)),
        None => (None, None),
    };
    Ok(Setup { cwd, record, home, codex_home, proxy, dirs, model, proxied })
}

/// Options for one server of a scenario; a second one sees the same homes.
fn options(name: &str, setup: &Setup) -> Result<ServerOptions> {
    let mut options = ServerOptions::default();
    options.record = Some(setup.record.clone());
    options.close_grace = Duration::from_secs(5);
    if let Some(proxy) = &setup.proxy {
        options.env_clear = true;
        let path = std::env::var_os("PATH").context("no PATH")?;
        options.envs = vec![("PATH".into(), path), ("HOME".into(), setup.home.clone().into())];
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            options.envs.push((key.into(), proxy.into()));
        }
        options.envs.push(("NO_PROXY".into(), "127.0.0.1,localhost".into()));
        options.codex_home = Some(setup.codex_home.clone());
        options.on_stderr = Some(Arc::new(|line: &str| eprintln!("codex: {line}")));
    } else {
        options.program = std::env::current_exe()?;
        options.envs = vec![(FAKE.into(), name.into())];
    }
    Ok(options)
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

/// Never answers, and says when it was asked.
struct Hold(Arc<Notify>);

impl Handler for Hold {
    fn command_approval(
        &self,
        _: RequestId,
        _: CommandExecutionRequestApprovalParams,
    ) -> HandlerFuture<'_, CommandExecutionApprovalDecision> {
        self.0.notify_one();
        Box::pin(std::future::pending())
    }
}

fn input() -> Vec<UserInput> {
    vec![UserInput::Text(UserInputText::new("go".into()))]
}

/// Whether no process has `pid`. Asked on Unix only; elsewhere the answer is yes.
fn gone(pid: i32) -> bool {
    #[cfg(unix)]
    return nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err();
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// A conversation from the offer to the hang-up, or one the server refuses.
async fn talk(thread: &Thread, refused: bool) -> Result<()> {
    let mut turns = thread.turns();
    let started = thread.start_live("offer".to_owned()).await;
    if refused {
        ensure!(matches!(started, Err(Error::Live(ref m)) if m == "no voice today"), "refused: {:?}", started.err());
        return Ok(());
    }
    let mut live = started?;
    ensure!(live.answer_sdp() == "answer", "answer {}", live.answer_sdp());
    let mut events = Vec::new();
    while let Some(event) = live.next().await {
        let event = event?;
        // The turn the request started is over: hang up.
        if matches!(&event, LiveEvent::Notification(n) if matches!(**n, ServerNotification::TurnCompleted(_))) {
            live.control().stop().await?;
        } else if !matches!(event, LiveEvent::Notification(_)) {
            events.push(event);
        }
    }
    let text = || "list the files".to_owned();
    let wanted = [
        LiveEvent::Heard { speaker: Speaker::User, delta: "list".to_owned() },
        LiveEvent::Said { speaker: Speaker::User, text: text() },
        LiveEvent::Asked { text: text() },
        LiveEvent::Ended { reason: Some("requested".to_owned()) },
    ];
    ensure!(events == wanted, "events {events:?}");
    let outcome = turns.next().await.context("no turn")?.outcome().await?;
    ensure!(outcome.final_text() == Some("done"), "spoken turn {outcome:?}");
    Ok(())
}

async fn scenario(name: &str, real: bool) -> Result<()> {
    let setup = setup(name, real)?;
    let accept = Arc::new(Accept(AtomicUsize::new(0)));
    let asked = Arc::new(Notify::new());
    let mut first = options(name, &setup)?;
    if name == "command_accepted" {
        first.handler = accept.clone();
    }
    if name == "interrupt_at_approval" {
        first.handler = Arc::new(Hold(asked.clone()));
    }
    let (mut server, _events) = Server::spawn(first).await?;
    let mut pid = server.pid().context("no pid")?;

    let mut params = ThreadStartParams::new();
    params.cwd = Nullable::Value(setup.cwd.to_string_lossy().into_owned());
    params.approval_policy = Nullable::Value(AskForApproval::Untrusted);
    params.sandbox = Nullable::Value(SandboxMode::WorkspaceWrite);
    if name == "early_and_unknown" {
        params.service_tier = Nullable::Null;
    }
    let mut thread = server.start_thread(params.clone()).await?;
    ensure!(thread.mismatches().is_empty(), "mismatches: {:?}", thread.mismatches());
    if name == "resume" {
        let (_, error) = drive(&mut thread.start_turn(input()).await?).await;
        ensure!(error.is_none(), "first turn: {error:?}");
        server.close().await.context("close did not end the first server")?;
        (server, _) = Server::spawn(options(name, &setup)?).await?;
        pid = server.pid().context("no pid")?;
        let mut resume = ThreadResumeParams::new(thread.id().to_owned());
        resume.cwd = params.cwd.clone();
        resume.approval_policy = params.approval_policy.clone();
        resume.sandbox = params.sandbox.clone();
        let resumed = server.resume_thread(resume).await?;
        ensure!(resumed.id() == thread.id(), "resumed {} for {}", resumed.id(), thread.id());
        ensure!(resumed.mismatches().is_empty(), "mismatches after resume: {:?}", resumed.mismatches());
        thread = resumed;
    }
    if name.starts_with("live") {
        talk(&thread, name == "live_refused").await?;
        server.close().await.context("close did not end the server")?;
        return Ok(());
    }
    let mut turn = thread.start_turn(input()).await?;
    let control = turn.control();
    let (events, error) = if name == "interrupt_at_approval" {
        let interrupt = async {
            asked.notified().await;
            control.interrupt().await
        };
        let (driven, interrupted) = tokio::join!(drive(&mut turn), interrupt);
        ensure!(interrupted? == InterruptOutcome::Interrupted, "not interrupted");
        ensure!(control.interrupt().await? == InterruptOutcome::AlreadyEnded, "a second interrupt");
        driven
    } else {
        drive(&mut turn).await
    };

    let probe = setup.cwd.join("probe.txt");
    match name {
        "resume" => {
            ensure!(completed(&events)?.final_text() == Some("done"), "no reply after resume");
        }
        "interrupt_at_approval" => {
            let Some(TurnEvent::Completed(outcome)) = events.last() else { bail!("no end: {events:?}") };
            ensure!(outcome.turn.status == TurnStatus::Interrupted, "status {:?}", outcome.turn.status);
            let status = outcome.items.iter().find_map(|i| match i {
                ThreadItem::CommandExecution(c) => Some(c.status.clone()),
                _ => None,
            });
            ensure!(status == Some(CommandExecutionStatus::Declined), "command status {status:?}");
            ensure!(!probe.exists(), "an interrupted command ran");
        }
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
    ensure!(gone(pid), "the server is still running");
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
