//! Talk to Claude while it works: a quick reply to a message that waits behind
//! the running turn, and a side question answered beside the conversation.
//!
//! Run: cargo run --example quick_reply
//! `CLAUDE_BIN` picks the CLI; quick replies need one that supports `quick_reply_v1`.
use std::time::Duration;

use claude_code_agent::{
    Agent, AgentEvent, Initialize, PermissionMode, Priority, Session, SessionOptions, SideQuestion, UserMessage,
};
use tokio_stream::StreamExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opts = SessionOptions {
        binary: std::env::var_os("CLAUDE_BIN").map_or_else(|| "claude".into(), Into::into),
        model: Some("haiku".into()),
        permission_mode: Some(PermissionMode::BypassPermissions),
        ..Default::default()
    };
    let session = Session::spawn(opts, Initialize::default()).await?;
    let agent = Agent::new(session.clone());
    println!(
        "quick_reply_v1: {}, side_question_hooks_v1: {}",
        session.supports("quick_reply_v1"),
        session.supports("side_question_hooks_v1")
    );

    let mut work = agent.prompt("Run the shell command `sleep 20` with Bash, then reply with the word done.").await?;
    tokio::time::sleep(Duration::from_secs(8)).await;

    let answer = session.side_question(&SideQuestion::new("How is it going?")).await?;
    println!("[side answer] {answer:?}");

    let message = UserMessage::text("How is it going? After that, tell me today's date.").with_priority(Priority::Next);
    let message = if session.supports("quick_reply_v1") { message.with_quick_reply() } else { message };
    let mut asked = agent.prompt_message(message).await?;

    for (name, stream) in [("work", &mut work), ("asked", &mut asked)] {
        while let Some(ev) = stream.next().await {
            match ev {
                AgentEvent::QuickReply(q) => println!("[{name}] [quick reply to {}] {}", q.message_uuid, q.text),
                AgentEvent::Text(t) => println!("[{name}] {t}"),
                AgentEvent::Done(_) => break,
                AgentEvent::Error(e) => {
                    println!("[{name}] [error] {e}");
                    break;
                }
                _ => {}
            }
        }
    }
    session.close().await;
    Ok(())
}
