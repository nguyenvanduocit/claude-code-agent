//! A Claude Code transcript (`~/.claude/projects/<dir>/<session id>.jsonl`):
//! the conversation a session keeps on disk, read back as the events its live
//! stream produced, so a host can show a conversation it did not run.

use serde::Deserialize as _;
use serde_json::Value;

use crate::agent::{to_events, AgentEvent};
use crate::protocol::InboundMessage;

/// What one transcript line shows.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Entry {
    /// A prompt a turn started on: the person's, or one Claude Code sent
    /// itself (a finished background task, a peer message).
    Prompt {
        /// The line's `uuid`.
        uuid: Option<String>,
        /// The prompt's text.
        text: String,
        /// `origin.kind` of a prompt Claude Code sent itself, as
        /// `ResultMessage::origin` names it (`"task-notification"`); `None`
        /// for the person's.
        origin: Option<String>,
    },
    /// An event the live stream produced for this line: text, thinking, a
    /// tool call or result, or the `Message` marker after an assistant line.
    Event(Box<AgentEvent>),
}

/// The entries one transcript line stands for. Lines that are not messages
/// (hooks, queue operations, compaction records), subagent lines (`isSidechain`), and
/// prompts Claude Code wrote itself (`isMeta`, slash-command echoes,
/// compaction summaries) give none.
#[must_use]
pub fn entries(line: &str) -> Vec<Entry> {
    read(line, false)
}

/// The entries one line of a subagent's own transcript stands for
/// (`<session id>/subagents/**/agent-<agent id>.jsonl`, written for a
/// workflow's agents, which the live stream does not carry). As [`entries`],
/// with the subagent's lines, all `isSidechain`, kept.
#[must_use]
pub fn agent_entries(line: &str) -> Vec<Entry> {
    read(line, true)
}

fn read(line: &str, sidechain: bool) -> Vec<Entry> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return vec![];
    };
    if !matches!(v["type"].as_str(), Some("user" | "assistant" | "tool_use_summary"))
        || (v["isSidechain"] == true) != sidechain
    {
        return vec![];
    }
    let Ok(msg) = InboundMessage::deserialize(&v) else {
        return vec![];
    };
    if let InboundMessage::User(u) = &msg
        && u.tool_results().is_empty()
    {
        let text = u.text();
        let written_by_claude_code = v["isMeta"] == true
            || v["isCompactSummary"] == true
            || text.starts_with("<command-")
            || text.starts_with("<local-command-");
        return if written_by_claude_code || text.trim().is_empty() {
            vec![]
        } else {
            let origin = v["origin"]["kind"].as_str().map(str::to_owned);
            vec![Entry::Prompt { uuid: u.uuid.clone(), text, origin }]
        };
    }
    to_events(&msg).into_iter().map(|e| Entry::Event(Box::new(e))).collect()
}
