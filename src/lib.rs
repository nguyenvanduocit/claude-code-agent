//! Run Claude Code from Rust.
//!
//! Each [`Session`] keeps one `claude` process running. Send prompts with [`Agent`], approve or block tools with
//! hooks and [`CanUseTool`], give Claude tools written in Rust, run many
//! sessions with [`SessionPool`], and replay recorded sessions in tests.
//!
//! # Quick start
//!
//! ```rust,no_run
//! use claude_code_agent::{Session, SessionOptions, Initialize, Agent, AgentEvent};
//! use tokio_stream::StreamExt;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let session = Session::spawn(
//!         SessionOptions { cwd: Some("/my/project".into()), ..Default::default() },
//!         Initialize::default(),
//!     ).await?;
//!
//!     let agent = Agent::new(session);
//!     let mut stream = agent.prompt("hello").await?;
//!
//!     while let Some(event) = stream.next().await {
//!         match event {
//!             AgentEvent::Text(t) => print!("{}", t),
//!             AgentEvent::Done(r) => {
//!                 eprintln!("\ncost: ${:.4}", r.total_cost_usd.unwrap_or(0.0));
//!                 break;
//!             }
//!             AgentEvent::Error(e) => eprintln!("error: {}", e),
//!             _ => {}
//!         }
//!     }
//!     Ok(())
//! }
//! ```
//!
//! # With hooks
//!
//! ```rust,no_run
//! use claude_code_agent::{Agent, AgentEvent, CanUseTool, HookRegistry, Initialize, Session, SessionOptions};
//! use claude_code_agent::protocol::{HookOutput, ToolDecision};
//! use tokio_stream::StreamExt;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     // Hooks are declared before spawn: the CLI learns them from `initialize`.
//!     let mut hooks = HookRegistry::new();
//!     hooks.on_pre_tool_use(|payload| async move {
//!         match payload.tool_name.as_deref() {
//!             Some("Bash") => HookOutput::allow(),
//!             Some(name)   => HookOutput::block(format!("{name} not allowed")),
//!             None         => HookOutput::allow(),
//!         }
//!     });
//!
//!     let opts = SessionOptions {
//!         hooks,
//!         // Asked whenever the CLI's own permission rules would prompt.
//!         can_use_tool: Some(CanUseTool::new(|req| async move {
//!             if req.tool_name == "Bash" { ToolDecision::allow() } else { ToolDecision::deny("read-only") }
//!         })),
//!         ..Default::default()
//!     };
//!     let session = Session::spawn(opts, Initialize::default()).await?;
//!     let agent = Agent::new(session);
//!
//!     let mut stream = agent.prompt("list files in /tmp").await?;
//!     while let Some(ev) = stream.next().await {
//!         if let AgentEvent::Text(t) = &ev { print!("{}", t); }
//!         if matches!(ev, AgentEvent::Done(_) | AgentEvent::Error(_)) { break; }
//!     }
//!     Ok(())
//! }
//! ```
//!
//! # With session pool (high throughput)
//!
//! ```rust,no_run
//! use claude_code_agent::{SessionPool, PoolConfig, Agent, AgentEvent};
//! use tokio_stream::StreamExt;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let pool = SessionPool::new(PoolConfig { max_sessions: 4, ..Default::default() });
//!     pool.warm(2).await; // pre-warm 2 processes
//!
//!     // Parallel prompts — each reuses an idle session from the pool
//!     let (r1, r2) = tokio::join!(
//!         run_prompt(&pool, "task one"),
//!         run_prompt(&pool, "task two"),
//!     );
//!     Ok(())
//! }
//!
//! async fn run_prompt(pool: &SessionPool, text: &str) -> anyhow::Result<String> {
//!     let borrowed = pool.acquire().await?;
//!     let agent = Agent::new(borrowed.session.clone());
//!     let mut stream = agent.prompt(text).await?;
//!     let mut out = String::new();
//!     while let Some(ev) = stream.next().await {
//!         if let AgentEvent::Text(t) = &ev { out.push_str(t); }
//!         if matches!(ev, AgentEvent::Done(_) | AgentEvent::Error(_)) { break; }
//!     }
//!     Ok(out)
//! }
//! ```

// `unsafe` only in `win_handles`, which allows it for the Windows calls std lacks.
#![deny(unsafe_code)]
#![warn(missing_docs)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod agent;
pub mod auth;
pub mod background;
pub mod compaction;
pub mod fs_events;
pub mod hibernate;
pub mod hooks;
pub mod lifecycle;
pub mod mcp;
#[cfg(feature = "multi-account")]
pub mod multi_account;
pub mod middleware;
pub mod peer;
pub mod pool;
#[cfg(unix)]
mod process_tree;
pub mod protocol;
#[cfg(feature = "proxy")]
pub mod proxy;
pub mod replay;
pub mod resources;
#[cfg(feature = "runtime")]
pub mod runtime;
pub mod session;
pub mod transcript;
#[cfg(windows)]
mod win_handles;
#[cfg(windows)]
mod win_pipe;
#[cfg(feature = "simulator")]
pub mod simulator;

// ── Top-level re-exports ───────────────────────────────────────────────────────

pub use auth::{ClaudeAuth, LoginMethod};
pub use agent::{Agent, AgentError, AgentEvent, AgentStream, TurnError, TurnResult};
pub use hibernate::DurableSession;
pub use hooks::HookRegistry;
pub use lifecycle::{ChildProcess, ChildProcessEvent, SessionState, TaskEvent, TaskStage};
pub use mcp::{SdkMcpServer, SdkTool, ToolContent, ToolContext, ToolResult};
/// `#[claude_tool]` — enable with the `macros` feature.
#[cfg(feature = "macros")]
pub use claude_code_agent_macros::claude_tool;
pub use peer::{
    AlwaysDeliver, DecisionOutcome, DecisionReply, DeliveryScope, HoldDecision, HoldState, IncomingPrompt, PeerDelivery,
    PeerLane, PeerMessage, PeerMessageHold, RuleMadeIn, SessionRule,
};
pub use pool::{Checkout, PoolConfig, PooledSession, SessionPool};
#[cfg(feature = "proxy")]
pub use proxy::Proxy;
pub use protocol::{
    // Core messages
    Initialize, UserMessage, ContentBlock, PastedContent, Priority, ToolCall,
    // Side questions and quick replies
    SideQuestion, SideExchange, SideQuestionImage, SideAnswer, SideRefusalFallback, QuickReply,
    // Session settings
    Autocompact, Effort, PermissionMode, PermissionPrompts, Thinking, ThinkingDisplay,
    // Inbound
    InboundMessage, SystemMessage, AssistantMessage, ResultMessage, UsageSummary,
    BackgroundTask, TurnErrorKind, UncheckedReason,
    // Control
    ToolDecision, HookOutput, HookDecision, ControlRequest, ControlRequestBody,
    ControlResponse, CanUseToolRequest, ElicitationRequest, ElicitationResponse, UserDialogBehavior, UserDialogRequest, UserDialogResponse,
    // Hook types
    HookEventKind, HookEventPayload, HookCallbackRequest,
    // Tools/MCP
    ToolDef, ToolAnnotations, McpManifest,
    // Background
    BackgroundTasksRequest,
};
#[cfg(windows)]
pub use session::DetachedHandles;
pub use session::{
    BoundedEvents, CanUseTool, Detached, McpCall, OnElicitation, OnStderr, OnUserDialog, ReloadPlugins, Session, SessionError,
    SessionOptions, SettingsDelivery, SettingsSource, WeakSession,
};

/// Re-exports used by code generated from `#[claude_tool]`. Not public API.
#[doc(hidden)]
pub mod __private {
    pub use serde_json;

    /// Turns a tool fn's return value into a [`ToolResult`](crate::ToolResult)
    /// by its type, not its spelling (so `type MyRes<T> = Result<T, E>` is
    /// still a `Result`). Generated code first runs
    /// `(&value).__claude_tool_unwrap_kind().unwrap(value)`, which takes the
    /// `Ok` value out of a `Result` (its error becomes an error result), then
    /// `(&ok).__claude_tool_kind().convert(ok)`. In both steps the impls on
    /// the specific types match `&V` directly and win over the fallback,
    /// which needs one more auto-ref.
    pub mod ret {
        use crate::ToolResult;
        use serde::Serialize;
        use std::fmt::Display;

        /// `Result<T, E>`: `T`, converted by its own type, or an error
        /// result with `E: Display`.
        pub struct ResultTag;
        /// Not a `Result`: the value itself.
        pub struct PlainTag;
        /// `ToolResult`: passed through.
        pub struct ToolResultTag;
        /// `()`: the text "ok".
        pub struct UnitTag;
        /// Anything else: serde JSON, strings verbatim.
        pub struct SerializeTag;

        /// Selects [`ResultTag`].
        pub trait ResultKind {
            #[inline]
            fn __claude_tool_unwrap_kind(&self) -> ResultTag {
                ResultTag
            }
        }
        impl<T, E> ResultKind for Result<T, E> {}

        /// Selects [`PlainTag`].
        pub trait PlainKind {
            #[inline]
            fn __claude_tool_unwrap_kind(&self) -> PlainTag {
                PlainTag
            }
        }
        impl<T: ?Sized> PlainKind for &T {}

        /// Selects [`ToolResultTag`].
        pub trait ToolResultKind {
            #[inline]
            fn __claude_tool_kind(&self) -> ToolResultTag {
                ToolResultTag
            }
        }
        impl ToolResultKind for ToolResult {}

        /// Selects [`UnitTag`].
        pub trait UnitKind {
            #[inline]
            fn __claude_tool_kind(&self) -> UnitTag {
                UnitTag
            }
        }
        impl UnitKind for () {}

        /// Selects [`SerializeTag`].
        pub trait SerializeKind {
            #[inline]
            fn __claude_tool_kind(&self) -> SerializeTag {
                SerializeTag
            }
        }
        impl<T: ?Sized> SerializeKind for &T {}

        fn serialize<T: Serialize + ?Sized>(value: &T) -> ToolResult {
            match serde_json::to_value(value) {
                Ok(v) => ToolResult::from_value(v),
                Err(e) => ToolResult::error(e.to_string()),
            }
        }

        impl ResultTag {
            /// The `Ok` value, or the error as an error result.
            pub fn unwrap<T, E: Display>(self, value: Result<T, E>) -> Result<T, ToolResult> {
                value.map_err(|e| ToolResult::error(e.to_string()))
            }
        }
        impl PlainTag {
            /// The value itself.
            pub fn unwrap<T>(self, value: T) -> Result<T, ToolResult> {
                Ok(value)
            }
        }
        impl ToolResultTag {
            /// Pass the returned `ToolResult` through.
            pub fn convert(self, value: ToolResult) -> ToolResult {
                value
            }
        }
        impl UnitTag {
            /// Convert the returned `()`.
            pub fn convert(self, _: ()) -> ToolResult {
                ToolResult::text("ok")
            }
        }
        impl SerializeTag {
            /// Convert any other returned value.
            pub fn convert<T: Serialize>(self, value: T) -> ToolResult {
                serialize(&value)
            }
        }
    }
}
