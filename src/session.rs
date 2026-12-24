//! Persistent subprocess session — 3-task architecture.
//!
//!   `reader_task`   — reads stdout; answers CLI control requests (hooks,
//!                   `can_use_tool`, `mcp_message`), routes control responses to
//!                   waiters, fans every other frame out to all subscribers
//!                   (lossless by default, bounded for opt-in observers)
//!   `writer_task`   — drains the stdin channel into the subprocess
//!   `watchdog_task` — waits for exit, marks the session dead, keeps stderr tail
//!
//! Wire protocol verified against `claude_agent_sdk` 0.1.48
//! (_internal/query.py, _`internal/transport/subprocess_cli.py`) and a live
//! Claude Code 2.1.329 binary.
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use dashmap::DashMap;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::hooks::HookRegistry;
use crate::mcp::{server_map, CallRegistration, SdkMcpServer};
use crate::protocol::{
    Autocompact, CanUseToolRequest, ControlRequest, ControlRequestBody, ControlResponse, Effort,
    ElicitationRequest, ElicitationResponse, InboundControlResponseBody, InboundMessage, Initialize,
    OutboundControlRequest, PermissionMode, PermissionPrompts, ResultMessage, SideAnswer, SideQuestion, Thinking,
    ThinkingDisplay, ToolDecision,
    UserDialogRequest, UserDialogResponse,
};

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Error of a session operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// An I/O error, e.g. spawning the CLI or opening a recording file.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// A frame could not be serialized or parsed.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// The CLI process exited.
    #[error("process exited (code: {code:?}); stderr tail:\n{stderr}")]
    ProcessExited {
        /// Exit code; `None` when killed by a signal.
        code: Option<i32>,
        /// Last lines the CLI wrote to stderr.
        stderr: String,
    },
    /// The session was closed, or stdin is gone.
    #[error("session closed")]
    Closed,
    /// A turn is running; the conversation can only be appended to between turns.
    #[error("a turn is running")]
    Busy,
    /// The CLI answered a control request with an error.
    #[error("control request `{subtype}` failed: {error}")]
    ControlError {
        /// The request's `subtype`.
        subtype: String,
        /// The CLI's error message.
        error: String,
        /// The CLI's `error_code`, e.g. `side_question_busy`; `None` when it
        /// sent none or the SDK refused the request itself.
        code: Option<String>,
    },
    /// No answer to the control request (named by its `subtype`) in time
    /// (`SessionOptions::control_timeout` for requests after initialize).
    #[error("control request `{0}` timed out")]
    ControlTimeout(String),
    /// Inline delivery requires an object and an explicit acknowledgement from the CLI.
    #[error("initialize settings: {0}")]
    InitializeSettings(&'static str),
    /// The session's transcript is not saved
    /// (`SessionOptions::persist_session` is off), so its process cannot be
    /// closed and resumed later.
    #[error("the session is not persisted and cannot be resumed")]
    NotResumable,
    /// A recording passed to `replay` that cannot be replayed.
    #[error("invalid recording: {0}")]
    InvalidRecording(String),
    /// [`Session::detach`] was refused: the session runs no CLI process
    /// whose pipes can be handed over, or it is closing.
    #[error("cannot detach: {0}")]
    NotDetachable(&'static str),
}

/// `Result` with `SessionError`.
pub type Result<T> = std::result::Result<T, SessionError>;

use crate::lifecycle::SessionState;

/// How long [`Session::detach`] waits for running request handlers, the
/// writer and the reader.
pub const DETACH_GRACE: Duration = Duration::from_secs(5);

/// A CLI a [`Session`] stopped driving with [`Session::detach`]: what
/// [`Session::adopt`] needs, besides the pipe ends, to drive it again.
/// Plain data, for a host to write down across its `exec`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Detached {
    /// The CLI's pid, also its process group.
    pub pid: i32,
    /// Read first, before the pipe: requests the CLI made that got no answer,
    /// then the stdout bytes that were read and not handled. Raw bytes: they
    /// can end inside a UTF-8 character.
    stdout: Vec<u8>,
    session_id: Option<String>,
    next_request_id: u64,
    initialize_response: Option<serde_json::Value>,
    cli_version: Option<String>,
    /// The model last set; `None` when an update's outcome is unknown.
    model: Option<Option<String>>,
    retire: bool,
    /// Uuid and timestamp of each prompt whose turn has not ended.
    prompts: Vec<(String, Option<String>)>,
    dynamic_grants: Option<Vec<String>>,
    code_mode_active: Option<bool>,
}

/// Windows: what [`Session::detach`] hands over besides [`Detached`]. Every
/// handle must reach the adopter (inherited or duplicated): a pipe end left
/// behind is output lost, and the job's handle keeps the CLI alive.
#[cfg(windows)]
#[derive(Debug)]
pub struct DetachedHandles {
    /// The write end of the CLI's stdin.
    pub stdin: std::os::windows::io::OwnedHandle,
    /// The read end of the CLI's stdout.
    pub stdout: std::os::windows::io::OwnedHandle,
    /// The read end of the CLI's stderr.
    pub stderr: std::os::windows::io::OwnedHandle,
    /// The CLI process, to wait for its exit.
    pub process: std::os::windows::io::OwnedHandle,
    /// The job holding the CLI and what it started; `None` when Windows
    /// refused one. Closing its last handle ends them all.
    pub job: Option<std::os::windows::io::OwnedHandle>,
}

/// A CLI request whose handler waits for a person: carrying it across a
/// detach asks again, which is harmless; a hook or tool call would run twice.
fn waits_for_person(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok_and(|v| {
        matches!(v["request"]["subtype"].as_str(), Some("can_use_tool" | "elicitation" | "request_user_dialog"))
    })
}

fn mark_closing(state: &watch::Sender<SessionState>) {
    state.send_if_modified(|current| {
        if *current != SessionState::Running { return false; }
        *current = SessionState::Closing;
        true
    });
}

const STDERR_TAIL_LINES: usize = 40;
/// Longest stderr line kept in the tail.
const STDERR_TAIL_LINE_BYTES: usize = 8 * 1024;
/// Longest stderr line read; the rest of a longer one is discarded, so
/// `on_stderr` gets its first 64 KiB.
const STDERR_LINE_BYTES: usize = 64 * 1024;
/// After the CLI exits, how long stderr may still deliver its last lines.
const STDERR_LINGER: Duration = Duration::from_millis(500);
/// After the CLI's exit is recorded, how long stdout may stay silent before
/// the reader stops: a process the CLI started can hold the pipe open.
const STDOUT_LINGER: Duration = Duration::from_millis(100);
/// How long tool process groups get between SIGTERM and SIGKILL.
#[cfg(unix)]
const GROUP_GRACE: Duration = Duration::from_secs(2);
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
/// Consecutive runtime MCP updates of unknown outcome a session accepts.
const MAX_UNCERTAIN_MCP_UPDATES: usize = 3;
/// Default of `SessionOptions::control_timeout`.
pub const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `Session::side_question` waits: the deadline Claude Code itself
/// gives a side question (binary `side_question` handler, 660000 ms).
const SIDE_QUESTION_TIMEOUT: Duration = Duration::from_secs(660);
/// How long `close()` waits after closing stdin, and after each signal.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

// ─── Options ─────────────────────────────────────────────────────────────────

type PermFuture = Pin<Box<dyn Future<Output = ToolDecision> + Send + 'static>>;

/// Async tool-permission handler. Setting one makes the CLI ask the host
/// (via `can_use_tool`) whenever its own permission rules would prompt.
#[derive(Clone)]
pub struct CanUseTool(Arc<dyn Fn(CanUseToolRequest) -> PermFuture + Send + Sync>);

impl CanUseTool {
    /// Wrap an async handler.
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(CanUseToolRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ToolDecision> + Send + 'static,
    {
        Self(Arc::new(move |req| Box::pin(f(req))))
    }
}

type ElicitFuture = Pin<Box<dyn Future<Output = ElicitationResponse> + Send + 'static>>;

/// Answers MCP elicitations (an MCP server asking the user for input).
/// Without one, the CLI is told the request is unsupported.
#[derive(Clone)]
pub struct OnElicitation(Arc<dyn Fn(ElicitationRequest) -> ElicitFuture + Send + Sync>);

impl OnElicitation {
    /// Wrap an async handler.
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(ElicitationRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ElicitationResponse> + Send + 'static,
    {
        Self(Arc::new(move |req| Box::pin(f(req))))
    }
}

type DialogFuture = Pin<Box<dyn Future<Output = UserDialogResponse> + Send + 'static>>;

/// Renders `request_user_dialog` dialogs and returns the user's choice,
/// e.g. `UserDialogResponse::completed("retry_fallback")` for a
/// `refusal_fallback_prompt`. List the kinds it handles in
/// `Initialize::supported_dialog_kinds`; the CLI sends no other kind.
#[derive(Clone)]
pub struct OnUserDialog(Arc<dyn Fn(UserDialogRequest) -> DialogFuture + Send + Sync>);

impl OnUserDialog {
    /// Wrap an async handler.
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(UserDialogRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = UserDialogResponse> + Send + 'static,
    {
        Self(Arc::new(move |req| Box::pin(f(req))))
    }
}

/// Receives every stderr line of the CLI as it is written.
#[derive(Clone)]
pub struct OnStderr(Arc<dyn Fn(&str) + Send + Sync>);

impl OnStderr {
    /// Wrap a callback.
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

/// Options of `Session::mcp_call`.
#[derive(Debug, Clone, Default)]
pub struct McpCall {
    /// External tools use the CLI timeout bounds. In-process tools use
    /// this deadline, then the server timeout or session control timeout.
    pub timeout: Option<Duration>,
    /// The result goes to a program, not a model: content comes back as
    /// the server's own MCP blocks.
    pub result_not_for_model: bool,
    /// Request CLI permission checks on external tools. For local tools,
    /// require approval by the host's `can_use_tool` callback.
    pub check_permissions: bool,
    /// Request the tool error payload on supported CLIs. Inspect isError on successful replies.
    pub soft_error_result: bool,
}

/// Options of `Session::reload_plugins`.
#[derive(Debug, Clone, Default)]
pub struct ReloadPlugins {
    /// Plugins to load as well, in the `Initialize::plugins` shape.
    pub add_plugins: Vec<serde_json::Value>,
    /// Skip the reload when it would change the tool list the prompt cache
    /// depends on.
    pub hold_on_cache_impact: bool,
    /// Fail with `reload_plugins_busy` instead of reloading during a turn.
    pub refuse_if_busy: bool,
}

macro_rules! opaque_debug {
    ($($t:ident),*) => {$(
        impl fmt::Debug for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($t), "(..)"))
            }
        }
    )*};
}
opaque_debug!(CanUseTool, OnElicitation, OnUserDialog, OnStderr);

/// How a newly spawned CLI receives startup settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SettingsDelivery {
    /// Use the existing --settings argument, including path support.
    #[default]
    Argv,
    /// Send JSON over stdin and require acknowledgement before exposing the session.
    /// File paths are read as JSON relative to the session working directory.
    Initialize,
}

/// Destination of an update_settings control request.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingsSource {
    /// Project-local outputStyle.
    LocalSettings,
    /// User effortLevel.
    UserSettings,
    /// Project entry in the user configuration. Accepts the user's explicit
    /// hasClaudeMdExternalIncludesApproved choice as a string ("true" or "false").
    ProjectConfig,
}

/// How to spawn and configure the CLI process.
#[derive(Clone)]
pub struct SessionOptions {
    /// Path of the `claude` executable. Default: `claude` (looked up on `PATH`).
    pub binary: PathBuf,
    /// Working directory of the CLI process. `None` = inherit.
    pub cwd: Option<PathBuf>,
    /// `--model`
    pub model: Option<String>,
    /// `--effort`. `None` = CLI default.
    pub effort: Option<Effort>,
    /// `--permission-mode`
    pub permission_mode: Option<PermissionMode>,
    /// `--fallback-model`: models to try, in order, when the main model is
    /// busy or unavailable (`AgentEvent::ModelFallback` reports a switch).
    pub fallback_model: Option<String>,
    /// `--thinking`.
    pub thinking: Option<Thinking>,
    /// `--thinking-display`.
    pub thinking_display: Option<ThinkingDisplay>,
    /// `--max-thinking-tokens` (older models; newer ones use `thinking`/`effort`).
    pub max_thinking_tokens: Option<u32>,
    /// `--max-turns`: a turn stops with `TurnErrorKind::MaxTurns` after this
    /// many agentic turns.
    pub max_turns: Option<u32>,
    /// `--max-budget-usd`: a turn stops with `TurnErrorKind::MaxBudget` once
    /// the session has spent this much.
    pub max_budget_usd: Option<f64>,
    /// `--task-budget`: API-side task budget in tokens.
    pub task_budget: Option<u32>,
    /// `--resume <id>`: continue an existing session's transcript.
    pub resume: Option<String>,
    /// Opt in to resuming a session started under another account or API key.
    pub allow_account_switch: bool,
    /// `--resume-session-at <message id>`: with `resume`, keep the transcript
    /// only up to this message.
    pub resume_session_at: Option<String>,
    /// `--continue`: continue the most recent conversation in `cwd`.
    pub continue_conversation: bool,
    /// `--fork-session`: with `resume`/`continue_conversation`, continue in a
    /// new session id instead of appending to the old transcript.
    pub fork_session: bool,
    /// `--session-id`: use this UUID as the session id.
    pub session_id: Option<String>,
    /// `false` adds `--no-session-persistence`: no transcript is written,
    /// so the session cannot be resumed.
    pub persist_session: bool,
    /// `--name`: display name of the session.
    pub name: Option<String>,
    /// Enable tool search: sets `ENABLE_TOOL_SEARCH=1`.
    /// Source: chunk-dnmy4w56.js:189
    pub tool_search: bool,
    /// Stream partial chunks (`--include-partial-messages`).
    pub include_partial: bool,
    /// Request labels for groups of tool calls from Claude Code. Off by default.
    /// Explicit `env` entries take precedence. The CLI may omit labels.
    pub include_tool_use_summaries: bool,
    /// Hook handlers, sent to the CLI in the initialize request.
    pub hooks: HookRegistry,
    /// Tool-permission handler; adds `--permission-prompt-tool stdio`.
    /// Source: `subprocess_cli.py:218`
    pub can_use_tool: Option<CanUseTool>,
    /// Route permission prompts to the SDK to enable exact runtime MCP grants
    /// with [`Session::set_mcp_servers_with_permissions`]. An explicit
    /// `can_use_tool` callback always has the final decision.
    pub dynamic_mcp_permissions: bool,
    /// On macOS, also identify orphaned system executables by an inherited
    /// file descriptor. Reserves fd 9 and `CLAUDE_CODE_SHELL_PREFIX`.
    #[cfg(target_os = "macos")]
    pub track_shell_children: bool,
    /// In-process tool servers. Their tools are added to `allowed_tools`
    /// automatically: the host defined them, so asking permission is noise.
    pub mcp_servers: Vec<SdkMcpServer>,
    /// `--allowedTools`: tools that run without a permission prompt.
    pub allowed_tools: Vec<String>,
    /// `--disallowedTools`: tools removed from the model's toolset.
    pub disallowed_tools: Vec<String>,
    /// `--tools`: the built-in tools available. `Some(vec![])` = none,
    /// `None` = all.
    pub tools: Option<Vec<String>>,
    /// `--add-dir`: extra directories tools may access.
    pub add_dirs: Vec<PathBuf>,
    /// `--strict-mcp-config`: ignore MCP servers from settings files.
    pub strict_mcp_config: bool,
    /// `--agent`: run the session as this agent.
    pub agent: Option<String>,
    /// `--append-subagent-system-prompt`: appended to every subagent's
    /// system prompt.
    pub append_subagent_system_prompt: Option<String>,
    /// `--plugin-dir`: load plugins from these directories.
    pub plugin_dirs: Vec<PathBuf>,
    /// `--betas`: API beta headers.
    pub betas: Vec<String>,
    /// `--debug-file`: write the CLI's debug log here.
    pub debug_file: Option<PathBuf>,
    /// `--plugin-url`: fetch plugin .zip files for this session only.
    pub plugin_urls: Vec<String>,
    /// `--file`: files to download at startup, as `file_id:relative_path`.
    pub files: Vec<String>,
    /// `--autocompact`: auto-compact window.
    pub autocompact: Option<Autocompact>,
    /// `--permission-prompts`: who answers permission prompts.
    pub permission_prompts: Option<PermissionPrompts>,
    /// `--messaging-socket-path`: where the CLI listens for messages from
    /// other Claude Code sessions, so the host knows its address (the
    /// `uds:<path>` other sessions send to). The CLI picks a path under
    /// `/tmp/cc-socks` when unset.
    pub messaging_socket_path: Option<std::path::PathBuf>,
    /// `--worktree`: run in a new git worktree; `Some(None)` names it
    /// automatically.
    pub worktree: Option<Option<String>>,
    /// `--bare`: minimal mode (no settings/plugin hooks, LSP, plugin sync, …).
    pub bare: bool,
    /// `--safe-mode`: start with every customization off (CLAUDE.md,
    /// skills, plugins, hooks, MCP servers, …).
    pub safe_mode: bool,
    /// `--restricted`: remove the built-in tools that run commands or code,
    /// and `WebFetch`, unless `tools` names them.
    pub restricted: bool,
    /// `--disable-slash-commands`: no skills or commands.
    pub disable_slash_commands: bool,
    /// `--brief`: give Claude the `SendUserMessage` tool.
    pub brief: bool,
    /// `--include-hook-events`: emit hook lifecycle frames
    /// (`AgentEvent::System`).
    pub include_hook_events: bool,
    /// Extra CLI arguments, appended verbatim — for flags this struct does
    /// not name.
    pub extra_args: Vec<String>,
    /// How long `Session::control` waits for the CLI's answer.
    pub control_timeout: Duration,
    /// Answers MCP elicitations.
    pub on_elicitation: Option<OnElicitation>,
    /// Renders `request_user_dialog` dialogs.
    pub on_user_dialog: Option<OnUserDialog>,
    /// Receives CLI stderr lines live (the last lines are also kept for
    /// `SessionError::ProcessExited`).
    pub on_stderr: Option<OnStderr>,
    /// `--setting-sources`: which settings files to load ("user", "project",
    /// "local"). `Some(vec![])` loads none — the session ignores the user's
    /// global CLAUDE.md, skills, permission rules and hooks, and turns get
    /// much cheaper. `None` = CLI default (all).
    /// Source: `subprocess_cli.py:275–280`
    pub setting_sources: Option<Vec<String>>,
    /// `--settings`: inline settings object (permissions, env, shell `hooks`, …),
    /// or a path relative to `cwd`.
    pub settings: Option<serde_json::Value>,
    /// Record CLI frames with host timestamps on prompt echoes for `replay::replay`.
    pub record: Option<PathBuf>,
    /// Start the CLI with an empty environment plus `env` only. The CLI then
    /// needs at least HOME and PATH (and credentials) passed through `env`.
    /// `false` (default) inherits the parent environment, like the official SDKs.
    pub clear_env: bool,
    /// Default deadline for background Bash commands. The CLI applies its own bounds.
    /// An explicit BASH_DEFAULT_BACKGROUND_TIMEOUT_MS in `env` takes precedence.
    pub bash_default_background_timeout: Option<Duration>,
    /// Extra env vars passed to the subprocess.
    pub env: Vec<(String, String)>,
    /// Longest stdout line (one frame) accepted from the CLI, in bytes.
    /// A longer line is not a frame this SDK could hold in memory safely:
    /// the session stops reading and ends as if stdout had closed.
    /// Default 256 MiB; `None` removes the limit.
    pub max_frame_bytes: Option<usize>,
}

// Environment, arguments, settings and MCP configuration can contain credentials.
impl fmt::Debug for SessionOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionOptions")
            .field("clear_env", &self.clear_env)
            .field("control_timeout", &self.control_timeout)
            .finish_non_exhaustive()
    }
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("claude"),
            cwd: None,
            model: None,
            effort: None,
            permission_mode: None,
            fallback_model: None,
            thinking: None,
            thinking_display: None,
            max_thinking_tokens: None,
            max_turns: None,
            max_budget_usd: None,
            task_budget: None,
            resume: None,
            allow_account_switch: false,
            resume_session_at: None,
            continue_conversation: false,
            fork_session: false,
            session_id: None,
            persist_session: true,
            name: None,
            tool_search: false,
            include_partial: false,
            include_tool_use_summaries: false,
            hooks: HookRegistry::new(),
            can_use_tool: None,
            dynamic_mcp_permissions: false,
            #[cfg(target_os = "macos")]
            track_shell_children: false,
            mcp_servers: vec![],
            allowed_tools: vec![],
            disallowed_tools: vec![],
            tools: None,
            add_dirs: vec![],
            strict_mcp_config: false,
            agent: None,
            append_subagent_system_prompt: None,
            plugin_dirs: vec![],
            betas: vec![],
            debug_file: None,
            plugin_urls: vec![],
            files: vec![],
            autocompact: None,
            permission_prompts: None,
            messaging_socket_path: None,
            worktree: None,
            bare: false,
            safe_mode: false,
            restricted: false,
            disable_slash_commands: false,
            brief: false,
            include_hook_events: false,
            extra_args: vec![],
            control_timeout: DEFAULT_CONTROL_TIMEOUT,
            on_elicitation: None,
            on_user_dialog: None,
            on_stderr: None,
            setting_sources: None,
            settings: None,
            record: None,
            clear_env: false,
            bash_default_background_timeout: None,
            env: vec![],
            max_frame_bytes: Some(256 << 20),
        }
    }
}

// ─── Session ─────────────────────────────────────────────────────────────────

/// Receives every frame the CLI emits after `subscribe()`; `None` once the
/// CLI's stdout has ended.
pub type EventRx = mpsc::UnboundedReceiver<Arc<InboundMessage>>;

/// A bounded observer. After overflow, drain queued frames and check
/// [Self::lagged] to distinguish a disconnect from normal EOF.
pub struct BoundedEvents {
    rx: mpsc::Receiver<Arc<InboundMessage>>,
    overflow: Arc<AtomicBool>,
}

impl BoundedEvents {
    /// Receive the next buffered frame, or None once disconnected.
    pub async fn recv(&mut self) -> Option<Arc<InboundMessage>> {
        self.rx.recv().await
    }
    /// True when a full queue caused the reader to disconnect this observer.
    pub fn lagged(&self) -> bool {
        self.overflow.load(Ordering::Acquire)
    }
}

/// Subscribers of the reader task. `ended` turns new subscriptions into
/// already-closed receivers once stdout is gone.
#[derive(Default)]
struct Fanout {
    code_mode_active: Option<bool>,
    subs: Vec<mpsc::UnboundedSender<Arc<InboundMessage>>>,
    observers: Vec<(mpsc::Sender<Arc<InboundMessage>>, Arc<AtomicBool>)>,
    ended: bool,
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

type Pending = DashMap<String, oneshot::Sender<InboundControlResponseBody>>;

/// How the CLI ended, recorded by the watchdog.
#[derive(Debug, Clone)]
pub(crate) struct ExitInfo {
    pub(crate) code: Option<i32>,
    pub(crate) stderr: String,
}

/// Byte streams of a running CLI — a real subprocess or a replay.
pub(crate) struct Transport {
    pub(crate) stdin: Box<dyn AsyncWrite + Unpin + Send>,
    pub(crate) stdout: Box<dyn AsyncRead + Unpin + Send>,
    /// Resolves with the exit code when the CLI has exited.
    pub(crate) exit: Pin<Box<dyn Future<Output = Option<i32>> + Send>>,
    /// Polled after `exit`: the last stderr lines.
    pub(crate) stderr_tail: Pin<Box<dyn Future<Output = String> + Send>>,
    /// Unix: process group of the CLI and everything it started (Bash
    /// tools, …). Windows: the CLI's pid, root of its process tree.
    pub(crate) pgid: Option<i32>,
    /// A CLI running in this process (the simulator, a replay): aborting
    /// its task is what a signal is to a process.
    pub(crate) task: Option<tokio::task::AbortHandle>,
    #[cfg(unix)]
    pub(crate) marker: Option<crate::process_tree::SessionMarker>,
    /// Unix, a CLI process: copies of its stdin, stdout and stderr pipe ends,
    /// kept so [`Session::detach`] can hand the running CLI to another process.
    #[cfg(unix)]
    pub(crate) fds: Option<[std::os::fd::OwnedFd; 3]>,
    /// Windows: a job holding the CLI and every process it starts; closing
    /// its last handle ends them.
    #[cfg(windows)]
    pub(crate) job: Option<std::os::windows::io::OwnedHandle>,
    /// Windows, a CLI process: copies of its stdin, stdout and stderr pipe
    /// ends and a handle to the process, kept so [`Session::detach`] can hand
    /// the running CLI to another process.
    #[cfg(windows)]
    pub(crate) handles: Option<[std::os::windows::io::OwnedHandle; 4]>,
}

/// A live Claude Code session. Cheap to clone — backed by `Arc<SessionInner>`.
///
/// Handlers in `SessionOptions` (`can_use_tool`, hooks, …) are owned by the
/// session; one that needs the session should capture `Session::downgrade()`,
/// since a captured `Session` keeps it, and the CLI, alive forever.
#[derive(Clone)]
pub struct Session(Arc<SessionInner>);

/// A `Session` handle that does not keep the session alive.
#[derive(Clone)]
pub struct WeakSession(std::sync::Weak<SessionInner>);

impl WeakSession {
    /// The session, unless every `Session` handle is gone.
    pub fn upgrade(&self) -> Option<Session> {
        self.0.upgrade().map(Session)
    }
}

impl fmt::Debug for WeakSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WeakSession(..)")
    }
}

enum ModelSelection {
    Known(Option<String>),
    // A cancelled or timed-out update may already have reached the CLI.
    Unknown,
}

struct SessionInner {
    /// Current session id; every `system` frame carries it and `/clear`
    /// starts a new one.
    session_id: Arc<RwLock<Option<String>>>,
    /// `None` after `close()`; dropping the last sender ends the writer task,
    /// which closes the CLI's stdin.
    stdin_tx: Mutex<Option<mpsc::Sender<Outbound>>>,
    fanout: Arc<std::sync::Mutex<Fanout>>,
    /// Host-initiated control requests awaiting a `control_response`.
    pending: Arc<Pending>,
    next_request_id: AtomicU64,
    state: watch::Sender<SessionState>,
    exit: watch::Receiver<Option<ExitInfo>>,
    pgid: Option<i32>,
    task: Option<tokio::task::AbortHandle>,
    #[cfg(unix)]
    marker: std::sync::Mutex<Option<crate::process_tree::SessionMarker>>,
    include_partial: bool,
    initialize_response: OnceLock<serde_json::Value>,
    cli_version: OnceLock<String>,
    model: Mutex<ModelSelection>,
    mcp_update: Mutex<()>,
    /// Prompt and runtime tool overrides survive /clear and cannot be pooled.
    retire: AtomicBool,
    control_timeout: Duration,
    responder: Arc<Responder>,
    /// Prompts sent whose turn has not ended yet.
    prompts: Arc<PromptsInFlight>,
    /// `true` once the reader has handled the last stdout line.
    reader_done: watch::Receiver<bool>,
    /// The host called `close()`: errors read `Closed`, not `ProcessExited`.
    closed: AtomicBool,
    /// `close()` has ended the CLI and what it started; `Drop` skips it.
    group_ended: AtomicBool,
    /// Windows: dropping it ends every process in it; `None` once ended.
    #[cfg(windows)]
    job: std::sync::Mutex<Option<std::os::windows::io::OwnedHandle>>,
    /// Windows, a CLI process: its pipe ends and process handle for
    /// [`Session::detach`]. Taken before stdin closes, as `fds` on Unix.
    #[cfg(windows)]
    handles: std::sync::Mutex<Option<[std::os::windows::io::OwnedHandle; 4]>>,
    /// Unix, a CLI process: its pipe ends for [`Session::detach`]. Taken
    /// before stdin closes, or the copy would keep the CLI from seeing EOF.
    #[cfg(unix)]
    fds: std::sync::Mutex<Option<[std::os::fd::OwnedFd; 3]>>,
    /// Tells the reader to stop for [`Session::detach`].
    detach: watch::Sender<bool>,
    /// The reader's unread stdout bytes, once it stopped for a detach.
    unread: std::sync::Mutex<Option<oneshot::Receiver<Vec<u8>>>>,
    /// `true` once the writer has written every queued frame and stopped.
    writer_done: watch::Receiver<bool>,
    /// Reader, writer and watchdog.
    _tasks: [JoinHandle<()>; 3],
}

/// What the reader task needs to answer CLI control requests.
struct Responder {
    /// Weak: only the Session keeps stdin open, so dropping or closing the
    /// Session ends the CLI even while the reader task is still running.
    stdin_tx: mpsc::WeakSender<Outbound>,
    stdin_budget: Arc<tokio::sync::Semaphore>,
    hooks: HookRegistry,
    can_use_tool: Option<CanUseTool>,
    on_elicitation: Option<OnElicitation>,
    on_user_dialog: Option<OnUserDialog>,
    /// Servers from `SessionOptions::mcp_servers`.
    mcp_servers: Vec<SdkMcpServer>,
    /// Servers set later with `Session::set_mcp_servers`.
    dynamic_mcp_servers: RwLock<Vec<SdkMcpServer>>,
    dynamic_grants: Option<RwLock<Vec<String>>>,
    /// Runtime server updates in a row whose outcome is unknown (timed out
    /// or cancelled). Each keeps one more generation of servers answering.
    uncertain_mcp_updates: std::sync::atomic::AtomicUsize,
    /// Running handlers of CLI control requests, by request id, so a
    /// `control_cancel_request` can stop them, with the request's line so
    /// [`Session::detach`] can carry one that is still unanswered.
    in_flight: DashMap<String, (tokio::task::AbortHandle, String)>,
    /// The session's id, for `ToolContext::session_id`.
    session_id: Arc<RwLock<Option<String>>>,
}

impl Session {
    /// Spawn a Claude Code subprocess and complete the initialize handshake.
    ///
    ///   1. spawn `claude --output-format stream-json --verbose
    ///      --input-format stream-json --await-initialize …`
    ///   2. write the `initialize` control request (with `opts.hooks`)
    ///   3. wait for its `control_response`
    pub async fn spawn(opts: SessionOptions, init: Initialize) -> Result<Self> {
        Self::spawn_with_settings_delivery(opts, init, SettingsDelivery::Argv).await
    }

    /// Spawn with explicit settings delivery. Initialization never retries via argv.
    pub async fn spawn_with_settings_delivery(
        opts: SessionOptions, init: Initialize, delivery: SettingsDelivery,
    ) -> Result<Self> {
        let mut cmd = Command::new(&opts.binary);
        // First, so the variables set below survive it.
        if opts.clear_env {
            cmd.env_clear();
        }
        cmd.args([
            "--output-format", "stream-json",
            "--verbose",
            "--input-format", "stream-json",
            "--await-initialize",
            // Echo each prompt when its turn starts: Agent uses it as the
            // turn boundary. Source: `claude --help`
            "--replay-user-messages",
        ]);
        if opts.include_partial {
            cmd.arg("--include-partial-messages");
        }
        if let Some(ref m) = opts.model {
            cmd.args(["--model", m]);
        }
        cmd.args(cli_args(&opts));
        let allowed: Vec<String> = opts.allowed_tools.iter().cloned()
            .chain(opts.mcp_servers.iter().flat_map(SdkMcpServer::qualified_tool_names))
            .collect();
        if !allowed.is_empty() {
            cmd.args(["--allowedTools", &allowed.join(",")]);
        }
        if !opts.disallowed_tools.is_empty() {
            cmd.args(["--disallowedTools", &opts.disallowed_tools.join(",")]);
        }
        let settings = match (&opts.settings, delivery == SettingsDelivery::Initialize) {
            (Some(serde_json::Value::String(path)), true) => {
                Some(read_settings_file(path, opts.cwd.as_deref()).await?)
            }
            (settings, _) => settings.clone(),
        };
        let mut startup_settings = None;
        match settings {
            Some(settings) if delivery == SettingsDelivery::Initialize => {
                if !settings.is_object() {
                    return Err(SessionError::InitializeSettings("expected a JSON object"));
                }
                cmd.arg("--initialize-fields=settings");
                startup_settings = Some(settings);
            }
            // A string is a settings file path; anything else is inline JSON.
            Some(serde_json::Value::String(path)) => {
                cmd.args(["--settings", &path]);
            }
            Some(settings) => {
                cmd.args(["--settings", &settings.to_string()]);
            }
            None => {}
        }
        cmd.args(&opts.extra_args);
        if let Some(ref cwd) = opts.cwd {
            cmd.current_dir(cwd);
        }
        // An SDK entrypoint, also when the host itself runs under Claude
        // Desktop or VS Code, whose values the CLI would otherwise inherit
        // and act on. `opts.env` may override it.
        cmd.env("CLAUDE_CODE_ENTRYPOINT", "sdk-cli");
        if opts.include_tool_use_summaries {
            cmd.env("CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES", "1");
        }
        if opts.tool_search {
            cmd.env("ENABLE_TOOL_SEARCH", "1");
        }
        if let Some(timeout) = opts.bash_default_background_timeout {
            cmd.env("BASH_DEFAULT_BACKGROUND_TIMEOUT_MS", timeout.as_millis().to_string());
        }
        for (k, v) in &opts.env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false); // close() / Drop end the whole process group instead
        // Own process group: tools the CLI starts (Bash, background tasks)
        // join it, so close() and Drop can end them too.
        #[cfg(unix)]
        cmd.process_group(0);

        // Before spawning, so a bad path leaves no process behind.
        let record = open_record(&opts).await?;
        #[cfg(unix)]
        let marker = Some(crate::process_tree::SessionMarker::install(&mut cmd, &opts)?);
        let mut child = cmd.spawn()?;
        let pgid = child.id().and_then(|id| i32::try_from(id).ok());
        #[cfg(windows)]
        let job = child.raw_handle().and_then(job_for);
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(SessionError::Io(std::io::Error::other("subprocess pipes missing")));
        };
        #[cfg(unix)]
        let fds = {
            use std::os::fd::AsFd;
            Some([
                stdin.as_fd().try_clone_to_owned()?,
                stdout.as_fd().try_clone_to_owned()?,
                stderr.as_fd().try_clone_to_owned()?,
            ])
        };
        #[cfg(windows)]
        let (stdout, handles) = {
            use std::os::windows::io::AsHandle;
            let process = crate::win_handles::process_handle(&child)?;
            let stdout = stdout.into_owned_handle()?;
            let kept = [
                stdin.as_handle().try_clone_to_owned()?,
                stdout.try_clone()?,
                stderr.as_handle().try_clone_to_owned()?,
                process,
            ];
            (crate::win_pipe::PipeReader::new(stdout), Some(kept))
        };
        let tail = Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let mut drain = tokio::spawn(drain_stderr(stderr, opts.on_stderr.clone(), tail.clone()));
        // Exit is the child's, not stderr's EOF: a tool the CLI started can
        // inherit stderr and hold it open after the CLI is gone.
        let exit = Box::pin(async move { child.wait().await.ok().and_then(|s| s.code()) });
        let stderr_tail = Box::pin(async move {
            if tokio::time::timeout(STDERR_LINGER, &mut drain).await.is_err() {
                drain.abort();
            }
            Vec::from(std::mem::take(&mut *lock(&tail))).join("\n")
        });
        let transport = Transport {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            exit,
            stderr_tail,
            pgid,
            task: None,
            #[cfg(unix)]
            marker,
            #[cfg(unix)]
            fds,
            #[cfg(windows)]
            job,
            #[cfg(windows)]
            handles,
        };
        Self::connect(transport, opts, init, record, startup_settings).await
    }

    /// Run a session over byte streams the host opened itself, for a CLI
    /// that runs somewhere else: behind SSH, a socket, a container's exec
    /// stream. `output` carries the CLI's stdout, `input` its stdin, and
    /// `exit` resolves with the exit code once the remote CLI is gone
    /// (`None` when unknown). The remote side starts the CLI with the
    /// stream-json flags [`Session::spawn`] uses; of `opts`, the handlers
    /// (hooks, `can_use_tool`, MCP servers, …), `record`, `control_timeout`
    /// and `max_frame_bytes` apply, and the process options do not.
    ///
    /// The session owns no process: `close()` closes `input` and waits for
    /// `exit`, and ending the remote process tree is the host's job.
    pub async fn connect_io<R, W, E>(output: R, input: W, exit: E, opts: SessionOptions, init: Initialize) -> Result<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        E: Future<Output = Option<i32>> + Send + 'static,
    {
        let record = open_record(&opts).await?;
        let transport = Transport {
            stdin: Box::new(input),
            stdout: Box::new(output),
            exit: Box::pin(exit),
            stderr_tail: Box::pin(async { String::new() }),
            pgid: None,
            task: None,
            #[cfg(unix)]
            marker: None,
            #[cfg(unix)]
            fds: None,
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            handles: None,
        };
        Self::connect(transport, opts, init, record, None).await
    }

    /// Run the session over an already-started CLI (process or replay) and
    /// complete the initialize handshake.
    pub(crate) async fn connect(
        transport: Transport,
        opts: SessionOptions,
        mut init: Initialize,
        record: Option<tokio::fs::File>,
        startup_settings: Option<serde_json::Value>,
    ) -> Result<Self> {
        init.hooks = opts.hooks.initialize_config();
        let session = Self::start(transport, opts, record);
        let body = serde_json::to_value(&init)?;
        let mut body = with_subtype(body, "initialize");
        let require_confirmation = startup_settings.is_some();
        if let Some(settings) = startup_settings {
            body["settings"] = settings;
        }
        let response = session.request_with_timeout(&body, INITIALIZE_TIMEOUT).await?;
        let _ = session.0.initialize_response.set(response);
        if require_confirmation && session.settings_applied() != Some(true) {
            session.close().await;
            return Err(SessionError::InitializeSettings("CLI did not confirm settings_applied"));
        }
        session.read_cli_version().await;
        Ok(session)
    }

    /// Run the session's reader, writer and watchdog over `transport`, without the handshake.
    fn start(transport: Transport, opts: SessionOptions, record: Option<tokio::fs::File>) -> Self {
        let Transport {
            stdin,
            stdout,
            exit: exit_fut,
            stderr_tail,
            pgid,
            task,
            #[cfg(unix)]
            marker,
            #[cfg(unix)]
            fds,
            #[cfg(windows)]
            job,
            #[cfg(windows)]
            handles,
        } = transport;
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Outbound>(256);
        let stdin_budget = Arc::new(tokio::sync::Semaphore::new(STDIN_QUEUE_BYTES));
        let fanout = Arc::new(std::sync::Mutex::new(Fanout::default()));
        let session_id = Arc::new(RwLock::new(None));
        let pending: Arc<Pending> = Arc::new(DashMap::new());
        let (state, _) = watch::channel(SessionState::Running);
        let (exit_tx, exit_rx) = watch::channel(None);
        let (reader_done_tx, reader_done) = watch::channel(false);
        let prompts = Arc::new(PromptsInFlight::default());
        let (detach, detach_rx) = watch::channel(false);
        let (unread_tx, unread_rx) = oneshot::channel();
        let (writer_done_tx, writer_done) = watch::channel(false);

        let writer = tokio::spawn(async move {
            let mut w = BufWriter::new(stdin);
            while let Some(Outbound { bytes, _budget }) = stdin_rx.recv().await {
                if w.write_all(&bytes).await.is_err()
                    || w.write_all(b"\n").await.is_err()
                    || w.flush().await.is_err()
                {
                    break;
                }
            }
            let _ = w.shutdown().await;
            let _ = writer_done_tx.send(true);
        });

        let state2 = state.clone();
        let watchdog = tokio::spawn(async move {
            let code = exit_fut.await;
            state2.send_replace(SessionState::Exited { code });
            let stderr = stderr_tail.await;
            let _ = exit_tx.send(Some(ExitInfo { code, stderr }));
        });

        let responder = Arc::new(Responder {
            stdin_tx: stdin_tx.downgrade(),
            stdin_budget,
            hooks: opts.hooks.clone(),
            can_use_tool: opts.can_use_tool.clone(),
            on_elicitation: opts.on_elicitation.clone(),
            on_user_dialog: opts.on_user_dialog.clone(),
            mcp_servers: opts.mcp_servers.iter().map(SdkMcpServer::for_session).collect(),
            dynamic_mcp_servers: RwLock::new(vec![]),
            dynamic_grants: opts.dynamic_mcp_permissions.then(|| RwLock::new(vec![])),
            uncertain_mcp_updates: std::sync::atomic::AtomicUsize::new(0),
            in_flight: DashMap::new(),
            session_id: session_id.clone(),
        });
        let reader = tokio::spawn(read_loop(stdout, Reader {
            record,
            exit: exit_rx.clone(),
            fanout: fanout.clone(),
            session_id: session_id.clone(),
            pending: pending.clone(),
            prompts: prompts.clone(),
            responder: responder.clone(),
            done: reader_done_tx,
            max_frame: opts.max_frame_bytes,
            detach: detach_rx,
            unread: Some(unread_tx),
        }));

        Session(Arc::new(SessionInner {
            session_id,
            stdin_tx: Mutex::new(Some(stdin_tx)),
            fanout,
            pending,
            next_request_id: AtomicU64::new(0),
            state,
            exit: exit_rx,
            pgid,
            task,
            #[cfg(unix)]
            marker: std::sync::Mutex::new(marker),
            include_partial: opts.include_partial,
            initialize_response: OnceLock::new(),
            cli_version: OnceLock::new(),
            model: Mutex::new(ModelSelection::Known(opts.model)),
            mcp_update: Mutex::new(()),
            retire: AtomicBool::new(false),
            control_timeout: opts.control_timeout,
            responder,
            prompts,
            reader_done,
            closed: AtomicBool::new(false),
            group_ended: AtomicBool::new(false),
            #[cfg(windows)]
            job: std::sync::Mutex::new(job),
            #[cfg(windows)]
            handles: std::sync::Mutex::new(handles),
            #[cfg(unix)]
            fds: std::sync::Mutex::new(fds),
            detach,
            unread: std::sync::Mutex::new(Some(unread_rx)),
            writer_done,
            _tasks: [reader, writer, watchdog],
        }))
    }

    /// A completed handshake determines compatibility. Versions are informational.
    async fn read_cli_version(&self) {
        let body = serde_json::json!({ "subtype": "get_binary_version" });
        let timeout = self.0.control_timeout.min(Duration::from_secs(2));
        if let Ok(reply) = self.request_with_timeout(&body, timeout).await
            && let Some(version) = reply["version"].as_str()
        {
            let _ = self.0.cli_version.set(version.to_owned());
        }
    }

    /// Stop driving the CLI without ending it, so another process can take it
    /// over with [`Session::adopt`]: a host that restarts by `exec` keeps its
    /// turns running. Returns what the adopter needs to know and the CLI's
    /// stdin, stdout and stderr pipe ends, to hand over (for example over a
    /// Unix socket); the process stays a child of this process across `exec`.
    ///
    /// Handlers still running for a CLI request are given [`DETACH_GRACE`] to
    /// answer, except those waiting for a person (`can_use_tool`,
    /// `elicitation`, `request_user_dialog`): an unanswered request is carried
    /// and the adopter's handler gets it again under the same request id. A
    /// hook or SDK MCP call still running after the grace is carried too, and
    /// runs a second time. Host requests still waiting for an answer fail.
    ///
    /// Afterwards this `Session` is closed: its calls fail with
    /// [`SessionError::Closed`] and dropping it signals nothing.
    #[cfg(unix)]
    pub async fn detach(&self) -> Result<(Detached, [std::os::fd::OwnedFd; 3])> {
        if *self.0.state.borrow() != SessionState::Running {
            return Err(SessionError::NotDetachable("the CLI is not running"));
        }
        let Some(fds) = lock(&self.0.fds).take() else {
            return Err(SessionError::NotDetachable("the session runs no CLI process of its own"));
        };
        let detached = self.stop_driving().await?;
        Ok((detached, fds))
    }

    /// [`Session::detach`] on Windows: the handed-over pipe ends come with a
    /// handle to the process and the job's handle, which the adopter must
    /// hold open (closing the job's last handle ends the CLI).
    #[cfg(windows)]
    pub async fn detach(&self) -> Result<(Detached, DetachedHandles)> {
        if *self.0.state.borrow() != SessionState::Running {
            return Err(SessionError::NotDetachable("the CLI is not running"));
        }
        let Some([stdin, stdout, stderr, process]) = lock(&self.0.handles).take() else {
            return Err(SessionError::NotDetachable("the session runs no CLI process of its own"));
        };
        let detached = self.stop_driving().await?;
        let job = lock(&self.0.job).take();
        Ok((detached, DetachedHandles { stdin, stdout, stderr, process, job }))
    }

    /// The part of [`Session::detach`] both systems share: stops the reader,
    /// the writer and the handlers, and says what the adopter needs.
    #[cfg(any(unix, windows))]
    async fn stop_driving(&self) -> Result<Detached> {
        self.0.closed.store(true, Ordering::Release);
        let deadline = tokio::time::Instant::now() + DETACH_GRACE;
        while tokio::time::Instant::now() < deadline
            && self.0.responder.in_flight.iter().any(|e| !waits_for_person(&e.value().1))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let carried: Vec<String> = self.0.responder.in_flight.iter().map(|e| e.value().1.clone()).collect();
        // The writer drains what is queued and stops; the kept copy of stdin
        // keeps the pipe open for the adopter.
        self.0.stdin_tx.lock().await.take();
        let mut writer_done = self.0.writer_done.clone();
        let _ = tokio::time::timeout(DETACH_GRACE, writer_done.wait_for(|d| *d)).await;
        let unread = lock(&self.0.unread).take();
        let _ = self.0.detach.send(true);
        let unread = match unread {
            Some(rx) => tokio::time::timeout(DETACH_GRACE, rx).await.ok().and_then(|r| r.ok()),
            None => None,
        };
        let Some(unread) = unread else {
            // The reader is gone: the CLI's stdout ended, and so did the CLI.
            return Err(SessionError::NotDetachable("the CLI's output ended"));
        };
        // Nothing may signal the CLI now: not `Drop`, not the watchdog's child handle.
        self.0.group_ended.store(true, Ordering::Release);
        #[cfg(unix)]
        lock(&self.0.marker).take();
        for task in &self.0._tasks {
            task.abort();
        }
        mark_closing(&self.0.state);
        let mut stdout = Vec::new();
        for line in carried {
            stdout.extend_from_slice(line.as_bytes());
            stdout.push(b'\n');
        }
        stdout.extend(unread);
        let model = match &*self.0.model.lock().await {
            ModelSelection::Known(m) => Some(m.clone()),
            ModelSelection::Unknown => None,
        };
        let detached = Detached {
            pid: self.0.pgid.ok_or(SessionError::NotDetachable("the CLI's pid is unknown"))?,
            stdout,
            session_id: self.session_id(),
            next_request_id: self.0.next_request_id.load(Ordering::Relaxed),
            initialize_response: self.0.initialize_response.get().cloned(),
            cli_version: self.0.cli_version.get().cloned(),
            model,
            retire: self.0.retire.load(Ordering::Acquire),
            prompts: self.0.prompts.snapshot(),
            dynamic_grants: self
                .0
                .responder
                .dynamic_grants
                .as_ref()
                .map(|g| g.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()),
            code_mode_active: lock(&self.0.fanout).code_mode_active,
        };
        Ok(detached)
    }

    /// Take over a CLI another process detached with [`Session::detach`]:
    /// read and write its pipes again, with no new `initialize`. Of `opts`,
    /// the handlers (hooks, `can_use_tool`, MCP servers, …) apply and must be
    /// the detached session's, hooks in the same order; requests the CLI made
    /// before the detach and got no answer to reach them first.
    ///
    /// The process must be a child of this one (the same process after `exec`).
    #[cfg(unix)]
    pub async fn adopt(mut detached: Detached, fds: [std::os::fd::OwnedFd; 3], opts: SessionOptions) -> Result<Self> {
        use tokio::io::AsyncReadExt;
        use tokio::net::unix::pipe;
        let kept = [fds[0].try_clone()?, fds[1].try_clone()?, fds[2].try_clone()?];
        let [stdin, stdout, stderr] = fds;
        let stdin = pipe::Sender::from_owned_fd(stdin)?;
        let stdout = std::io::Cursor::new(std::mem::take(&mut detached.stdout)).chain(pipe::Receiver::from_owned_fd(stdout)?);
        let stderr = pipe::Receiver::from_owned_fd(stderr)?;
        let tail = Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let mut drain = tokio::spawn(drain_stderr(stderr, opts.on_stderr.clone(), tail.clone()));
        let pid = detached.pid;
        // On a plain thread: a runtime waits for its blocking pool when it shuts
        // down, and this wait lasts as long as the CLI, across the next `exec`.
        let (exit_tx, exit_rx) = oneshot::channel();
        std::thread::Builder::new().name("claude-session-wait".into()).spawn(move || {
            use nix::sys::wait::{waitpid, WaitStatus};
            let code = match waitpid(nix::unistd::Pid::from_raw(pid), None) {
                Ok(WaitStatus::Exited(_, code)) => Some(code),
                _ => None,
            };
            let _ = exit_tx.send(code);
        })?;
        let exit = Box::pin(async move { exit_rx.await.ok().flatten() });
        let stderr_tail = Box::pin(async move {
            if tokio::time::timeout(STDERR_LINGER, &mut drain).await.is_err() {
                drain.abort();
            }
            Vec::from(std::mem::take(&mut *lock(&tail))).join("\n")
        });
        let transport = Transport {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            exit,
            stderr_tail,
            pgid: Some(pid),
            task: None,
            marker: None,
            fds: Some(kept),
        };
        Ok(Self::adopted(transport, detached, opts).await)
    }

    /// The part of [`Session::adopt`] both systems share: drives `transport`
    /// with the detached session's state.
    #[cfg(any(unix, windows))]
    async fn adopted(transport: Transport, detached: Detached, opts: SessionOptions) -> Self {
        let session = Self::start(transport, opts, None);
        *session.0.session_id.write().unwrap_or_else(std::sync::PoisonError::into_inner) = detached.session_id;
        session.0.next_request_id.store(detached.next_request_id, Ordering::Relaxed);
        if let Some(init) = detached.initialize_response {
            let _ = session.0.initialize_response.set(init);
        }
        if let Some(version) = detached.cli_version {
            let _ = session.0.cli_version.set(version);
        }
        *session.0.model.lock().await = match detached.model {
            Some(m) => ModelSelection::Known(m),
            None => ModelSelection::Unknown,
        };
        session.0.retire.store(detached.retire, Ordering::Release);
        session.0.prompts.restore(detached.prompts);
        if let (Some(grants), Some(kept)) = (&session.0.responder.dynamic_grants, detached.dynamic_grants) {
            *grants.write().unwrap_or_else(std::sync::PoisonError::into_inner) = kept;
        }
        lock(&session.0.fanout).code_mode_active = detached.code_mode_active;
        session
    }

    /// [`Session::adopt`] on Windows, over the handles [`Session::detach`]
    /// returned, inherited or duplicated into this process.
    #[cfg(windows)]
    pub async fn adopt(mut detached: Detached, handles: DetachedHandles, opts: SessionOptions) -> Result<Self> {
        use tokio::io::AsyncReadExt;
        let DetachedHandles { stdin, stdout, stderr, process, job } = handles;
        let kept = [stdin.try_clone()?, stdout.try_clone()?, stderr.try_clone()?, process.try_clone()?];
        let stdin = tokio::fs::File::from_std(std::fs::File::from(stdin));
        let stdout = std::io::Cursor::new(std::mem::take(&mut detached.stdout))
            .chain(crate::win_pipe::PipeReader::new(stdout));
        let stderr = tokio::fs::File::from_std(std::fs::File::from(stderr));
        let tail = Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let mut drain = tokio::spawn(drain_stderr(stderr, opts.on_stderr.clone(), tail.clone()));
        // On a plain thread, as on Unix: the wait lasts as long as the CLI.
        let (exit_tx, exit_rx) = oneshot::channel();
        std::thread::Builder::new().name("claude-session-wait".into()).spawn(move || {
            let _ = exit_tx.send(crate::win_handles::wait_exit(&process));
        })?;
        let exit = Box::pin(async move { exit_rx.await.ok().flatten() });
        let stderr_tail = Box::pin(async move {
            if tokio::time::timeout(STDERR_LINGER, &mut drain).await.is_err() {
                drain.abort();
            }
            Vec::from(std::mem::take(&mut *lock(&tail))).join("\n")
        });
        let transport = Transport {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            exit,
            stderr_tail,
            pgid: Some(detached.pid),
            task: None,
            job,
            handles: Some(kept),
        };
        Ok(Self::adopted(transport, detached, opts).await)
    }

    /// Spawn with `--resume <previous_id>`; the CLI reloads its own transcript.
    pub async fn reconnect(previous_id: &str, mut opts: SessionOptions, init: Initialize) -> Result<Self> {
        opts.resume = Some(previous_id.to_string());
        Self::spawn(opts, init).await
    }

    /// Send a raw JSON line to the subprocess stdin.
    pub async fn send<T: serde::Serialize>(&self, msg: &T) -> Result<()> {
        if *self.0.state.borrow() != SessionState::Running {
            return Err(self.dead_error().await);
        }
        let tx = self.0.stdin_tx.lock().await.clone().ok_or(SessionError::Closed)?;
        enqueue(&tx, &self.0.responder.stdin_budget, msg).await
    }

    /// Send a host → CLI control request and wait for its response payload.
    /// `body` must serialize to an object with a `subtype` field.
    pub async fn control<B: serde::Serialize>(&self, body: &B) -> Result<serde_json::Value> {
        let body = serde_json::to_value(body)?;
        if body["subtype"] == "mcp_set_servers" {
            let _update = self.0.mcp_update.lock().await;
            self.0.retire.store(true, Ordering::Release);
            if let Some(grants) = &self.0.responder.dynamic_grants {
                grants.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            }
            return self.request_with_timeout(&body, self.0.control_timeout).await;
        }
        if body["subtype"] == "set_model" {
            let mut selection = self.0.model.lock().await;
            return self.update_model(&mut selection, &body).await;
        }
        self.request_with_timeout(&body, self.0.control_timeout).await
    }

    /// Interrupt the running turn; its stream ends with an
    /// `AgentEvent::Error` of kind `TurnErrorKind::Execution`. Queued prompts
    /// still run.
    pub async fn interrupt(&self) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "interrupt" })).await.map(|_| ())
    }

    /// Answer a peer message the CLI holds (`AgentEvent::PeerMessageHold`
    /// with `state` `Held`): deliver it to the model or drop it. `always`
    /// also makes a standing rule. A held message stays until decided or
    /// until the CLI expires it; a hold already decided answers
    /// `DecisionOutcome::Gone`.
    ///
    /// A CLI older than the feature answers with an unknown-subtype error.
    /// Source: binary `decide_held_peer_message` schema, checked live on 2.1.347
    pub async fn decide_held_peer_message(
        &self,
        hold_id: &str,
        decision: crate::peer::HoldDecision,
        always: Option<crate::peer::AlwaysDeliver>,
    ) -> Result<crate::peer::DecisionReply> {
        let reply = self.control(&crate::peer::decide_request(hold_id, decision, always)).await?;
        Ok(crate::peer::DecisionReply::from_response(&reply))
    }

    /// Set how the CLI treats messages from other sessions: whether it tells
    /// the host about held ones, and standing "always deliver" rules. Returns
    /// the rules in force (`{"session":…,"account":bool}`). A CLI older than
    /// the feature answers with an unknown-subtype error.
    /// Source: binary `set_peer_delivery` schema, checked live on 2.1.347
    pub async fn set_peer_delivery(&self, settings: &crate::peer::PeerDelivery) -> Result<serde_json::Value> {
        let reply = self.control(&settings.request()).await?;
        Ok(reply.get("always_deliver").cloned().unwrap_or(serde_json::Value::Null))
    }

    /// Interrupt the running turn and cancel every queued prompt.
    /// Source: binary interrupt schema (`cancel_queued`)
    pub async fn interrupt_all(&self) -> Result<()> {
        // In its own task: the count fix-up must run even if the caller
        // drops this future after the CLI cancelled the prompts.
        let session = self.clone();
        detached(async move {
            let reply = session.control(&serde_json::json!({ "subtype": "interrupt", "cancel_queued": true })).await?;
            // Cancelled prompts get no `result`.
            let cancelled = reply.get("cancelled").and_then(|c| c.as_array()).into_iter().flatten();
            for uuid in cancelled.filter_map(serde_json::Value::as_str) {
                session.0.prompts.remove(uuid);
            }
            Ok(())
        })
        .await
    }

    /// Switch model for the following turns. `None` clears the override, so
    /// the CLI falls back to its default model (not to `SessionOptions::model`).
    /// Source: binary `set_model` schema
    pub async fn set_model(&self, model: Option<&str>) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "set_model", "model": model })).await.map(|_| ())
    }

    /// Switch model and replace the custom system prompt. The new prompt is
    /// sent from the next compaction on (from the next turn with
    /// `Initialize::system_prompt_snapshot: Some(false)`).
    /// Source: binary `set_model` schema (`system_prompt`)
    pub async fn set_model_and_system_prompt(&self, model: &str, system_prompt: &str) -> Result<()> {
        self.control(&serde_json::json!({
            "subtype": "set_model", "model": model, "system_prompt": system_prompt,
        }))
        .await
        .map(|_| ())
    }

    /// Replace the system prompt while retaining the model override selected at
    /// launch or via `set_model`. The same snapshot rules as
    /// [`Self::set_model_and_system_prompt`] apply. After an ambiguous model
    /// change, call that method to re-establish the selection explicitly.
    pub async fn set_system_prompt(&self, system_prompt: &str) -> Result<()> {
        let mut selection = self.0.model.lock().await;
        let ModelSelection::Known(model) = &*selection else {
            return Err(SessionError::ControlError {
                subtype: "set_model".into(),
                error: "model selection unknown, use set_model_and_system_prompt".into(),
                code: None,
            });
        };
        let request = serde_json::json!({
            "subtype": "set_model", "model": model, "system_prompt": system_prompt,
        });
        self.update_model(&mut selection, &request).await.map(|_| ())
    }

    async fn update_model(
        &self, selection: &mut ModelSelection, request: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        if request.get("system_prompt").is_some() {
            self.0.retire.store(true, Ordering::Release);
        }
        let previous = std::mem::replace(selection, ModelSelection::Unknown);
        let reply = self.request_with_timeout(request, self.0.control_timeout).await;
        match &reply {
            Ok(_) => *selection = ModelSelection::Known(request["model"].as_str().map(str::to_owned)),
            Err(SessionError::ControlError { .. }) => *selection = previous,
            Err(_) => {}
        }
        reply
    }

    /// Thinking-token budget for the following turns (older models);
    /// `None` restores the session's setting.
    /// Source: binary `set_max_thinking_tokens` schema
    pub async fn set_max_thinking_tokens(&self, tokens: Option<u32>, display: Option<ThinkingDisplay>) -> Result<()> {
        let mut body = serde_json::json!({ "subtype": "set_max_thinking_tokens", "max_thinking_tokens": tokens });
        if let Some(d) = display {
            body["thinking_display"] = d.as_str().into();
        }
        self.control(&body).await.map(|_| ())
    }

    /// Switch effort level for the following turns; `None` clears the
    /// override, so the CLI falls back to its default level (not to
    /// `SessionOptions::effort`).
    /// Source: binary `apply_flag_settings` handler (`effortLevel`)
    pub async fn set_effort(&self, effort: Option<Effort>) -> Result<()> {
        let settings = serde_json::json!({ "effortLevel": effort });
        self.control(&serde_json::json!({ "subtype": "apply_flag_settings", "settings": settings }))
            .await
            .map(|_| ())
    }

    /// Source: binary `set_permission_mode` schema
    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "set_permission_mode", "mode": mode })).await.map(|_| ())
    }

    /// Stop a background task by its `task_id` (see `AgentEvent::BackgroundTasks`).
    /// Source: binary `stop_task` schema
    pub async fn stop_task(&self, task_id: &str) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "stop_task", "task_id": task_id })).await.map(|_| ())
    }

    /// Context-window usage of the session, as reported by the CLI.
    /// `exact: true` counts each category with the token-count API; `false`
    /// estimates from the last response's usage, without those calls.
    /// Source: binary `get_context_usage` schema
    pub async fn context_usage(&self, exact: bool) -> Result<serde_json::Value> {
        let detail = if exact { "full" } else { "summary" };
        self.control(&serde_json::json!({ "subtype": "get_context_usage", "detail": detail })).await
    }

    /// Withdraw a prompt: drop it from the queue if it has not started,
    /// else interrupt its turn. Another prompt's turn is never interrupted.
    /// Source: binary `cancel_async_message` and interrupt
    /// (`for_user_message_uuids`) schemas
    pub async fn cancel_prompt(&self, uuid: &str) -> Result<()> {
        // In its own task, as in `interrupt_all`.
        let session = self.clone();
        let message_uuid = uuid.to_owned();
        let dropped = detached(async move {
            let reply = session
                .control(&serde_json::json!({ "subtype": "cancel_async_message", "message_uuid": &message_uuid }))
                .await?;
            let dropped = reply.get("cancelled").and_then(serde_json::Value::as_bool) == Some(true);
            if dropped {
                // No `result` will come for it.
                session.0.prompts.remove(&message_uuid);
            }
            Ok(dropped)
        })
        .await?;
        if dropped {
            return Ok(());
        }
        self.control(&serde_json::json!({ "subtype": "interrupt", "for_user_message_uuids": [uuid] }))
            .await
            .map(|_| ())
    }

    /// Ask a question beside the conversation, answered by a model call that
    /// sees the conversation so far but runs no tools; a running turn carries
    /// on. Waits up to Claude Code's own side-question deadline (11 minutes),
    /// not `SessionOptions::control_timeout`. A refusal is a
    /// `SessionError::ControlError` whose `code` is `side_question_busy` (as
    /// many side calls run as the session allows) or `side_question_cancelled`.
    /// Needs `side_question_hooks_v1`. Source: binary `side_question` handler
    pub async fn side_question(&self, question: &SideQuestion) -> Result<SideAnswer> {
        let body = serde_json::to_value(question)?;
        let answer = self.request_with_timeout(&body, SIDE_QUESTION_TIMEOUT).await?;
        Ok(serde_json::from_value(answer)?)
    }

    /// Set the session's display title. Source: binary `rename_session` schema
    pub async fn rename_session(&self, title: &str) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "rename_session", "title": title })).await.map(|_| ())
    }

    /// Restore files Claude changed to their state at `user_message_id`
    /// (the `uuid` of a prompt). `dry_run` reports without changing files.
    /// Source: binary `rewind_files` schema
    pub async fn rewind_files(&self, user_message_id: &str, dry_run: bool) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({
            "subtype": "rewind_files", "user_message_id": user_message_id, "dry_run": dry_run,
        }))
        .await
    }

    /// Connection status of every MCP server. Source: binary `mcp_status` schema
    pub async fn mcp_status(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "mcp_status" })).await
    }

    /// Enable or disable an MCP server. Source: binary `mcp_toggle` schema
    pub async fn mcp_toggle(&self, server: &str, enabled: bool) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "mcp_toggle", "serverName": server, "enabled": enabled }))
            .await
            .map(|_| ())
    }

    /// Reconnect a failed or disconnected MCP server. Source: binary `mcp_reconnect` schema
    pub async fn mcp_reconnect(&self, server: &str) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "mcp_reconnect", "serverName": server })).await.map(|_| ())
    }

    /// Replace the MCP servers added at runtime: in-process `sdk` servers
    /// plus `external` configs (stdio/http/sse, keyed by name). Servers from
    /// `SessionOptions` and settings stay. Their tools are not pre-allowed:
    /// they go through the permission mode and `can_use_tool`.
    /// Source: binary `mcp_set_servers` schema
    pub async fn set_mcp_servers(
        &self,
        sdk: Vec<SdkMcpServer>,
        external: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.set_mcp_servers_with_permissions(sdk, external, vec![]).await
    }

    /// Replace runtime servers and their approved, fully qualified tool names.
    /// Enable `SessionOptions::dynamic_mcp_permissions` at startup for nonempty grants.
    /// No wildcards. The CLI still enforces its policies and explicit user prompts.
    /// Calling `set_mcp_servers` again clears these grants.
    pub async fn set_mcp_servers_with_permissions(
        &self,
        sdk: Vec<SdkMcpServer>,
        external: serde_json::Map<String, serde_json::Value>,
        allowed: Vec<String>,
    ) -> Result<serde_json::Value> {
        let responder = &self.0.responder;
        let servers = server_map(&sdk, Some(&external));
        let invalid = |error: &str| SessionError::ControlError {
            subtype: "mcp_set_servers".into(), error: error.into(), code: None,
        };
        if servers.as_object().map_or(0, |m| m.len()) != sdk.len() + external.len()
            || responder.mcp_servers.iter().any(|s| servers.get(&s.name).is_some())
        {
            return Err(invalid("duplicate MCP server name"));
        }
        if !allowed.is_empty() && responder.dynamic_grants.is_none() {
            return Err(invalid("enable dynamic_mcp_permissions when spawning the session"));
        }
        let sdk_tools: Vec<_> = sdk.iter().flat_map(SdkMcpServer::qualified_tool_names).collect();
        for name in &allowed {
            let external_tool = external.keys().any(|server| {
                name.strip_prefix(&format!("mcp__{server}__")).is_some_and(|tool| !tool.is_empty())
            });
            if name.contains('*') || !(external_tool || sdk_tools.contains(name)) {
                return Err(invalid("expected an exact tool name on a runtime server"));
            }
        }
        let _update = self.0.mcp_update.lock().await;
        // After an update with an unknown outcome, the servers of both sides
        // keep answering. A CLI that leaves update after update unanswered
        // would make that set grow without end.
        if responder.uncertain_mcp_updates.load(Ordering::Acquire) >= MAX_UNCERTAIN_MCP_UPDATES {
            return Err(invalid("runtime MCP servers are in an unknown state after repeated timeouts; start a new session"));
        }
        let set_grants = |new| {
            responder.dynamic_grants.as_ref().map(|lock| {
                std::mem::replace(&mut *lock.write().unwrap_or_else(std::sync::PoisonError::into_inner), new)
            }).unwrap_or_default()
        };
        // Revoke before switching, even if a request times out or gets cancelled.
        let previous_grants = set_grants(vec![]);
        let dynamic = &self.0.responder.dynamic_mcp_servers;
        let write = || dynamic.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (previous, next) = {
            let mut current = write();
            // A server the CLI keeps keeps its running calls cancellable.
            let next: Vec<SdkMcpServer> = sdk
                .iter()
                .map(|s| match current.iter().find(|c| c.name == s.name) {
                    Some(running) => s.taking_over(running),
                    None => s.for_session(),
                })
                .collect();
            // Both answer while the CLI switches: it may reach the new
            // servers before it replies, and keeps the old ones if it refuses.
            let mut both = next.clone();
            both.extend(current.iter().filter(|c| !next.iter().any(|n| n.name == c.name)).cloned());
            (std::mem::replace(&mut *current, both), next)
        };
        let body = serde_json::json!({ "subtype": "mcp_set_servers", "servers": servers });
        self.0.retire.store(true, Ordering::Release);
        let reply = self.request_with_timeout(&body, self.0.control_timeout).await;
        match &reply {
            Ok(response) => {
                responder.uncertain_mcp_updates.store(0, Ordering::Release);
                *write() = next;
                if response.get("errors").is_none_or(|e| e.is_null() || e.as_object().is_some_and(|o| o.is_empty())) {
                    set_grants(allowed);
                }
            }
            Err(SessionError::ControlError { .. }) => {
                *write() = previous;
                set_grants(previous_grants);
            }
            // Unknown whether the CLI switched: both keep answering.
            Err(_) => {
                responder.uncertain_mcp_updates.fetch_add(1, Ordering::AcqRel);
            }
        }
        reply
    }

    /// Models the session can switch to. Source: binary `list_models` schema
    pub async fn list_models(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "list_models" })).await
    }

    /// CLI acknowledgement of startup settings. Absent on older CLIs and
    /// when no settings were sent in the handshake.
    #[must_use]
    pub fn settings_applied(&self) -> Option<bool> {
        self.initialize_response()?.get("settings_applied")?.as_bool()
    }

    /// Effective merged settings plus each source's raw settings.
    /// Source: binary `get_settings` schema
    pub async fn get_settings(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "get_settings" })).await
    }

    /// Write settings through the CLI's own writer. `local` = the project's
    /// local settings (allowlist: `outputStyle`); otherwise the user's
    /// settings (`effortLevel` only). Source: binary `update_settings` schema
    pub async fn update_settings(&self, local: bool, settings: serde_json::Value) -> Result<serde_json::Value> {
        let source = if local { SettingsSource::LocalSettings } else { SettingsSource::UserSettings };
        self.update_settings_for(source, settings).await
    }

    /// Write to the selected source using the CLI's own validation and writer.
    pub async fn update_settings_for(
        &self, source: SettingsSource, settings: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "update_settings", "source": source, "settings": settings }))
            .await
    }

    /// Session cost and usage, plus plan rate-limit use when available.
    /// `skip_behaviors` skips the scan of local transcripts (its section is
    /// then null) — enough for a rate-limit meter. Experimental in the CLI.
    /// Source: binary `get_usage` schema
    pub async fn get_usage(&self, skip_behaviors: bool) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "get_usage", "skip_behaviors": skip_behaviors })).await
    }

    /// Re-read skills from disk. Source: binary `reload_skills` schema
    pub async fn reload_skills(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "reload_skills" })).await
    }

    /// Re-read plugins from disk. Source: binary `reload_plugins` schema
    pub async fn reload_plugins(&self, opts: ReloadPlugins) -> Result<serde_json::Value> {
        let mut body = serde_json::json!({
            "subtype": "reload_plugins",
            "hold_on_cache_impact": opts.hold_on_cache_impact,
            "refuse_if_busy": opts.refuse_if_busy,
        });
        if !opts.add_plugins.is_empty() {
            body["add_plugins"] = serde_json::json!(opts.add_plugins);
        }
        self.control(&body).await
    }

    /// The last output (≤ 8 KiB) of a background shell or Monitor task.
    /// Source: binary `get_task_output` schema
    pub async fn task_output(&self, task_id: &str) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "get_task_output", "task_id": task_id })).await
    }

    /// Add a working-directory root (a subdirectory of `cwd` or of an
    /// `add_dirs` entry) and reload CLAUDE.md, skills and plugins for it.
    /// Source: binary `register_repo_root` schema
    pub async fn register_repo_root(&self, directory: &str) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({
            "subtype": "register_repo_root", "directory": directory,
            "reload_claude_md": true, "reload_plugins": true, "reload_skills": true,
        }))
        .await
    }

    /// Call `mcp__server__tool` directly without a model turn. In-process
    /// tools return their MCP result unchanged. For those tools,
    /// `check_permissions` requires approval by the host's `can_use_tool`
    /// callback because CLI hooks cannot apply to a direct Rust call.
    pub async fn mcp_call(&self, tool: &str, arguments: serde_json::Value, opts: McpCall) -> Result<serde_json::Value> {
        if let Some((server, name)) = self.0.responder.sdk_tool(tool) {
            let params = serde_json::json!({ "name": name, "arguments": arguments });
            return self.local_mcp(server, "tools/call", params, opts).await;
        }
        let mut body = serde_json::json!({ "subtype": "mcp_call", "tool": tool, "arguments": arguments });
        if let Some(t) = opts.timeout {
            body["timeout_ms"] = serde_json::json!(u64::try_from(t.as_millis()).unwrap_or(u64::MAX));
        }
        if opts.result_not_for_model {
            body["result_not_for_model"] = true.into();
        }
        if opts.soft_error_result {
            body["soft_error_result"] = true.into();
        }
        if opts.check_permissions {
            body["check_permissions"] = true.into();
        }
        self.control(&body).await
    }

    async fn local_mcp(
        &self, server: SdkMcpServer, method: &str, mut params: serde_json::Value, opts: McpCall,
    ) -> Result<serde_json::Value> {
        let fail = |error: &str| SessionError::ControlError { subtype: method.into(), error: error.into(), code: None };
        let timeout = opts.timeout.or(server.timeout).unwrap_or(self.0.control_timeout);
        let mut state = self.watch_state();
        let run = async {
            if opts.check_permissions {
                let handler = self.0.responder.can_use_tool.as_ref().ok_or_else(|| fail("no host permission handler"))?;
                let name = params["name"].as_str().unwrap_or_default();
                let request = serde_json::from_value(serde_json::json!({
                    "tool_name": format!("mcp__{}__{name}", server.name),
                    "input": params["arguments"], "mcp_server": { "name": server.name, "source": "sdk" }
                }))?;
                match (handler.0)(request).await {
                    ToolDecision::Allow { updated_input: Some(input), .. } => params["arguments"] = input,
                    ToolDecision::Allow { .. } => {}
                    ToolDecision::Deny { message, .. } => return Err(fail(&message)),
                }
            }
            let rpc = serde_json::json!({
                "jsonrpc": "2.0", "id": uuid::Uuid::new_v4().to_string(), "method": method, "params": params,
            });
            let mut response = server.handle_in_session(&rpc, self.session_id(), None).await;
            if let Some(error) = response["error"]["message"].as_str() {
                return Err(fail(error));
            }
            let result = response["result"].take();
            if result["isError"] == true && !opts.soft_error_result {
                return Err(fail(result["content"][0]["text"].as_str().unwrap_or("MCP tool failed")));
            }
            Ok(result)
        };
        tokio::select! {
            biased;
            _ = state.wait_for(|s| *s != SessionState::Running) => Err(SessionError::Closed),
            reply = tokio::time::timeout(timeout, run) =>
                reply.map_err(|_| SessionError::ControlTimeout(method.into()))?,
        }
    }

    /// Read an in-process resource or a connected external server's `ui://` resource.
    /// Source: binary `mcp_read_resource` schema
    pub async fn mcp_read_resource(&self, server: &str, uri: &str) -> Result<serde_json::Value> {
        if let Some(server) = self.0.responder.sdk_server(server) {
            let params = serde_json::json!({ "uri": uri });
            return self.local_mcp(server, "resources/read", params, McpCall::default()).await;
        }
        self.control(&serde_json::json!({ "subtype": "mcp_read_resource", "serverName": server, "uri": uri }))
            .await
    }

    /// Read a file through the CLI, under the session's read permissions
    /// (`path` relative to `cwd`). `base64` for binary files such as images;
    /// otherwise lossy UTF-8. Source: binary `read_file` schema
    pub async fn read_file(&self, path: &str, max_bytes: Option<u64>, base64: bool) -> Result<serde_json::Value> {
        let mut body = serde_json::json!({
            "subtype": "read_file", "path": path,
            "encoding": if base64 { "base64" } else { "utf-8" },
        });
        if let Some(n) = max_bytes {
            body["max_bytes"] = n.into();
        }
        self.control(&body).await
    }

    /// @-mention file suggestions for a partial path, as the terminal shows.
    /// Source: binary `file_suggestions` schema
    pub async fn file_suggestions(&self, query: &str) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "file_suggestions", "query": query })).await
    }

    /// Every hook (settings, session, plugin) grouped by event and matcher.
    /// Source: binary `get_hooks_listing` schema
    pub async fn hooks_listing(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "get_hooks_listing" })).await
    }

    /// The live permission rules and workspace directories.
    /// Source: binary `list_permission_rules` schema
    pub async fn permission_rules(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "list_permission_rules" })).await
    }

    /// The formatted session cost summary (`/usage` text).
    /// Source: binary `get_session_cost` schema
    pub async fn session_cost(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "get_session_cost" })).await
    }

    /// Re-read output styles from disk. Source: binary `reload_output_styles` schema
    pub async fn reload_output_styles(&self) -> Result<serde_json::Value> {
        self.control(&serde_json::json!({ "subtype": "reload_output_styles" })).await
    }

    /// Tell the CLI the file at `path` was read at `mtime_ms`, so Edit works
    /// on it after the Read left the context. Source: binary `seed_read_state` schema
    pub async fn seed_read_state(&self, path: &str, mtime_ms: u64) -> Result<()> {
        self.control(&serde_json::json!({ "subtype": "seed_read_state", "path": path, "mtime": mtime_ms }))
            .await
            .map(|_| ())
    }

    /// A handle that does not keep the session alive; see `WeakSession`.
    #[must_use]
    pub fn downgrade(&self) -> WeakSession {
        WeakSession(Arc::downgrade(&self.0))
    }

    /// Current lifecycle state and subsequent changes. Observers can outlive the session.
    /// A slow receiver sees the latest state even if it missed Closing.
    pub fn watch_state(&self) -> watch::Receiver<SessionState> {
        self.0.state.subscribe()
    }

    /// Process id of the CLI (`None` for a replay).
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.0.pgid.and_then(|p| u32::try_from(p).ok())
    }

    /// Whether the latest system init frame advertised REPL or Eval.
    /// Returns `None` before the first such frame.
    #[must_use]
    pub fn code_mode_active(&self) -> Option<bool> {
        lock(&self.0.fanout).code_mode_active
    }

    /// The CLI's version, read when the session started.
    pub fn cli_version(&self) -> Option<&str> {
        self.0.cli_version.get().map(String::as_str)
    }

    /// Receive every frame the CLI emits from now on. Lossless: a slow
    /// receiver buffers instead of dropping frames, so memory grows until
    /// it catches up. Poll the receiver, or drop it once done.
    #[must_use = "frames buffer until the receiver is dropped"]
    pub fn subscribe(&self) -> EventRx {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut fanout = lock(&self.0.fanout);
        if !fanout.ended {
            // The reader drops closed subscribers only when a frame arrives;
            // an idle session must not collect them.
            fanout.subs.retain(|tx| !tx.is_closed());
            fanout.subs.push(tx);
        }
        rx
    }

    /// Buffer up to `capacity` frames, then disconnect this observer on overflow.
    /// Other subscribers and the CLI reader continue without waiting.
    /// Zero capacity is rounded up to one.
    #[must_use]
    pub fn subscribe_bounded(&self, capacity: usize) -> BoundedEvents {
        let (tx, rx) = mpsc::channel(capacity.clamp(1, tokio::sync::Semaphore::MAX_PERMITS));
        let overflow = Arc::new(AtomicBool::new(false));
        let mut fanout = lock(&self.0.fanout);
        if !fanout.ended {
            fanout.observers.retain(|(tx, _)| !tx.is_closed());
            fanout.observers.push((tx, overflow.clone()));
        }
        BoundedEvents { rx, overflow }
    }

    /// Current session id — known once the CLI emits its first `system`
    /// frame; changes after `/clear`.
    pub fn session_id(&self) -> Option<String> {
        self.0.session_id.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Payload of the initialize `control_response` (commands, models, account, …).
    #[must_use]
    pub fn initialize_response(&self) -> Option<&serde_json::Value> {
        self.0.initialize_response.get()
    }

    /// Whether the CLI listed `capability` (e.g. `quick_reply_v1`) in its
    /// answer to initialize. `false` before that answer.
    #[must_use]
    pub fn supports(&self, capability: &str) -> bool {
        self.initialize_response()
            .and_then(|r| r.get("capabilities"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some(capability)))
    }

    /// Whether the CLI offers slash command `/<name>`; none does with
    /// `SessionOptions::disable_slash_commands`. A CLI that sent no command
    /// list counts as offering it.
    pub(crate) fn offers_command(&self, name: &str) -> bool {
        match self.initialize_response().and_then(|r| r.get("commands")).and_then(|c| c.as_array()) {
            Some(commands) => commands.iter().any(|c| c.get("name").and_then(|n| n.as_str()) == Some(name)),
            None => true,
        }
    }

    pub(crate) fn can_reuse(&self) -> bool {
        self.is_alive() && !self.0.retire.load(Ordering::Acquire)
    }

    /// The permission mode the session started in: `--permission-mode`,
    /// else the settings' `permissions.defaultMode`.
    pub(crate) fn launch_permission_mode(&self) -> Option<PermissionMode> {
        let mode = self.initialize_response()?.get("current_permission_mode")?.clone();
        serde_json::from_value(mode).ok()
    }

    /// Whether the session streams partial messages
    /// (`SessionOptions::include_partial`).
    #[must_use]
    pub fn include_partial(&self) -> bool {
        self.0.include_partial
    }

    /// Whether a prompt sent with `Agent` is still waiting for its `result`.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        !self.0.prompts.is_empty()
    }

    /// Send a prompt and count it as in flight until its turn ends. Counted
    /// before the write, so a fast `result` cannot arrive first.
    pub async fn send_prompt(&self, message: &crate::protocol::UserMessage) -> Result<()> {
        self.0.prompts.add(message);
        // Uncounts on error and when the caller drops this future before
        // the prompt is queued (a dropped channel send sends nothing).
        let mut counted = UnsentPrompt(Some((&self.0.prompts, &message.uuid)));
        self.send(message).await?;
        counted.0 = None;
        Ok(())
    }

    /// Append `message` to the conversation without starting a turn
    /// (`UserMessage::context_only`); the model sees it on the next prompt
    /// and a resumed session keeps it. Waits until the CLI has taken it in.
    /// Fails with `SessionError::Busy` while a turn runs, since the CLI
    /// would queue it behind that turn. The CLI ends it with an empty
    /// `result` (`num_turns: 0`), which an `Agent::watch` stream reports as
    /// `AgentEvent::Done`.
    pub async fn append(&self, message: crate::protocol::UserMessage) -> Result<()> {
        if self.is_busy() {
            return Err(SessionError::Busy);
        }
        let message = message.context_only();
        let mut frames = self.subscribe();
        self.send_prompt(&message).await?;
        while let Some(frame) = frames.recv().await {
            if let InboundMessage::Result(result) = &*frame
                && result.answers(&message.uuid)
            {
                return Ok(());
            }
        }
        Err(self.dead_error().await)
    }

    /// Append a tool call the host made itself, and its result, as if the
    /// model had made it: an assistant `tool_use` block, then a user
    /// `tool_result` block with the same id. The model sees the pair on the
    /// next prompt. Fails with `SessionError::Busy` while a turn runs.
    pub async fn append_tool_call(&self, call: &crate::protocol::ToolCall) -> Result<()> {
        if self.is_busy() {
            return Err(SessionError::Busy);
        }
        self.send(&call.request()).await?;
        self.append(call.result()).await
    }

    /// Whether the subprocess is still running.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        *self.0.state.borrow() == SessionState::Running
    }

    /// End the session: close stdin and give the CLI 5 s to exit, then
    /// SIGTERM, then SIGKILL its process group. Hooks and Bash tools still
    /// running (the CLI starts each in a process group of its own) end with
    /// it. On Unix a per-launch marker also identifies orphaned children
    /// when their inherited environment remains readable. On
    /// Windows the CLI and everything it started end with its job object.
    /// Completes even if this future is dropped; requests made after it fail
    /// with `SessionError::Closed`.
    /// Returns the CLI's exit code (`None` when it ended by a signal).
    pub async fn close(&self) -> Option<i32> {
        // In its own task, so the teardown completes even when the caller
        // drops this future: a hook or tool handler calling close() is
        // aborted with the other handlers once the CLI exits.
        let session = self.clone();
        tokio::spawn(async move { session.close_here().await }).await.unwrap_or(None)
    }

    async fn close_here(&self) -> Option<i32> {
        self.0.closed.store(true, Ordering::Release);
        mark_closing(&self.0.state);
        #[cfg(unix)]
        let pgid = self.0.pgid;
        // Before stdin closes: once the CLI exits, its tools lose the parent
        // link that finds them. Not for a CLI already reaped: its pid may
        // belong to another process by now.
        #[cfg(unix)]
        let mut groups = if matches!(*self.0.state.borrow(), SessionState::Exited { .. }) {
            vec![]
        } else {
            blocking(move || tool_groups(pgid)).await
        };
        // A kept copy of the stdin pipe would keep the CLI from seeing EOF.
        #[cfg(unix)]
        lock(&self.0.fds).take();
        #[cfg(windows)]
        lock(&self.0.handles).take();
        self.0.stdin_tx.lock().await.take();
        let mut exit = self.wait_exit(CLOSE_GRACE).await;
        #[cfg(unix)]
        for signal in [nix::sys::signal::Signal::SIGTERM, nix::sys::signal::Signal::SIGKILL] {
            if exit.is_some() {
                break;
            }
            for group in blocking(move || tool_groups(pgid)).await {
                if !groups.contains(&group) {
                    groups.push(group);
                }
            }
            self.signal_group(signal);
            exit = self.wait_exit(CLOSE_GRACE).await;
        }
        // The CLI's own group holds the children it left running (MCP
        // servers, background tasks).
        #[cfg(unix)]
        {
            groups.extend(pgid);
            let marker = lock(&self.0.marker).take();
            blocking(move || end_groups(&groups, marker.as_ref())).await;
        }
        // The job holds the CLI, if still running, and what it left running.
        #[cfg(windows)]
        {
            let job = lock(&self.0.job).take();
            if job.is_none() && exit.is_none() {
                let pid = self.0.pgid;
                blocking(move || kill_tree(pid)).await;
                if let Some(task) = &self.0.task {
                    task.abort();
                }
            }
            drop(job);
            if exit.is_none() {
                exit = self.wait_exit(CLOSE_GRACE).await;
            }
        }
        self.0.group_ended.store(true, Ordering::Release);
        // Let the reader finish the last lines (and the recording).
        let mut done = self.0.reader_done.clone();
        let _ = tokio::time::timeout(CLOSE_GRACE, done.wait_for(|d| *d)).await;
        exit.and_then(|e| e.code)
    }

    async fn wait_exit(&self, timeout: Duration) -> Option<ExitInfo> {
        let mut rx = self.0.exit.clone();
        let waited = tokio::time::timeout(timeout, async {
            rx.wait_for(Option::is_some).await.ok().and_then(|info| info.clone())
        })
        .await;
        waited.ok().flatten()
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) {
        if let Some(pgid) = self.0.pgid {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), signal);
        } else if let Some(task) = &self.0.task {
            task.abort();
        }
    }

    // ── internals ────────────────────────────────────────────────────────────

    async fn request_with_timeout(
        &self,
        body: &serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let n = self.0.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("req_{n}_{}", std::process::id());
        let subtype = body
            .get("subtype")
            .and_then(|s| s.as_str())
            .unwrap_or("?")
            .to_string();

        let envelope = OutboundControlRequest { kind: "control_request", request_id: &request_id, request: body };
        self.exchange(&request_id, subtype, timeout, &envelope).await
    }

    /// Move the running CLI to another account's OAuth token in place: no restart, the conversation
    /// and its process stay. Returns once the CLI acknowledges the update; on an error, assume the old
    /// token is still in use and restart the session to change accounts.
    // A top-level stream-json frame with a regular control_response acknowledgement.
    #[cfg(feature = "multi-account")]
    pub async fn switch_account(&self, token: &str) -> Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        let frame = serde_json::json!({
            "type": "update_environment_variables", "request_id": id,
            "variables": { "CLAUDE_CODE_OAUTH_TOKEN": token }
        });
        self.exchange(&id, "update_environment_variables".into(), self.0.control_timeout, &frame).await.map(|_| ())
    }

    async fn exchange<T: serde::Serialize>(
        &self, request_id: &str, subtype: String, timeout: Duration, envelope: &T,
    ) -> Result<serde_json::Value> {
        // Register before writing so a fast response cannot arrive unmatched.
        let (tx, rx) = oneshot::channel();
        self.0.pending.insert(request_id.to_owned(), tx);
        // Unregisters on every exit, including the caller dropping this future.
        let _registered = PendingGuard { pending: &self.0.pending, request_id };
        // The reader marks `ended` before it drops all waiters; a request
        // registered after that would never be answered.
        if lock(&self.0.fanout).ended {
            return Err(self.dead_error().await);
        }
        // The write counts against the timeout too: a hung CLI stops
        // reading stdin, and the pipe fills.
        let exchange = async {
            self.send(&envelope).await?;
            Ok::<_, SessionError>(rx.await)
        };
        let reply = match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(Ok(reply))) => reply,
            Ok(Err(e)) => return Err(e),
            // Sender dropped: the reader ended because the process exited.
            Ok(Ok(Err(_))) => return Err(self.dead_error().await),
            Err(_) => return Err(SessionError::ControlTimeout(subtype)),
        };
        match reply.subtype.as_str() {
            "success" => Ok(reply.response.unwrap_or(serde_json::Value::Null)),
            _ => Err(SessionError::ControlError {
                subtype,
                error: reply.error.unwrap_or_else(|| "unknown error".into()),
                code: reply.error_code,
            }),
        }
    }

    /// Error describing why the process is gone, with its stderr tail.
    async fn dead_error(&self) -> SessionError {
        if self.0.closed.load(Ordering::Acquire) {
            return SessionError::Closed;
        }
        // The watchdog records the exit right after stdout/stderr close.
        match self.wait_exit(Duration::from_secs(1)).await {
            Some(ExitInfo { code, stderr }) => SessionError::ProcessExited { code, stderr },
            None => SessionError::Closed,
        }
    }
}

/// A frame queued for the CLI's stdin, with its share of the byte budget.
struct Outbound {
    bytes: Vec<u8>,
    _budget: tokio::sync::OwnedSemaphorePermit,
}

/// Bytes that may wait in a session's stdin queue. The queue also holds at
/// most 256 frames, but frames differ in size by orders of magnitude.
const STDIN_QUEUE_BYTES: usize = 64 << 20;

/// Counts the bytes of a serialization without keeping them.
struct ByteCount(usize);
impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Queue `msg` for stdin. The frame is measured first and serialized only
/// once the queue has room for it, both in bytes and in frames: senders
/// waiting on a stalled CLI hold no copy of their frame. A frame larger
/// than the whole budget waits for an empty queue.
async fn enqueue<T: serde::Serialize>(
    tx: &mpsc::Sender<Outbound>, budget: &Arc<tokio::sync::Semaphore>, msg: &T,
) -> Result<()> {
    let mut size = ByteCount(0);
    serde_json::to_writer(&mut size, msg)?;
    let share = u32::try_from(size.0.min(STDIN_QUEUE_BYTES)).unwrap_or(u32::MAX);
    let _budget = budget.clone().acquire_many_owned(share).await.map_err(|_| SessionError::Closed)?;
    let slot = tx.reserve().await.map_err(|_| SessionError::Closed)?;
    let mut bytes = Vec::with_capacity(size.0);
    serde_json::to_writer(&mut bytes, msg)?;
    slot.send(Outbound { bytes, _budget });
    Ok(())
}

/// Removes a control request's `pending` entry when dropped.
struct PendingGuard<'a> {
    pending: &'a Pending,
    request_id: &'a str,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.pending.remove(self.request_id);
    }
}

impl Drop for SessionInner {
    /// Dropping the last handle ends the CLI and what it started, as
    /// `close()` does: SIGTERM now to the CLI's group and its tools'
    /// groups, then from a cleanup thread SIGKILL to whatever is left after
    /// the grace periods. The thread needs no Tokio runtime. The CLI's group
    /// is signalled even when the CLI already died, for the children it left
    /// (MCP servers). Reading the process table blocks this thread: the CLI
    /// must not get SIGTERM before its tools are found, and
    /// a host exiting right after the drop would end a thread doing it.
    /// Windows: the job (a field) ends what is in it when dropped.
    fn drop(&mut self) {
        mark_closing(&self.state);
        #[cfg(unix)]
        if let Some(pgid) = self.pgid
            && !self.group_ended.load(Ordering::Acquire)
        {
            use nix::sys::signal::{killpg, Signal};
            let group = nix::unistd::Pid::from_raw(pgid);
            let running = !matches!(*self.state.borrow(), SessionState::Exited { .. });
            // Read before signalling: a dead CLI's tools lose their parent
            // link. One table serves the tools and the orphans.
            let marker = lock(&self.marker).take();
            let table = crate::process_tree::snapshot();
            let host = nix::unistd::getpgrp().as_raw();
            let mut groups =
                if running { crate::process_tree::descendant_groups(&table, pgid, host) } else { vec![] };
            groups.push(pgid);
            for &g in &groups {
                let _ = killpg(nix::unistd::Pid::from_raw(g), Signal::SIGTERM);
            }
            if let Some(marker) = &marker {
                marker.signal_orphans_in(&table, Signal::SIGTERM);
            }
            let exit = self.exit.clone();
            let cleanup = move || {
                if running {
                    let deadline = std::time::Instant::now() + CLOSE_GRACE;
                    while exit.borrow().is_none()
                        && killpg(group, None).is_ok()
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                end_groups(&groups, marker.as_ref());
            };
            if let Err(e) = std::thread::Builder::new().name("claude-session-cleanup".into()).spawn(cleanup) {
                tracing::warn!(error = %e, "could not start the session cleanup thread");
            }
        }
        // Windows: dropping the job (a field) ends what is in it.
        #[cfg(windows)]
        if lock(&self.job).is_none()
            && !self.group_ended.load(Ordering::Acquire)
            && !matches!(*self.state.borrow(), SessionState::Exited { .. })
        {
            let pid = self.pgid;
            if let Err(e) = std::thread::Builder::new().name("claude-session-cleanup".into()).spawn(move || kill_tree(pid)) {
                tracing::warn!(error = %e, "could not start the session cleanup thread");
            }
        }
    }
}

/// Removes a prompt from the in-flight set when dropped while still holding it.
struct UnsentPrompt<'a>(Option<(&'a PromptsInFlight, &'a str)>);

impl Drop for UnsentPrompt<'_> {
    fn drop(&mut self) {
        if let Some((prompts, uuid)) = self.0 {
            prompts.remove(uuid);
        }
    }
}

/// Prompts sent with `Agent` whose turn has not ended, oldest first.
#[derive(Default)]
struct PromptsInFlight(std::sync::Mutex<Vec<PendingPrompt>>);

struct PendingPrompt {
    uuid: String,
    timestamp: Option<String>,
}

impl PromptsInFlight {
    fn add(&self, message: &crate::protocol::UserMessage) {
        lock(&self.0).push(PendingPrompt { uuid: message.uuid.clone(), timestamp: message.timestamp.clone() });
    }

    fn timestamp(&self, uuid: &str) -> Option<String> {
        lock(&self.0).iter().find(|p| p.uuid.eq_ignore_ascii_case(uuid))?.timestamp.clone()
    }

    fn contains(&self, uuid: &str) -> bool {
        lock(&self.0).iter().any(|p| p.uuid.eq_ignore_ascii_case(uuid))
    }

    fn remove(&self, uuid: &str) {
        lock(&self.0).retain(|p| !p.uuid.eq_ignore_ascii_case(uuid));
    }

    /// Uuid and timestamp of each prompt in flight, oldest first.
    fn snapshot(&self) -> Vec<(String, Option<String>)> {
        lock(&self.0).iter().map(|p| (p.uuid.clone(), p.timestamp.clone())).collect()
    }

    fn restore(&self, prompts: Vec<(String, Option<String>)>) {
        *lock(&self.0) = prompts.into_iter().map(|(uuid, timestamp)| PendingPrompt { uuid, timestamp }).collect();
    }

    /// A turn ended with `result`. It names the prompts it answered (several
    /// when the CLI merged them into one turn); one that names none and was
    /// not started by the CLI itself answered the oldest.
    fn end_turn(&self, result: &ResultMessage) {
        let mut prompts = lock(&self.0);
        if !result.user_message_uuids.is_empty() {
            prompts.retain(|p| !result.answers(&p.uuid));
        } else if result.origin.is_none() && !prompts.is_empty() {
            prompts.remove(0);
        }
    }

    fn clear(&self) {
        lock(&self.0).clear();
    }

    fn is_empty(&self) -> bool {
        lock(&self.0).is_empty()
    }
}

/// Run `work` in its own task, so it completes even when the caller drops
/// the returned future.
async fn detached<T: Send + 'static>(work: impl Future<Output = Result<T>> + Send + 'static) -> Result<T> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|e| Err(SessionError::Io(std::io::Error::other(format!("control task failed: {e}")))))
}

/// Run blocking `work` off the async threads.
async fn blocking<T: Default + Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.unwrap_or_default()
}

/// Process groups of the hooks and tools the CLI `pgid` leads is running.
/// Blocking: reads the process table.
#[cfg(unix)]
fn tool_groups(pgid: Option<i32>) -> Vec<i32> {
    let Some(root) = pgid else { return vec![] };
    let host = nix::unistd::getpgrp().as_raw();
    crate::process_tree::descendant_groups(&crate::process_tree::snapshot(), root, host)
}

/// SIGTERM every group, then SIGKILL the ones still there after
/// `GROUP_GRACE`. Blocking. A group id is not reused while any process
/// is in the group, so signalling a remembered id reaches either that
/// group or, once it is empty, nobody (barring a pid wrap-around to that
/// exact id within the grace period).
#[cfg(unix)]
fn end_groups(groups: &[i32], marker: Option<&crate::process_tree::SessionMarker>) {
    use nix::sys::signal::{killpg, Signal};
    let pid = nix::unistd::Pid::from_raw;
    for &group in groups {
        let _ = killpg(pid(group), Signal::SIGTERM);
    }
    let still_there = |groups: &[i32]| -> Vec<i32> {
        groups.iter().copied().filter(|&g| killpg(pid(g), None).is_ok()).collect()
    };
    let mut orphan = marker.is_some_and(|m| m.signal_orphans(Signal::SIGTERM));
    let deadline = std::time::Instant::now() + GROUP_GRACE;
    let mut left = still_there(groups);
    let mut polls = 0u32;
    while (orphan || !left.is_empty()) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        left = still_there(&left);
        polls += 1;
        // Finding orphans reads the whole process table: less often than
        // the (cheap) group checks.
        if orphan && polls.is_multiple_of(5) {
            orphan = marker.is_some_and(|m| m.signal_orphans(Signal::SIGTERM));
        }
    }
    for group in left {
        let _ = killpg(pid(group), Signal::SIGKILL);
    }
    if let Some(marker) = marker {
        marker.signal_orphans(Signal::SIGKILL);
    }
}

/// Feed every stderr line to `on_stderr` and keep the last ones in `tail`.
/// A panicking callback is logged, not fatal: the drain must keep running.
async fn drain_stderr(
    stderr: impl AsyncRead + Unpin,
    on_stderr: Option<OnStderr>,
    tail: Arc<std::sync::Mutex<VecDeque<String>>>,
) {
    let mut lines = LossyLines::new(stderr, Some(STDERR_LINE_BYTES), true);
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(cb) = &on_stderr
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (cb.0)(&line))).is_err()
        {
            tracing::warn!("on_stderr callback panicked");
        }
        let mut line = line;
        if line.len() > STDERR_TAIL_LINE_BYTES {
            let mut end = STDERR_TAIL_LINE_BYTES;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push('…');
            line.shrink_to_fit();
        }
        let mut tail = lock(&tail);
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }
}

/// A job holding `process` that ends what is in it when dropped; `None`
/// if Windows refuses (the CLI then ends with `kill_tree`).
#[cfg(windows)]
fn job_for(process: std::os::windows::io::RawHandle) -> Option<std::os::windows::io::OwnedHandle> {
    let mut limits = win32job::ExtendedLimitInfo::new();
    limits.limit_kill_on_job_close();
    let job = win32job::Job::create_with_limit_info(&limits)
        .inspect_err(|e| tracing::warn!(error = %e, "could not create a job for the CLI"))
        .ok()?;
    job.assign_process(process as isize)
        .inspect_err(|e| tracing::warn!(error = %e, "could not put the CLI in a job"))
        .ok()?;
    Some(crate::win_handles::own_job(job))
}

/// End the CLI and every process it started that is still its descendant
/// (Windows has no process groups). Blocking.
#[cfg(not(unix))]
fn kill_tree(pid: Option<i32>) {
    if let Some(pid) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Every CLI flag `opts` asks for, besides the fixed stream-json ones.
fn cli_args(opts: &SessionOptions) -> Vec<String> {
    let mut args: Vec<String> = vec![];
    let mut flag = |name: &str, value: Option<String>| {
        if let Some(v) = value {
            args.push(name.into());
            args.push(v);
        }
    };
    flag("--model", opts.model.clone());
    flag("--effort", opts.effort.map(|e| e.as_str().into()));
    flag("--permission-mode", opts.permission_mode.map(|m| m.as_str().into()));
    flag("--fallback-model", opts.fallback_model.clone());
    flag("--thinking", opts.thinking.map(|t| t.as_str().into()));
    flag("--thinking-display", opts.thinking_display.map(|d| d.as_str().into()));
    flag("--max-thinking-tokens", opts.max_thinking_tokens.map(|n| n.to_string()));
    flag("--max-turns", opts.max_turns.map(|n| n.to_string()));
    flag("--max-budget-usd", opts.max_budget_usd.map(|n| n.to_string()));
    flag("--task-budget", opts.task_budget.map(|n| n.to_string()));
    flag("--resume", opts.resume.clone());
    flag("--resume-session-at", opts.resume_session_at.clone());
    flag("--session-id", opts.session_id.clone());
    flag("--name", opts.name.clone());
    flag("--tools", opts.tools.as_ref().map(|t| t.join(",")));
    flag("--agent", opts.agent.clone());
    flag("--append-subagent-system-prompt", opts.append_subagent_system_prompt.clone());
    flag("--betas", (!opts.betas.is_empty()).then(|| opts.betas.join(",")));
    flag("--debug-file", opts.debug_file.as_ref().map(|p| p.display().to_string()));
    flag("--setting-sources", opts.setting_sources.as_ref().map(|s| s.join(",")));
    flag("--permission-prompt-tool", (opts.can_use_tool.is_some() || opts.dynamic_mcp_permissions).then(|| "stdio".into()));
    flag(
        "--mcp-config",
        (!opts.mcp_servers.is_empty())
            .then(|| serde_json::json!({ "mcpServers": server_map(&opts.mcp_servers, None) }).to_string()),
    );
    for dir in &opts.add_dirs {
        flag("--add-dir", Some(dir.display().to_string()));
    }
    for dir in &opts.plugin_dirs {
        flag("--plugin-dir", Some(dir.display().to_string()));
    }
    for url in &opts.plugin_urls {
        flag("--plugin-url", Some(url.clone()));
    }
    for spec in &opts.files {
        flag("--file", Some(spec.clone()));
    }
    flag("--autocompact", opts.autocompact.map(super::protocol::Autocompact::to_arg));
    flag("--messaging-socket-path", opts.messaging_socket_path.as_ref().map(|p| p.display().to_string()));
    flag("--permission-prompts", opts.permission_prompts.map(|p| p.as_str().into()));
    if let Some(Some(name)) = &opts.worktree {
        flag("--worktree", Some(name.clone()));
    }
    if let Some(None) = opts.worktree {
        args.push("--worktree".into());
    }
    for (on, name) in [
        (opts.allow_account_switch, "--allow-account-switch"),
        (opts.bare, "--bare"),
        (opts.safe_mode, "--safe-mode"),
        (opts.restricted, "--restricted"),
        (opts.disable_slash_commands, "--disable-slash-commands"),
        (opts.brief, "--brief"),
        (opts.include_hook_events, "--include-hook-events"),
    ] {
        if on {
            args.push(name.into());
        }
    }
    if opts.continue_conversation {
        args.push("--continue".into());
    }
    if opts.fork_session {
        args.push("--fork-session".into());
    }
    if !opts.persist_session {
        args.push("--no-session-persistence".into());
    }
    if opts.strict_mcp_config {
        args.push("--strict-mcp-config".into());
    }
    args
}

/// The prompt a `command_lifecycle` "cancelled" frame withdraws: it was
/// dropped from the queue before it ran, so no `result` will come for it.
pub(crate) fn cancelled_prompt(frame: &serde_json::Value) -> Option<&str> {
    let field = |k: &str| frame.get(k).and_then(|v| v.as_str());
    (field("type") == Some("command_lifecycle") && field("state") == Some("cancelled"))
        .then(|| field("command_uuid"))
        .flatten()
}

/// The file `SessionOptions::record` names, created (truncated) for writing.
pub(crate) async fn open_record(opts: &SessionOptions) -> Result<Option<tokio::fs::File>> {
    match &opts.record {
        Some(path) => Ok(Some(tokio::fs::File::create(path).await?)),
        None => Ok(None),
    }
}

/// Settings file contents; a relative path is resolved against `cwd`, as
/// the CLI started in `cwd` would.
async fn read_settings_file(path: &str, cwd: Option<&std::path::Path>) -> Result<serde_json::Value> {
    let path = match cwd {
        Some(dir) => dir.join(path),
        None => PathBuf::from(path),
    };
    Ok(serde_json::from_slice(&tokio::fs::read(path).await?)?)
}

fn with_subtype(mut body: serde_json::Value, subtype: &str) -> serde_json::Value {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("subtype".into(), subtype.into());
    }
    body
}

/// Lines of a byte stream. Unlike `Lines`, a line that is not UTF-8 is
/// decoded lossily instead of ending the stream: a tool the CLI started can
/// write any bytes to an inherited stderr.
struct LossyLines<R> {
    inner: BufReader<R>,
    /// The line read so far; kept across a cancelled `next_line`.
    line: Vec<u8>,
    /// Longest line kept, in bytes.
    limit: Option<usize>,
    /// What a longer line does: `true` keeps its start and discards the
    /// rest, `false` fails the read.
    truncate: bool,
    /// The rest of an over-long line is being discarded.
    skipping: bool,
}

impl<R: AsyncRead + Unpin> LossyLines<R> {
    fn new(inner: R, limit: Option<usize>, truncate: bool) -> Self {
        Self { inner: BufReader::new(inner), line: vec![], limit, truncate, skipping: false }
    }

    /// The next line without its `\n` / `\r\n`; `None` at EOF. Cancel safe:
    /// bytes of a partly read line stay in `self.line`.
    async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        use tokio::io::AsyncReadExt;
        let mut eof = false;
        while !self.skipping {
            // One byte past the limit tells a line of exactly `limit` bytes
            // plus its newline from a longer one.
            let room = self.limit.map_or(u64::MAX, |limit| (limit + 1).saturating_sub(self.line.len()) as u64);
            let n = (&mut self.inner).take(room).read_until(b'\n', &mut self.line).await?;
            if self.line.last() == Some(&b'\n') {
                break;
            }
            if n == 0 && room > 0 {
                eof = true;
                break;
            }
            if self.limit.is_some_and(|limit| self.line.len() > limit) {
                if !self.truncate {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line exceeds the size limit"));
                }
                self.line.pop();
                self.skipping = true;
            }
        }
        while self.skipping {
            let buffered = self.inner.fill_buf().await?;
            if buffered.is_empty() {
                eof = true;
                break;
            }
            let (used, found) = match buffered.iter().position(|&b| b == b'\n') {
                Some(at) => (at + 1, true),
                None => (buffered.len(), false),
            };
            self.inner.consume(used);
            if found {
                break;
            }
        }
        if eof && self.line.is_empty() && !self.skipping {
            return Ok(None);
        }
        self.skipping = false;
        let mut line = std::mem::take(&mut self.line);
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        Ok(Some(String::from_utf8(line).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())))
    }

    /// Whether no read bytes are waiting in the buffer.
    fn buffered_is_empty(&self) -> bool {
        self.inner.buffer().is_empty()
    }

    /// The bytes read from the stream and not yet returned as a line: the
    /// start of a partly read line, then what is buffered after it.
    fn into_unread(self) -> Vec<u8> {
        let mut bytes = self.line;
        bytes.extend_from_slice(self.inner.buffer());
        bytes
    }
}

/// State the reader task shares with the Session.
struct Reader {
    record: Option<tokio::fs::File>,
    /// The CLI's recorded exit, after which stdout is read only while data
    /// keeps coming.
    exit: watch::Receiver<Option<ExitInfo>>,
    fanout: Arc<std::sync::Mutex<Fanout>>,
    session_id: Arc<RwLock<Option<String>>>,
    pending: Arc<Pending>,
    prompts: Arc<PromptsInFlight>,
    responder: Arc<Responder>,
    done: watch::Sender<bool>,
    max_frame: Option<usize>,
    /// Set by [`Session::detach`]: stop between lines and hand back what is unread.
    detach: watch::Receiver<bool>,
    unread: Option<oneshot::Sender<Vec<u8>>>,
}

async fn read_loop(stdout: Box<dyn AsyncRead + Unpin + Send>, reader: Reader) {
    let Reader { record, mut exit, fanout, session_id, pending, prompts, responder, done, max_frame, mut detach, mut unread } =
        reader;
    // Runs on EOF and on a panic alike, so streams and waiters never hang.
    let cleanup = ReaderCleanup {
        fanout: fanout.clone(),
        pending,
        prompts: prompts.clone(),
        responder: responder.clone(),
        done,
    };
    let mut record = record.map(BufWriter::new);
    let mut lines = LossyLines::new(stdout, max_frame, false);
    let mut exited = false;
    loop {
        // `next_line` is cancel safe: a partly read line stays buffered.
        let next = if exited {
            match tokio::time::timeout(STDOUT_LINGER, lines.next_line()).await {
                Ok(next) => next,
                Err(_) => {
                    tracing::debug!("CLI exited but stdout is held open; stopping the reader");
                    break;
                }
            }
        } else {
            tokio::select! {
                next = lines.next_line() => next,
                _ = exit.wait_for(Option::is_some) => {
                    exited = true;
                    continue;
                }
                _ = detach.wait_for(|d| *d) => {
                    if let Some(tx) = unread.take() {
                        let _ = tx.send(lines.into_unread());
                    }
                    break;
                }
            }
        };
        let line = match next {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::InvalidData {
                    tracing::warn!(error = %e, "stopping the stdout reader");
                }
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let mut frame = parse_frame(&line);
        let mut line = line;
        if let InboundMessage::User(user) = &mut frame {
            user.host_sent = user.uuid.as_deref().is_some_and(|id| prompts.contains(id));
        }
        if let InboundMessage::User(user) = &mut frame
            && let Some(timestamp) = user.uuid.as_deref().and_then(|id| prompts.timestamp(id))
        {
            if record.is_some()
                && let Ok(mut raw) = serde_json::from_str::<serde_json::Value>(&line)
            {
                raw["client_timestamp"] = timestamp.clone().into();
                line = raw.to_string();
            }
            user.client_timestamp = Some(timestamp);
        }
        if let Some(file) = record.as_mut() {
            // Flush once a burst is drained, not per line: a slow disk must
            // not hold up stdout, and the file stays current while idle.
            let flush = lines.buffered_is_empty();
            if file.write_all(line.as_bytes()).await.is_err()
                || file.write_all(b"\n").await.is_err()
                || (flush && file.flush().await.is_err())
            {
                tracing::warn!("recording failed; continuing without it");
                record = None;
            }
        }
        match frame {
            InboundMessage::ControlResponse(r) => {
                if let Some((_, tx)) = cleanup.pending.remove(&r.response.request_id) {
                    let _ = tx.send(r.response);
                }
            }
            InboundMessage::ControlRequest(req) => {
                // Answer without blocking the reader: hooks may run long.
                // The handler runs in its own task, so a panic in user code
                // still sends an error response instead of leaving the CLI
                // waiting. Its abort handle is registered before the next
                // line is read, so a `control_cancel_request` always finds it.
                let request_id = req.request_id.clone();
                // Before the task starts: a `tools/call` is registered for
                // cancellation now, so a `notifications/cancelled` on a later
                // line always finds it.
                let mcp = responder.mcp_target(&req);
                let handler = responder.clone();
                let task = tokio::spawn(async move { handler.respond(req, mcp).await });
                responder.in_flight.insert(request_id.clone(), (task.abort_handle(), line.clone()));
                let responder = responder.clone();
                tokio::spawn(async move {
                    let outcome = task.await;
                    responder.in_flight.remove(&request_id);
                    let response = match outcome {
                        Ok(response) => response,
                        // Withdrawn by the CLI, or the CLI is gone: no answer.
                        Err(e) if e.is_cancelled() => return,
                        Err(e) => ControlResponse::error(&request_id, format!("handler failed: {e}")),
                    };
                    responder.write(&response).await;
                });
            }
            InboundMessage::ControlCancelRequest(cancel) => {
                if let Some((_, (task, _))) = responder.in_flight.remove(&cancel.request_id) {
                    task.abort();
                }
            }
            other => {
                match &other {
                    InboundMessage::Result(r) => prompts.end_turn(r),
                    InboundMessage::Other(frame) => {
                        if let Some(uuid) = cancelled_prompt(frame) {
                            prompts.remove(uuid);
                        }
                    }
                    _ => {}
                }
                if let InboundMessage::System(ref s) = other {
                    if s.subtype == "init" {
                        lock(&fanout).code_mode_active = Some(s.code_mode_active());
                    }
                    let mut id = session_id.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if id.as_deref() != Some(s.session_id.as_str()) {
                        *id = Some(s.session_id.clone());
                    }
                }
                let msg = Arc::new(other);
                let mut subscribers = lock(&fanout);
                subscribers.subs.retain(|tx| tx.send(msg.clone()).is_ok());
                subscribers.observers.retain(|(tx, overflow)| match tx.try_send(msg.clone()) {
                    Ok(()) => true,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        overflow.store(true, Ordering::Release);
                        false
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => false,
                });
            }
        }
    }
    if let Some(mut file) = record
        && file.flush().await.is_err()
    {
        tracing::warn!("recording failed to flush");
    }
}

/// End-of-stdout teardown of the reader, run from `Drop`.
struct ReaderCleanup {
    fanout: Arc<std::sync::Mutex<Fanout>>,
    pending: Arc<Pending>,
    prompts: Arc<PromptsInFlight>,
    responder: Arc<Responder>,
    done: watch::Sender<bool>,
}

impl Drop for ReaderCleanup {
    fn drop(&mut self) {
        // Before the streams end: a caller that has seen its stream close
        // must not find `is_busy()` still counting that prompt.
        self.prompts.clear();
        {
            let mut f = lock(&self.fanout);
            f.ended = true;
            f.subs.clear();
            f.observers.clear();
        }
        self.pending.clear();
        // Handlers still waiting (a permission prompt, an elicitation) have
        // no CLI left to answer.
        self.responder.in_flight.retain(|_, (task, _)| {
            task.abort();
            false
        });
        // No CLI is left to call the runtime servers; free their tools and
        // resources even while a `Session` handle is kept.
        self.responder.dynamic_mcp_servers.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        let _ = self.done.send(true);
    }
}

/// Decode one stdout line. A `result` the typed model cannot decode still
/// ends its turn, as a minimal result, so no stream waits forever; any other
/// undecodable JSON frame becomes `Other`.
fn parse_frame(line: &str) -> InboundMessage {
    match serde_json::from_str(line) {
        // A frame type this SDK does not model: keep it verbatim.
        Ok(InboundMessage::Unknown) => match serde_json::from_str(line) {
            Ok(value) => InboundMessage::Other(value),
            Err(_) => InboundMessage::Unknown,
        },
        Ok(m) => m,
        Err(e) => {
            let value: Option<serde_json::Value> = serde_json::from_str(line).ok();
            let field = |k: &str| value.as_ref().and_then(|v| v.get(k)).and_then(|v| v.as_str()).map(str::to_owned);
            if field("type").as_deref() == Some("result") {
                tracing::warn!(error = %e, "undecodable result frame; ending the turn with it");
                InboundMessage::Result(ResultMessage {
                    subtype: field("subtype").unwrap_or_else(|| "error_unparsed_result".into()),
                    is_error: value.as_ref().and_then(|v| v.get("is_error")).and_then(serde_json::Value::as_bool).unwrap_or(false),
                    result: field("result"),
                    session_id: field("session_id"),
                    // `null` is no origin, as in the typed decode.
                    origin: value.as_ref().and_then(|v| v.get("origin")).filter(|o| !o.is_null()).cloned(),
                    // Ends the stream of a prompt refused before it ran.
                    user_message_uuids: value
                        .as_ref()
                        .and_then(|v| v.get("user_message_uuids"))
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|u| u.as_str().map(str::to_owned))
                        .collect(),
                    ..ResultMessage::default()
                })
            } else if let (Some("control_request"), Some(request_id)) = (field("type").as_deref(), value.as_ref().and_then(|v| v.get("request_id")).and_then(|v| v.as_str())) {
                // The CLI waits for an answer; an error reply beats a hang.
                tracing::warn!(error = %e, "undecodable control_request; answering with an error");
                InboundMessage::ControlRequest(ControlRequest {
                    request_id: request_id.to_owned(),
                    request: ControlRequestBody::Unsupported,
                })
            } else if let Some(value) = value {
                // A known type in a shape this SDK cannot decode: hand it on
                // verbatim rather than losing it.
                tracing::warn!(error = %e, "undecodable frame; passing it on as Other");
                InboundMessage::Other(value)
            } else {
                tracing::debug!(error = %e, "non-JSON stdout line");
                InboundMessage::Unknown
            }
        }
    }
}

/// The in-process server an `mcp_message` is for, and the registration of
/// its `tools/call`.
type McpTarget = (SdkMcpServer, Option<CallRegistration>);

impl Responder {
    fn sdk_server(&self, name: &str) -> Option<SdkMcpServer> {
        let dynamic = self.dynamic_mcp_servers.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.mcp_servers.iter().chain(dynamic.iter()).find(|s| s.name == name).cloned()
    }

    fn sdk_tool<'a>(&self, qualified: &'a str) -> Option<(SdkMcpServer, &'a str)> {
        let qualified = qualified.strip_prefix("mcp__")?;
        let dynamic = self.dynamic_mcp_servers.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.mcp_servers.iter().chain(dynamic.iter()).filter_map(|server| {
            let name = qualified.strip_prefix(&server.name)?.strip_prefix("__")?;
            Some((server, name))
        }).max_by_key(|(server, _)| server.name.len()).map(|(server, name)| (server.clone(), name))
    }

    fn granted(&self, request: &CanUseToolRequest) -> bool {
        let Some(grants) = &self.dynamic_grants else { return false };
        request.matched_ask_rule.is_none() && request.blocked_path.is_none()
            && request.requires_user_interaction != Some(true)
            && request.default_to_no != Some(true) && request.classifier_approvable != Some(false)
            && request.suppress_always_allow_rule != Some(true) && !request.auto_mode_unchecked()
            && request.decision_reason_type.as_deref().is_none_or(|reason| reason == "default")
            && grants.read().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&request.tool_name)
    }

    /// The server an `mcp_message` request is for, with its `tools/call`
    /// registered for cancellation; `None` for any other request or an
    /// unknown server.
    fn mcp_target(&self, req: &ControlRequest) -> Option<McpTarget> {
        let ControlRequestBody::McpMessage(m) = &req.request else { return None };
        let server = self.sdk_server(&m.server_name)?;
        let registration = server.register_call(&m.message);
        Some((server, registration))
    }

    async fn respond(&self, req: ControlRequest, mcp: Option<McpTarget>) -> ControlResponse {
        match req.request {
            ControlRequestBody::HookCallback(hcb) => {
                let span = tracing::info_span!(
                    "claude.hook",
                    callback_id = %hcb.callback_id,
                    event = ?hcb.input.hook_event_name,
                    tool = hcb.input.tool_name.as_deref().unwrap_or(""),
                    blocked = tracing::field::Empty,
                );
                let output = self.hooks.dispatch(&hcb.callback_id, hcb.input).instrument(span.clone()).await;
                if let Some(ref o) = output {
                    span.record("blocked", o.is_block());
                }
                match output {
                    Some(output) => match serde_json::to_value(output) {
                        Ok(v) => ControlResponse::success(&req.request_id, v),
                        Err(e) => ControlResponse::error(&req.request_id, e.to_string()),
                    },
                    None => ControlResponse::error(
                        &req.request_id,
                        format!("no hook callback registered for id {}", hcb.callback_id),
                    ),
                }
            }
            ControlRequestBody::CanUseTool(cut) => match &self.can_use_tool {
                Some(handler) => {
                    let original = cut.input.clone();
                    let decision = match (handler.0)(cut).await {
                        // The CLI expects updatedInput on allow; echo the original.
                        ToolDecision::Allow { updated_input, updated_permissions } => ToolDecision::Allow {
                            updated_input: Some(updated_input.unwrap_or(original)),
                            updated_permissions,
                        },
                        deny @ ToolDecision::Deny { .. } => deny,
                    };
                    match serde_json::to_value(decision) {
                        Ok(v) => ControlResponse::success(&req.request_id, v),
                        Err(e) => ControlResponse::error(&req.request_id, e.to_string()),
                    }
                }
                None if self.granted(&cut) => ControlResponse::success(&req.request_id, serde_json::json!({
                    "behavior": "allow", "updatedInput": cut.input,
                })),
                None => ControlResponse::error(&req.request_id, "no can_use_tool handler"),
            },
            ControlRequestBody::McpMessage(m) => {
                let span = tracing::info_span!(
                    "claude.tool",
                    server = %m.server_name,
                    method = m.message.get("method").and_then(|v| v.as_str()).unwrap_or(""),
                    tool = m.message.pointer("/params/name").and_then(|v| v.as_str()).unwrap_or(""),
                );
                let reply = match mcp {
                    Some((server, registration)) => {
                        let session_id = self.session_id.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                        server.handle_in_session(&m.message, session_id, registration).instrument(span).await
                    }
                    None => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": m.message.get("id"),
                        "error": { "code": -32601, "message": format!("Server '{}' not found", m.server_name) },
                    }),
                };
                // Moved, not copied: a tool result can be large.
                let mut body = serde_json::Map::with_capacity(1);
                body.insert("mcp_response".into(), reply);
                ControlResponse::success(&req.request_id, serde_json::Value::Object(body))
            }
            ControlRequestBody::Elicitation(e) => match &self.on_elicitation {
                Some(handler) => match serde_json::to_value((handler.0)(e).await) {
                    Ok(v) => ControlResponse::success(&req.request_id, v),
                    Err(e) => ControlResponse::error(&req.request_id, e.to_string()),
                },
                None => ControlResponse::error(&req.request_id, "no on_elicitation handler"),
            },
            ControlRequestBody::RequestUserDialog(d) => match &self.on_user_dialog {
                Some(handler) => match serde_json::to_value((handler.0)(d).await) {
                    Ok(v) => ControlResponse::success(&req.request_id, v),
                    Err(e) => ControlResponse::error(&req.request_id, e.to_string()),
                },
                None => ControlResponse::error(&req.request_id, "no on_user_dialog handler"),
            },
            ControlRequestBody::Unsupported => {
                ControlResponse::error(&req.request_id, "unsupported control request subtype")
            }
        }
    }

    async fn write(&self, response: &ControlResponse) {
        let Some(tx) = self.stdin_tx.upgrade() else {
            tracing::debug!("session closed; dropping control response");
            return;
        };
        match enqueue(&tx, &self.stdin_budget, response).await {
            Ok(()) | Err(SessionError::Closed) => {}
            Err(e) => tracing::warn!(error = %e, "failed to serialize control response"),
        }
    }
}

#[cfg(test)]
mod line_tests {
    use super::LossyLines;

    #[tokio::test]
    async fn long_lines_are_cut_or_refused() -> std::io::Result<()> {
        let input = b"ok\n0123456789abcdef\nexact678\nlast";
        let mut cut = LossyLines::new(&input[..], Some(8), true);
        let mut lines = vec![];
        while let Some(line) = cut.next_line().await? {
            lines.push(line);
        }
        assert_eq!(lines, ["ok", "01234567", "exact678", "last"]);

        let mut strict = LossyLines::new(&input[..], Some(8), false);
        assert_eq!(strict.next_line().await?.as_deref(), Some("ok"));
        let refused = strict.next_line().await.err().map(|e| e.kind());
        assert_eq!(refused, Some(std::io::ErrorKind::InvalidData));

        let mut unlimited = LossyLines::new(&b"a\r\n\nb"[..], None, false);
        for expected in [Some("a"), Some(""), Some("b"), None] {
            assert_eq!(unlimited.next_line().await?.as_deref(), expected);
        }
        Ok(())
    }
}
