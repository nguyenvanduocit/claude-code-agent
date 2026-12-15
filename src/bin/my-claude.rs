//! Interactive terminal UI for Claude Code on a pool of accounts.
//!
//! Drives `claude` over stream-json through [AccountManager]: one conversation
//! runs on a pool of setup tokens (`claude setup-token`) and moves to another
//! account when the current one is rate limited or its credential fails.
//!
//! Accounts come from `%USERPROFILE%\.my-claude\accounts.json` (or
//! `$MY_CLAUDE_ACCOUNTS`):
//!
//! ```json
//! {"accounts": [
//!   {"id": "main", "name": "Main", "token": "sk-ant-oat01-..."},
//!   {"id": "backup", "token_env": "CLAUDE_TOKEN_BACKUP"}
//! ]}
//! ```
//!
//! The UI is a ratatui full-screen app: a scrolling transcript, a multi-line
//! input box, a status bar (account, health, cost) and a modal for tool
//! permission prompts. Only ratatui and crossterm are pulled in; the input
//! editor, scrolling and spinner are drawn here.
use claude_code_agent::{
    AgentEvent, CanUseTool, CanUseToolRequest, PermissionMode, SessionOptions, ToolDecision, TurnResult,
    multi_account::{AccountConfig, AccountManager, Conversation, Error as PoolError, Event as PoolEvent},
};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    future::Future,
    io::{self, Stdout},
    path::PathBuf,
    pin::Pin,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{broadcast::error::RecvError, mpsc, oneshot};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const HELP: &[&str] = &[
    "my-claude — Claude Code on a pool of accounts",
    "",
    "  Enter         send the prompt         Alt+Enter   newline",
    "  PgUp/PgDn     scroll transcript        End         jump to latest",
    "  Esc           cancel a running turn / close a prompt",
    "  Ctrl+C        cancel, or quit at an empty prompt",
    "",
    "  /accounts     accounts, health, cooldown, quota",
    "  /switch <id>  move the conversation to another account",
    "  /usage <id>   ask the CLI for an account's usage windows",
    "  /help         this text         /exit   quit",
    "  other /lines  go to Claude Code (e.g. /compact)",
];

// ── accounts ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct AccountsFile {
    accounts: Vec<AccountEntry>,
}

#[derive(Deserialize)]
struct AccountEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    token_env: Option<String>,
}

struct Account {
    id: String,
    name: String,
    token: String,
}

fn accounts_path() -> PathBuf {
    if let Some(path) = std::env::var_os("MY_CLAUDE_ACCOUNTS") {
        return path.into();
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    PathBuf::from(home).join(".my-claude").join("accounts.json")
}

const SETUP: &str = "create it with one token per account from `claude setup-token`:\n\
    {\"accounts\": [{\"id\": \"main\", \"token\": \"sk-ant-oat01-...\"}]}";

fn load_accounts() -> Result<Vec<Account>, String> {
    let path = accounts_path();
    let text = std::fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}\n{SETUP}", path.display()))?;
    let file: AccountsFile = serde_json::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    if file.accounts.is_empty() {
        return Err(format!("{} lists no accounts\n{SETUP}", path.display()));
    }
    file.accounts
        .into_iter()
        .map(|e| {
            let token = match (e.token, e.token_env) {
                (Some(token), _) => token,
                (None, Some(var)) => std::env::var(&var).map_err(|_| format!("account {}: {var} is not set", e.id))?,
                (None, None) => return Err(format!("account {}: needs \"token\" or \"token_env\"", e.id)),
            };
            let name = e.name.unwrap_or_else(|| e.id.clone());
            Ok(Account { id: e.id, name, token })
        })
        .collect()
}

fn forwarded_env() -> Vec<(String, String)> {
    std::env::vars().filter(|(k, _)| !k.starts_with("MY_CLAUDE_") && !k.starts_with("CLAUDE_PROXY_")).collect()
}

// ── args ──────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Args {
    model: Option<String>,
    permission_mode: Option<PermissionMode>,
    resume: Option<String>,
    continue_conversation: bool,
    account: Option<String>,
    prompt: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    let value =
        |it: &mut dyn Iterator<Item = String>, flag: &str| it.next().ok_or_else(|| format!("{flag} needs a value"));
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--model" => args.model = Some(value(&mut it, &arg)?),
            "--permission-mode" => args.permission_mode = Some(permission_mode(&value(&mut it, &arg)?)?),
            "-c" | "--continue" => args.continue_conversation = true,
            "-r" | "--resume" => args.resume = Some(value(&mut it, &arg)?),
            "--account" => args.account = Some(value(&mut it, &arg)?),
            "-h" | "--help" => {
                println!("{}", HELP.join("\n"));
                std::process::exit(0);
            }
            "--version" => {
                println!("my-claude {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            flag if flag.starts_with('-') => return Err(format!("unknown option {flag}, see --help")),
            _ => {
                args.prompt = Some(match args.prompt.take() {
                    Some(p) => format!("{p} {arg}"),
                    None => arg,
                })
            }
        }
    }
    Ok(args)
}

fn permission_mode(s: &str) -> Result<PermissionMode, String> {
    Ok(match s {
        "default" => PermissionMode::Default,
        "acceptEdits" => PermissionMode::AcceptEdits,
        "bypassPermissions" => PermissionMode::BypassPermissions,
        "plan" => PermissionMode::Plan,
        "dontAsk" => PermissionMode::DontAsk,
        "auto" => PermissionMode::Auto,
        other => return Err(format!("unknown permission mode {other}")),
    })
}

// ── formatting helpers ──────────────────────────────────────────────────────

fn truncate(s: &str, max: usize) -> String {
    let one_line = s.replace('\n', " ⏎ ");
    if one_line.chars().count() <= max {
        return one_line;
    }
    let cut: String = one_line.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

fn tool_preview(content: &Value, structured: &Option<Value>) -> String {
    if let Some(s) = structured {
        if let Some(out) = s.get("stdout").and_then(Value::as_str) {
            let mut t = out.to_owned();
            if let Some(err) = s.get("stderr").and_then(Value::as_str) {
                if !err.is_empty() {
                    if !t.is_empty() {
                        t.push('\n');
                    }
                    t.push_str(err);
                }
            }
            return t;
        }
    }
    first_text(content)
}

fn summary(input: &Value, max: usize) -> String {
    let field = ["command", "file_path", "path", "pattern", "url", "query", "description", "prompt"]
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str));
    match field {
        Some(s) => truncate(s, max),
        None => truncate(&input.to_string(), max),
    }
}

fn first_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().find_map(|b| b["text"].as_str()).unwrap_or_default().to_owned(),
        other => other.to_string(),
    }
}

fn until(time: SystemTime) -> String {
    let secs = time.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO).as_secs();
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, secs % 3600 / 60)
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}


// ── theme ───────────────────────────────────────────────────────────────────

const FG: Color = Color::Rgb(0xd0, 0xd4, 0xde);
const DIM: Color = Color::Rgb(0x6b, 0x70, 0x80);
const ACCENT: Color = Color::Rgb(0x56, 0xc8, 0xd8);
const TOOLC: Color = Color::Rgb(0xc8, 0x92, 0xf0);
const ERRC: Color = Color::Rgb(0xe0, 0x6c, 0x75);
const OKC: Color = Color::Rgb(0x7f, 0xd8, 0x8f);
const HEAD: Color = Color::Rgb(0xe8, 0xc8, 0x7a);
const CODE_FG: Color = Color::Rgb(0xe6, 0xdb, 0x74);
const CODE_BG: Color = Color::Rgb(0x2a, 0x2c, 0x38);
const BORDER: Color = Color::Rgb(0x3a, 0x3e, 0x4c);

/// Left inset and width shared by transcript, composer and footer, so the UI
/// lines up down the left edge and uses the full terminal width.
fn column(area: Rect) -> (u16, u16) {
    (area.x + 2, area.width.saturating_sub(4))
}

// ── markdown ────────────────────────────────────────────────────────────────

/// A light markdown pass: headings, bullets, fenced code, inline bold and code.
/// Not a full engine — enough that a streamed answer reads as prose, not source.
fn markdown(text: &str) -> Vec<Line<'static>> {
    let base = Style::new().fg(FG);
    let dim = Style::new().fg(DIM);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::new();
    let mut in_code = false;
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        if raw.trim_start().starts_with("```") {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if in_code {
            out.push(Line::from(Span::styled(format!("  {raw}"), Style::new().fg(CODE_FG).bg(CODE_BG))));
            i += 1;
            continue;
        }
        if is_table_row(raw) && i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
            let mut rows = vec![table_cells(raw)];
            i += 2;
            while i < lines.len() && is_table_row(lines[i]) && !is_table_sep(lines[i]) {
                rows.push(table_cells(lines[i]));
                i += 1;
            }
            render_table(&mut out, &rows, base, dim);
            continue;
        }
        if let Some(h) = raw.strip_prefix("### ").or_else(|| raw.strip_prefix("## ")).or_else(|| raw.strip_prefix("# ")) {
            out.push(Line::from(inline(h, Style::new().fg(HEAD).add_modifier(Modifier::BOLD))));
            i += 1;
            continue;
        }
        let trimmed = raw.trim_start();
        let indent = raw.len() - trimmed.len();
        if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            let mut spans = vec![Span::styled(format!("{}• ", " ".repeat(indent)), Style::new().fg(ACCENT))];
            spans.extend(inline(rest, base));
            out.push(Line::from(spans));
            i += 1;
            continue;
        }
        out.push(Line::from(inline(raw, base)));
        i += 1;
    }
    out
}

/// A line that could be a GitHub-flavoured table row: it holds a pipe.
fn is_table_row(raw: &str) -> bool {
    let t = raw.trim();
    t.contains('|') && t.len() > 1
}

/// The `|---|:--:|` separator under a table header.
fn is_table_sep(raw: &str) -> bool {
    let t = raw.trim();
    t.contains('-') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// Split `| a | b |` into trimmed cell strings, dropping the outer empties.
fn table_cells(raw: &str) -> Vec<String> {
    let t = raw.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().to_owned()).collect()
}

/// Display width of a cell once **bold** and `code` markers are stripped.
fn inline_width(s: &str) -> usize {
    s.replace("**", "").replace('`', "").chars().count()
}

/// Render parsed rows as aligned columns: bold header, a dim rule, then body.
fn render_table(out: &mut Vec<Line<'static>>, rows: &[Vec<String>], base: Style, dim: Style) {
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut width = vec![0usize; cols];
    for r in rows {
        for (c, cell) in r.iter().enumerate() {
            width[c] = width[c].max(inline_width(cell));
        }
    }
    for (ri, r) in rows.iter().enumerate() {
        let style = if ri == 0 { base.add_modifier(Modifier::BOLD) } else { base };
        let mut spans = Vec::new();
        for c in 0..cols {
            if c > 0 {
                spans.push(Span::styled(" │ ", dim));
            }
            let cell = r.get(c).map(String::as_str).unwrap_or("");
            spans.extend(inline(cell, style));
            let pad = width[c].saturating_sub(inline_width(cell));
            if pad > 0 && c + 1 < cols {
                spans.push(Span::raw(" ".repeat(pad)));
            }
        }
        out.push(Line::from(spans));
        if ri == 0 {
            let rule: Vec<String> = width.iter().map(|w| "─".repeat(*w)).collect();
            out.push(Line::from(Span::styled(rule.join("─┼─"), dim)));
        }
    }
}

/// Split one line into spans, styling `code` and **bold** runs.
fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\u{60}' {
            flush(&mut buf, &mut spans, base);
            i += 1;
            let mut code = String::new();
            while i < chars.len() && chars[i] != '\u{60}' {
                code.push(chars[i]);
                i += 1;
            }
            i += usize::from(i < chars.len());
            spans.push(Span::styled(code, Style::new().fg(CODE_FG).bg(CODE_BG)));
        } else if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            flush(&mut buf, &mut spans, base);
            i += 2;
            let mut bold = String::new();
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '*') {
                bold.push(chars[i]);
                i += 1;
            }
            if i + 1 < chars.len() {
                i += 2;
            } else if i < chars.len() {
                bold.push(chars[i]);
                i += 1;
            }
            spans.push(Span::styled(bold, base.add_modifier(Modifier::BOLD)));
        } else {
            buf.push(chars[i]);
            i += 1;
        }
    }
    flush(&mut buf, &mut spans, base);
    spans
}

fn flush(buf: &mut String, spans: &mut Vec<Span<'static>>, style: Style) {
    if !buf.is_empty() {
        spans.push(Span::styled(std::mem::take(buf), style));
    }
}

// ── transcript model ────────────────────────────────────────────────────────

enum Item {
    User(String),
    Assistant(String),
    Thinking(String),
    Tool {
        id: String,
        name: String,
        summary: String,
        status: ToolStatus,
        result: Option<String>,
    },
    Note(String),
    Error(String),
}

impl Item {
}

#[derive(Clone, Copy, PartialEq)]
enum ToolStatus {
    Running,
    Ok,
    Error,
}

impl Item {
    fn lines(&self, expand: bool) -> Vec<Line<'static>> {
        let dim = Style::new().fg(DIM);
        match self {
            Item::User(text) => prefixed("▌ ", text, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
            Item::Assistant(text) => markdown(text),
            Item::Thinking(text) => text
                .split('\n')
                .map(|l| Line::from(Span::styled(l.to_owned(), dim.add_modifier(Modifier::ITALIC))))
                .collect(),
            Item::Tool { name, summary, status, result, .. } => {
                let bullet = match status {
                    ToolStatus::Running => DIM,
                    ToolStatus::Ok => OKC,
                    ToolStatus::Error => ERRC,
                };
                let shown: Vec<&str> =
                    result.iter().flat_map(|t| t.lines()).filter(|l| !l.trim().is_empty()).collect();
                let marker = if shown.is_empty() {
                    "  "
                } else if expand {
                    "▾ "
                } else {
                    "▸ "
                };
                let mut head = vec![
                    Span::styled(marker, dim),
                    Span::styled("● ", Style::new().fg(bullet)),
                    Span::styled(name.clone(), Style::new().fg(TOOLC).add_modifier(Modifier::BOLD)),
                    Span::raw("  "),
                    Span::styled(summary.clone(), dim),
                ];
                if !shown.is_empty() && !expand {
                    head.push(Span::styled(format!("  ({} dòng)", shown.len()), dim));
                }
                let mut lines = vec![Line::from(head)];
                if expand {
                    let body = if *status == ToolStatus::Error { Style::new().fg(ERRC) } else { dim };
                    for l in shown.iter().take(40) {
                        lines.push(Line::from(Span::styled(format!("    {}", truncate(l, 200)), body)));
                    }
                    if shown.len() > 40 {
                        lines.push(Line::from(Span::styled(format!("    … +{} dòng", shown.len() - 40), dim)));
                    }
                }
                lines
            }
            Item::Note(text) => text.split('\n').map(|l| Line::from(Span::styled(l.to_owned(), dim))).collect(),
            Item::Error(text) => vec![Line::from(Span::styled(text.clone(), Style::new().fg(ERRC)))],
        }
    }
}

fn prefixed(prefix: &str, text: &str, style: Style) -> Vec<Line<'static>> {
    let pad: String = " ".repeat(prefix.chars().count());
    text.split('\n')
        .enumerate()
        .map(|(i, l)| {
            let lead = if i == 0 { prefix.to_owned() } else { pad.clone() };
            Line::from(vec![Span::styled(lead, style), Span::styled(l.to_owned(), style)])
        })
        .collect()
}

fn line_width(line: &Line) -> usize {
    line.spans.iter().map(|s| s.content.chars().count()).sum()
}

/// Rows a wrapped line occupies at `width`.
fn rows(line: &Line, width: u16) -> u16 {
    let w = line.spans.iter().map(|s| s.content.chars().count()).sum::<usize>();
    (w as u16 / width.max(1)) + 1
}

// ── app ───────────────────────────────────────────────────────────────────

enum UiEvent {
    Agent(AgentEvent),
    Perm(CanUseToolRequest, oneshot::Sender<ToolDecision>),
    Pool(String),
}

type Turn = Pin<Box<dyn Future<Output = Result<TurnResult, PoolError>>>>;
type Term = Terminal<CrosstermBackend<Stdout>>;

struct App {
    accounts: Vec<Account>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
    manager: AccountManager,
    model: Option<String>,
    permission_mode: Option<PermissionMode>,
    resume: Option<String>,
    preferred: Option<String>,
    chat: Option<Conversation>,
    turn: Option<Turn>,
    done: Option<oneshot::Receiver<Conversation>>,
    items: Vec<Item>,
    assistant: Option<usize>,
    input: String,
    cursor: usize,
    scroll: u16,
    follow: bool,
    tick: usize,
    started: Option<Instant>,
    cost: f64,
    perm: Option<(CanUseToolRequest, oneshot::Sender<ToolDecision>)>,
    quit: bool,
    expand_tools: bool,
    subagents: Vec<Subagent>,
}

struct Subagent {
    id: String,
    title: String,
    activity: Vec<String>,
    text: String,
    done: bool,
}

impl App {
    fn options(&self, resume: Option<String>, continue_conversation: bool) -> SessionOptions {
        let ui_tx = self.ui_tx.clone();
        SessionOptions {
            cwd: std::env::current_dir().ok(),
            model: self.model.clone(),
            permission_mode: self.permission_mode,
            continue_conversation: continue_conversation && resume.is_none(),
            resume,
            include_partial: true,
            can_use_tool: Some(CanUseTool::new(move |req| {
                let ui_tx = ui_tx.clone();
                async move {
                    let (tx, rx) = oneshot::channel();
                    if ui_tx.send(UiEvent::Perm(req, tx)).is_err() {
                        return ToolDecision::deny("the UI is gone");
                    }
                    rx.await.unwrap_or_else(|_| ToolDecision::deny("the UI closed the prompt"))
                }
            })),
            env: forwarded_env(),
            ..Default::default()
        }
    }

    fn build_manager(accounts: &[Account], options: SessionOptions) -> Result<AccountManager, String> {
        let manager = AccountManager::new(options);
        for a in accounts {
            manager
                .add(AccountConfig::new(a.id.clone(), a.name.clone(), a.token.clone()))
                .map_err(|e| format!("account {}: {e}", a.id))?;
        }
        Ok(manager)
    }

    fn spawn_pool_events(&self) {
        let mut events = self.manager.subscribe();
        let ui_tx = self.ui_tx.clone();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(PoolEvent::RateLimited { account, until: t }) => {
                        let _ = ui_tx.send(UiEvent::Pool(format!("account {account} rate limited for {}", until(t))));
                    }
                    Ok(PoolEvent::Switched { from, to, .. }) => {
                        let _ = ui_tx.send(UiEvent::Pool(format!("conversation moved {from} → {to}")));
                    }
                    Ok(PoolEvent::Shutdown) | Err(RecvError::Closed) => break,
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                }
            }
        });
    }

    fn push(&mut self, item: Item) {
        self.assistant = None;
        self.items.push(item);
        self.follow = true;
    }

    fn ensure_subagent(&mut self, id: String, title: String) -> usize {
        if let Some(i) = self.subagents.iter().position(|s| s.id == id) {
            return i;
        }
        self.subagents.push(Subagent { id, title, activity: Vec::new(), text: String::new(), done: false });
        self.follow = true;
        self.subagents.len() - 1
    }

    fn on_subagent(&mut self, parent: String, event: AgentEvent) {
        let idx = self.ensure_subagent(parent, "agent".to_owned());
        let sub = &mut self.subagents[idx];
        match event {
            AgentEvent::Text(t) => sub.text.push_str(&t),
            AgentEvent::ToolUse { name, input, .. } if name != "SubagentHandback" => {
                if !sub.text.trim().is_empty() {
                    sub.activity.push(format!("“{}”", truncate(sub.text.trim(), 90)));
                    sub.text.clear();
                }
                sub.activity.push(format!("● {name} {}", summary(&input, 70)));
            }
            AgentEvent::Done(_) => {
                if !sub.text.trim().is_empty() {
                    sub.activity.push(format!("“{}”", truncate(sub.text.trim(), 90)));
                    sub.text.clear();
                }
                sub.done = true;
            }
            AgentEvent::Error(e) => {
                sub.activity.push(format!("✗ {}", truncate(&e.message, 90)));
                sub.done = true;
            }
            _ => {}
        }
        if sub.activity.len() > 14 {
            let drop = sub.activity.len() - 14;
            sub.activity.drain(0..drop);
        }
        self.follow = true;
    }

    fn finish_tool(&mut self, id: &str, is_error: bool, preview: String) {
        for item in self.items.iter_mut().rev() {
            if let Item::Tool { id: tid, status, result, .. } = item {
                if tid == id {
                    *status = if is_error { ToolStatus::Error } else { ToolStatus::Ok };
                    *result = (!preview.trim().is_empty()).then_some(preview);
                    return;
                }
            }
        }
    }

    fn on_agent(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Text(text) => match self.assistant {
                Some(i) if matches!(self.items.get(i), Some(Item::Assistant(_))) => {
                    if let Item::Assistant(buf) = &mut self.items[i] {
                        buf.push_str(&text);
                    }
                }
                _ => {
                    self.items.push(Item::Assistant(text));
                    self.assistant = Some(self.items.len() - 1);
                }
            },
            AgentEvent::Thinking(text) if !text.trim().is_empty() => self.push(Item::Thinking(text)),
            AgentEvent::ToolUse { id, name, input, .. } => {
                if name == "Agent" || name == "Task" {
                    self.ensure_subagent(id, summary(&input, 80));
                } else {
                    self.push(Item::Tool {
                        id,
                        name,
                        summary: summary(&input, 200),
                        status: ToolStatus::Running,
                        result: None,
                    });
                }
            }
            AgentEvent::ToolResult { tool_use_id, content, is_error, structured } => {
                if let Some(sub) = self.subagents.iter_mut().find(|s| s.id == tool_use_id) {
                    sub.done = true;
                    let rep = tool_preview(&content, &structured);
                    let rep = rep.trim();
                    if !rep.is_empty() && !rep.contains("report was delivered") {
                        sub.activity.push(format!("→ {}", truncate(rep, 240)));
                    }
                } else {
                    self.finish_tool(&tool_use_id, is_error, tool_preview(&content, &structured));
                }
                self.follow = true;
            }
            AgentEvent::System { subtype, data } if subtype == "init" => {
                if let Some(id) = data["session_id"].as_str() {
                    self.resume = Some(id.to_owned());
                }
            }
            AgentEvent::ModelFallback { from, to, .. } => self.push(Item::Note(format!("model {from} → {to}"))),
            AgentEvent::System { subtype, data }
                if subtype.contains("hook") || subtype == "permission_denied" || subtype == "api_retry" =>
            {
                let detail = ["reason", "message", "systemMessage"]
                    .iter()
                    .find_map(|k| data.get(*k).and_then(Value::as_str))
                    .unwrap_or("");
                let note = if detail.is_empty() { subtype.clone() } else { format!("{subtype}: {detail}") };
                self.push(Item::Note(note));
            }
            AgentEvent::Error(e) => self.push(Item::Error(format!("{}", e.message))),
            AgentEvent::Subagent { parent_tool_use_id, event } => {
                self.on_subagent(parent_tool_use_id, *event);
            }
            AgentEvent::Compacted { trigger, .. } => self.push(Item::Note(format!("context compacted ({trigger})"))),
            _ => {}
        }
        self.follow = true;
    }

    async fn submit(&mut self) {
        let text = std::mem::take(&mut self.input).trim().to_owned();
        self.cursor = 0;
        if text.is_empty() {
            return;
        }
        match text.splitn(2, ' ').collect::<Vec<_>>().as_slice() {
            ["/exit" | "/quit"] => self.quit = true,
            ["/help"] => self.push(Item::Note(HELP.join("\n"))),
            ["/accounts"] => self.show_accounts(),
            ["/switch", id] => self.switch(id.trim()).await,
            ["/usage", id] => match self.manager.check(id.trim()).await {
                Ok(usage) => self.push(Item::Note(serde_json::to_string_pretty(&usage).unwrap_or_default())),
                Err(e) => self.push(Item::Error(format!("usage failed: {e}"))),
            },
            _ => {
                self.push(Item::User(text.clone()));
                self.start_turn(text);
            }
        }
    }

    fn start_turn(&mut self, text: String) {
        let Some(mut conv) = self.chat.take() else {
            self.push(Item::Error("conversation is not ready".into()));
            return;
        };
        let ui_tx = self.ui_tx.clone();
        let (done_tx, done_rx) = oneshot::channel();
        self.started = Some(Instant::now());
        self.assistant = None;
        self.turn = Some(Box::pin(async move {
            let result = conv.prompt_with(&text, move |ev| drop(ui_tx.send(UiEvent::Agent(ev.clone())))).await;
            let _ = done_tx.send(conv);
            result
        }));
        self.done = Some(done_rx);
    }

    fn finish_turn(&mut self, outcome: Result<TurnResult, PoolError>) {
        if let Some(mut done) = self.done.take() {
            if let Ok(conv) = done.try_recv() {
                self.preferred = conv.account_id().map(str::to_owned).or_else(|| self.preferred.take());
                self.chat = Some(conv);
            }
        }
        self.turn = None;
        self.started = None;
        self.assistant = None;
        match outcome {
            Ok(result) => {
                if let Some(id) = result.session_id {
                    self.resume = Some(id);
                }
                if let Some(c) = result.total_cost_usd {
                    self.cost += c;
                }
            }
            Err(PoolError::Interrupted | PoolError::Cli | PoolError::Switch) => {
                self.push(Item::Error("conversation interrupted — rebuilt, resumed".into()));
                self.rebuild();
            }
            Err(e) => self.push(Item::Error(e.to_string())),
        }
    }

    fn rebuild(&mut self) {
        self.turn = None;
        self.done = None;
        self.chat = None;
        self.started = None;
        let options = self.options(self.resume.clone(), false);
        match Self::build_manager(&self.accounts, options) {
            Ok(manager) => {
                self.manager = manager;
                self.spawn_pool_events();
                self.chat = Some(self.manager.conversation(self.preferred.as_deref()));
            }
            Err(e) => self.push(Item::Error(format!("rebuild failed: {e}"))),
        }
    }

    fn cancel(&mut self) {
        if self.turn.is_some() {
            self.push(Item::Note("interrupted".into()));
            self.rebuild();
        }
    }

    fn show_accounts(&mut self) {
        let current = self.chat.as_ref().and_then(|c| c.account_id().map(str::to_owned)).or_else(|| self.preferred.clone());
        let mut out = String::new();
        for s in self.manager.list() {
            let marker = if Some(&s.id) == current.as_ref() { "*" } else { " " };
            let state = match (s.enabled, s.cooldown_until.filter(|t| *t > SystemTime::now())) {
                (false, _) => "disabled".to_owned(),
                (true, Some(t)) => format!("cooldown {}", until(t)),
                (true, None) => format!("{:?}", s.health).to_lowercase(),
            };
            let quota: Vec<String> = s
                .quota
                .iter()
                .map(|(w, q)| format!("{w} {}", q.utilization.map_or("?".into(), |u| format!("{:.0}%", u * 100.0))))
                .collect();
            out.push_str(&format!(
                "{marker} {} ({}) {state} · ok {} fail {} rl {} · in {} out {} tok{}\n",
                s.id,
                s.name,
                s.succeeded,
                s.failed,
                s.rate_limits,
                s.input_tokens,
                s.output_tokens,
                if quota.is_empty() { String::new() } else { format!(" · {}", quota.join(", ")) }
            ));
        }
        self.push(Item::Note(out.trim_end().to_owned()));
    }

    async fn switch(&mut self, id: &str) {
        let Some(chat) = self.chat.as_mut() else {
            self.push(Item::Error("busy".into()));
            return;
        };
        match chat.switch_to(id).await {
            Ok(()) => {
                self.preferred = Some(id.to_owned());
                self.push(Item::Note(format!("now on {id}")));
            }
            Err(e) => self.push(Item::Error(format!("switch failed: {e}"))),
        }
    }

    fn answer_perm(&mut self, decision: ToolDecision) {
        if let Some((_, tx)) = self.perm.take() {
            let _ = tx.send(decision);
        }
    }

    fn insert(&mut self, c: char) {
        let byte = self.byte(self.cursor);
        self.input.insert(byte, c);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            let start = self.byte(self.cursor - 1);
            let end = self.byte(self.cursor);
            self.input.replace_range(start..end, "");
            self.cursor -= 1;
        }
    }

    fn byte(&self, char_idx: usize) -> usize {
        self.input.char_indices().nth(char_idx).map(|(b, _)| b).unwrap_or(self.input.len())
    }

    fn chars(&self) -> usize {
        self.input.chars().count()
    }
}

// ── rendering ───────────────────────────────────────────────────────────────

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let input_rows = (app.input.split('\n').count() as u16).max(1).min(f.area().height / 3) + 2;
    let areas = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(input_rows),
        Constraint::Length(1),
    ])
    .split(f.area());
    let body = areas[0];
    if f.area().width >= 100 && !app.subagents.is_empty() {
        let cols = Layout::horizontal([Constraint::Min(1), Constraint::Length(44)]).split(body);
        draw_transcript(f, app, cols[0]);
        draw_sidebar(f, app, cols[1]);
    } else {
        draw_transcript(f, app, body);
    }
    draw_input(f, app, areas[2]);
    draw_status(f, app, areas[3]);
    if app.perm.is_some() {
        draw_perm(f, app);
    }
}

fn draw_transcript(f: &mut ratatui::Frame, app: &mut App, area: Rect) {
    // No border around the transcript — just breathing room. The measure is
    // capped and centered so prose wraps at a readable width on any terminal.
    let (x, content_w) = column(area);
    let content = Rect { x, y: area.y + 1, width: content_w, height: area.height.saturating_sub(1) };

    let expand = app.expand_tools;
    let mut lines: Vec<Line> = Vec::new();
    let mut first = true;
    for item in &app.items {
        let mut rendered = item.lines(expand);
        while rendered.last().is_some_and(|l| line_width(l) == 0) {
            rendered.pop();
        }
        if rendered.is_empty() {
            continue;
        }
        // A user message opens a new turn: give it extra air above, and keep
        // the assistant's reply indented under it so question and answer read
        // as two columns instead of one flat wall.
        let is_user = matches!(item, Item::User(_));
        if !first {
            lines.push(Line::raw(""));
            if is_user {
                lines.push(Line::raw(""));
            }
        }
        first = false;
        if is_user {
            lines.extend(rendered);
        } else {
            for mut l in rendered {
                l.spans.insert(0, Span::raw("  "));
                lines.push(l);
            }
        }
    }
    let total: u16 = lines.iter().map(|l| rows(l, content_w)).sum();
    let view = content.height;
    if total <= view {
        // Bottom-align a short transcript so it sits just above the input.
        app.scroll = 0;
        let pad = view - total;
        let mut padded = vec![Line::raw(""); pad as usize];
        padded.extend(lines);
        lines = padded;
    } else {
        let max = total.saturating_sub(view);
        app.scroll = if app.follow { max } else { app.scroll.min(max) };
    }
    let para = Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((app.scroll, 0));
    f.render_widget(para, content);
}

fn draw_sidebar(f: &mut ratatui::Frame, app: &App, area: Rect) {
    let dim = Style::new().fg(DIM);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(BORDER))
        .padding(Padding::horizontal(1))
        .title(Span::styled(" Agents ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut lines: Vec<Line> = Vec::new();
    for sub in &app.subagents {
        let (glyph, gcol) = if sub.done { ("✓", OKC) } else { ("▸", ACCENT) };
        lines.push(Line::from(vec![
            Span::styled(format!("{glyph} "), Style::new().fg(gcol)),
            Span::styled(truncate(&sub.title, 38), Style::new().fg(FG).add_modifier(Modifier::BOLD)),
        ]));
        for a in &sub.activity {
            lines.push(Line::from(Span::styled(format!("  {a}"), dim)));
        }
        if !sub.text.trim().is_empty() {
            lines.push(Line::from(Span::styled(format!("  {}", truncate(sub.text.trim(), 160)), dim)));
        }
        lines.push(Line::raw(""));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn draw_input(f: &mut ratatui::Frame, app: &App, full: Rect) {
    let (x, w) = column(full);
    let area = Rect { x, y: full.y, width: w, height: full.height };
    let running = app.turn.is_some();
    let border = if running { BORDER } else { ACCENT };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .padding(Padding::horizontal(1));
    let glyph_style = Style::new().fg(if running { DIM } else { ACCENT }).add_modifier(Modifier::BOLD);
    let para = if app.input.is_empty() && !running {
        Paragraph::new(Line::from(vec![
            Span::styled("❯ ", glyph_style),
            Span::styled("Ask anything — Enter to send, /help for commands", Style::new().fg(DIM)),
        ]))
    } else {
        let text = app.input.replace('\n', "\n  ");
        Paragraph::new(Line::from(vec![Span::styled("❯ ", glyph_style), Span::styled(text, Style::new().fg(FG))]))
            .wrap(Wrap { trim: false })
    };
    f.render_widget(para.block(block), area);
    if !running {
        // Text starts after the border, the padding and the "❯ " glyph on the
        // first row; wrapped continuation lines carry a two-space indent.
        let before = &app.input[..app.byte(app.cursor)];
        let last = before.rsplit('\n').next().unwrap_or("");
        let row = before.matches('\n').count() as u16;
        let col = last.chars().count() as u16 + if row == 0 { 0 } else { 2 };
        f.set_cursor_position((area.x + 4 + col, area.y + 1 + row));
    }
}

fn draw_status(f: &mut ratatui::Frame, app: &App, full: Rect) {
    let (x, w) = column(full);
    let area = Rect { x, y: full.y, width: w, height: full.height };
    let dim = Style::new().fg(DIM);
    let current =
        app.chat.as_ref().and_then(|c| c.account_id().map(str::to_owned)).or_else(|| app.preferred.clone());
    let acct = app.manager.list().into_iter().find(|s| Some(&s.id) == current.as_ref());

    let mut left = vec![Span::raw("  ")];
    if let Some(s) = acct {
        left.push(Span::styled(s.id.clone(), Style::new().fg(ACCENT)));
        left.push(Span::styled(format!(" {}", format!("{:?}", s.health).to_lowercase()), dim));
        if let Some(u) = s.quota.values().find_map(|q| q.utilization) {
            left.push(Span::styled(format!("  {:.0}%", u * 100.0), dim));
        }
    }
    if let Some(m) = &app.model {
        left.push(Span::styled(format!("  {m}"), dim));
    }

    let right = if let Some(start) = app.started {
        vec![
            Span::styled(format!("{} ", SPINNER[app.tick % SPINNER.len()]), Style::new().fg(ACCENT)),
            Span::styled(format!("{}s", start.elapsed().as_secs()), dim),
            Span::styled(format!("   ${:.4}  ", app.cost), dim),
        ]
    } else {
        vec![Span::styled(format!("${:.4}  ", app.cost), dim)]
    };

    let used: usize = left.iter().chain(&right).map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(used);
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_perm(f: &mut ratatui::Frame, app: &App) {
    let Some((req, _)) = &app.perm else { return };
    let area = f.area();
    let w = area.width.saturating_sub(8).min(80);
    let h = 9;
    let rect = Rect { x: (area.width - w) / 2, y: area.height.saturating_sub(h) / 2, width: w, height: h };
    f.render_widget(Clear, rect);
    let title = req.title.clone().unwrap_or_else(|| format!("{} wants to run", req.tool_name));
    let allow_always = req.suppress_always_allow_rule != Some(true)
        && req.permission_suggestions.as_ref().is_some_and(|s| !s.is_empty());
    let mut lines = vec![
        Line::from(Span::styled(title, Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD))),
        Line::raw(summary(&req.input, (w as usize).saturating_sub(4))),
        Line::raw(""),
    ];
    if let Some(reason) = &req.decision_reason {
        lines.push(Line::from(Span::styled(truncate(reason, w as usize - 4), Style::new().fg(Color::DarkGray))));
    }
    let keys = if allow_always { "[y]es  [a]lways  [n]o" } else { "[y]es  [n]o" };
    lines.push(Line::from(Span::styled(keys, Style::new().fg(Color::Cyan))));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(Color::Yellow))
        .padding(Padding::uniform(1));
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), rect);
}

// ── main loop ───────────────────────────────────────────────────────────────

fn setup_terminal() -> io::Result<Term> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    Terminal::new(CrosstermBackend::new(stdout))
}

fn restore_terminal(term: &mut Term) {
    let _ = disable_raw_mode();
    let _ = execute!(term.backend_mut(), LeaveAlternateScreen, DisableMouseCapture);
    let _ = term.show_cursor();
}

fn spawn_input(tx: mpsc::UnboundedSender<Event>) {
    std::thread::spawn(move || {
        loop {
            match event::poll(Duration::from_millis(200)) {
                Ok(true) => match event::read() {
                    Ok(ev) => {
                        if tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("my-claude: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let args = parse_args()?;
    let accounts = load_accounts()?;
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

    let mut app = App {
        model: args.model.clone(),
        permission_mode: args.permission_mode.or(Some(PermissionMode::Default)),
        resume: args.resume.clone(),
        preferred: args.account.clone(),
        chat: None,
        turn: None,
        done: None,
        items: Vec::new(),
        assistant: None,
        input: String::new(),
        cursor: 0,
        scroll: 0,
        follow: true,
        tick: 0,
        started: None,
        cost: 0.0,
        perm: None,
        quit: false,
        expand_tools: false,
        subagents: Vec::new(),
        accounts,
        ui_tx: ui_tx.clone(),
        manager: AccountManager::new(SessionOptions::default()),
    };
    let options = app.options(args.resume.clone(), args.continue_conversation);
    app.manager = App::build_manager(&app.accounts, options)?;
    app.spawn_pool_events();
    app.chat = Some(app.manager.conversation(app.preferred.as_deref()));

    let ids: Vec<&str> = app.accounts.iter().map(|a| a.id.as_str()).collect();
    app.items.push(Item::Note(format!(
        "accounts: {} · {}\n/help for commands",
        ids.join(", "),
        std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default()
    )));

    let mut term = setup_terminal().map_err(|e| format!("terminal: {e}"))?;
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    spawn_input(input_tx);
    if let Some(prompt) = args.prompt.clone() {
        app.input = prompt;
        app.cursor = app.chars();
        app.submit().await;
    }

    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    let result = loop {
        if let Err(e) = term.draw(|f| draw(f, &mut app)) {
            break Err(format!("draw: {e}"));
        }
        if app.quit {
            break Ok(());
        }
        tokio::select! {
            biased;
            Some(ev) = input_rx.recv() => handle_input(&mut app, ev).await,
            Some(ui) = ui_rx.recv() => match ui {
                UiEvent::Agent(event) => app.on_agent(event),
                UiEvent::Pool(note) => app.push(Item::Note(note)),
                UiEvent::Perm(req, tx) => {
                    if app.perm.is_none() { app.perm = Some((req, tx)); }
                    else { let _ = tx.send(ToolDecision::deny("another prompt is open")); }
                }
            },
            outcome = poll_turn(&mut app.turn), if app.turn.is_some() => app.finish_turn(outcome),
            _ = ticker.tick() => app.tick = app.tick.wrapping_add(1),
        }
    };

    restore_terminal(&mut term);
    app.manager.shutdown().await;
    result
}

async fn poll_turn(turn: &mut Option<Turn>) -> Result<TurnResult, PoolError> {
    match turn.as_mut() {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

async fn handle_input(app: &mut App, ev: Event) {
    match ev {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            if app.perm.is_some() {
                let allow_always = app.perm.as_ref().is_some_and(|(r, _)| {
                    r.suppress_always_allow_rule != Some(true)
                        && r.permission_suggestions.as_ref().is_some_and(|s| !s.is_empty())
                });
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => app.answer_perm(ToolDecision::allow()),
                    KeyCode::Char('a') | KeyCode::Char('A') if allow_always => {
                        let updates =
                            app.perm.as_ref().and_then(|(r, _)| r.permission_suggestions.clone()).unwrap_or_default();
                        app.answer_perm(ToolDecision::allow_and_remember(updates));
                    }
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        app.answer_perm(ToolDecision::deny("The user denied this tool call."));
                    }
                    _ => {}
                }
                return;
            }
            match key.code {
                KeyCode::Char('c') if ctrl => {
                    if app.turn.is_some() {
                        app.cancel();
                    } else if app.input.is_empty() {
                        app.quit = true;
                    } else {
                        app.input.clear();
                        app.cursor = 0;
                    }
                }
                KeyCode::Char('o') if ctrl => app.expand_tools = !app.expand_tools,
                KeyCode::Esc => app.cancel(),
                KeyCode::Enter if alt => app.insert('\n'),
                KeyCode::Enter => {
                    if app.turn.is_none() {
                        app.submit().await;
                    }
                }
                KeyCode::Backspace => app.backspace(),
                KeyCode::Left => app.cursor = app.cursor.saturating_sub(1),
                KeyCode::Right => app.cursor = (app.cursor + 1).min(app.chars()),
                KeyCode::Home => app.cursor = 0,
                KeyCode::End => app.cursor = app.chars(),
                KeyCode::PageUp => {
                    app.follow = false;
                    app.scroll = app.scroll.saturating_sub(8);
                }
                KeyCode::PageDown => app.scroll = app.scroll.saturating_add(8),
                KeyCode::Char(c) if !ctrl => app.insert(c),
                _ => {}
            }
        }
        Event::Mouse(m) => match m.kind {
            MouseEventKind::ScrollUp => {
                app.follow = false;
                app.scroll = app.scroll.saturating_sub(3);
            }
            MouseEventKind::ScrollDown => app.scroll = app.scroll.saturating_add(3),
            _ => {}
        },
        _ => {}
    }
}
