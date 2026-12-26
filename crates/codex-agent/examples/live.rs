//! Talk to Codex about this directory, with the microphone and speaker of this
//! machine: `cargo run -p codex-agent --example live`. Enter hangs up.
//!
//! Codex may only read here: a request that was heard wrongly changes nothing.
//! Uses the ChatGPT login of `codex` and its plan's Codex budget, by the minute.

use std::path::Path;
use std::time::Duration;

use codex_agent::protocol::{AskForApproval, SandboxMode, ThreadStartParams};
use codex_agent::{LiveEvent, LocalVoice, Server, ServerOptions, Speaker};
use tokio::io::AsyncBufReadExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (server, _events) = Server::spawn(ServerOptions::default()).await?;
    let mut params = ThreadStartParams::new();
    params.sandbox = SandboxMode::ReadOnly.into();
    // Asked for more, the server's default handler declines.
    params.approval_policy = AskForApproval::OnRequest.into();
    let thread = server.start_thread(params).await?;
    anyhow::ensure!(thread.mismatches().is_empty(), "not read-only: {:?}", thread.mismatches());
    let (mut voice, offer) = LocalVoice::start(Path::new("codex")).await?;
    let mut live = thread.start_live(offer).await?;
    voice.connect(live.answer_sdp()).await?;
    println!("Talk. Enter hangs up.");

    let mut enter = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut look = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            event = live.next() => match event {
                Some(Ok(LiveEvent::Said { speaker: Speaker::User, text })) => println!("you:   {text}"),
                Some(Ok(LiveEvent::Said { speaker: Speaker::Assistant, text })) => println!("codex: {text}"),
                Some(Ok(LiveEvent::Asked { text })) => println!("  working on: {text}"),
                Some(Ok(LiveEvent::Ended { reason })) => {
                    println!("ended: {}", reason.unwrap_or_default());
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => eprintln!("{error}"),
                None => break,
            },
            _ = look.tick() => { voice.levels().await?; }
            _ = enter.next_line() => break,
        }
    }
    voice.close().await?;
    // Said here as well, so that the hang-up is out before the server closes.
    live.control().stop().await?;
    server.close().await;
    Ok(())
}
