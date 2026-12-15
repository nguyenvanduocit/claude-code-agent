//! Show messages other Claude Code sessions send, and decide the ones the
//! CLI holds (here: deliver them all).
//!
//! Run: cargo run --example peer_messages
//! Then, from another session, `SendMessage` to this one (see its name in
//! `ListAgents`). Stops after the first turn a peer message starts.
use claude_code_agent::{
    Agent, AgentEvent, HoldDecision, HoldState, Initialize, PeerDelivery, Session, SessionOptions,
};
use tokio_stream::StreamExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let socket = std::env::temp_dir().join(format!("peer-example-{}.sock", std::process::id()));
    let opts = SessionOptions { messaging_socket_path: Some(socket.clone()), ..Default::default() };
    let session = Session::spawn(opts, Initialize::default()).await?;
    let agent = Agent::new(session.clone());
    let mut events = agent.watch();
    session.set_peer_delivery(&PeerDelivery { shows_held_messages: Some(true), ..Default::default() }).await?;
    // The CLI opens its socket with the first turn.
    let mut hello = agent.prompt("Reply with one word.").await?;
    while let Some(ev) = hello.next().await {
        if matches!(ev, AgentEvent::Done(_) | AgentEvent::Error(_)) {
            break;
        }
    }
    println!("send to uds:{}", socket.display());

    while let Some(ev) = events.next().await {
        match ev {
            AgentEvent::PeerMessageHold(h) if h.state == HoldState::Held => {
                println!("held ({:?}) from {}", h.cause, h.from);
                if let Some(id) = &h.hold_id {
                    let reply = session.decide_held_peer_message(id, HoldDecision::Deliver, None).await?;
                    println!("decided: {:?}", reply.outcome);
                }
            }
            AgentEvent::PeerMessageHold(h) => println!("hold {:?}", h.state),
            AgentEvent::IncomingPrompt(p) => match &p.peer {
                Some(peer) => println!("{} ({:?}): {}", peer.from_name.as_deref().unwrap_or(&peer.from), peer.from_mode, peer.body),
                None => println!("started by {:?}: {}", p.wakeup_source, p.content),
            },
            AgentEvent::Done(r) if r.origin.is_some() => break,
            AgentEvent::Error(e) if e.result.as_ref().is_some_and(|r| r.origin.is_some()) => break,
            _ => {}
        }
    }
    session.close().await;
    Ok(())
}
