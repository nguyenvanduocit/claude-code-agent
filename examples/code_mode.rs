//! Detect native Code Mode with `cargo run --example code_mode`.
use claude_code_agent::{Agent, AgentEvent, Initialize, Session, SessionOptions};
use tokio_stream::StreamExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let session = Session::spawn(SessionOptions::default(), Initialize::default()).await?;
    let agent = Agent::new(session.clone());
    let mut stream = agent.prompt("Compute 6 * 7. Use REPL if available.").await?;
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::Text(text) => println!("{text}"),
            AgentEvent::Error(error) => eprintln!("{error}"),
            _ => {}
        }
    }
    println!("Native Code Mode = {:?}", session.code_mode_active());
    session.close().await;
    Ok(())
}
