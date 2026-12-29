//! Read the feature catalog without starting a model turn.
//! cargo run -p codex-agent --example features -- shell_tool multi_agent
use codex_agent::protocol::{ExperimentalFeatureListParams, methods::ExperimentalFeatureList};
use codex_agent::wire::Nullable;
use codex_agent::{Server, ServerOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let names: Vec<_> = std::env::args().skip(1).collect();
    let mut params = ExperimentalFeatureListParams::new();
    params.compact = Nullable::Value(true);
    if !names.is_empty() {
        params.names = Nullable::Value(names);
    }
    let (server, _events) = Server::spawn(ServerOptions::default()).await?;
    loop {
        let page = server
            .call::<ExperimentalFeatureList>(params.clone())
            .await?;
        // Older servers can return the full catalog even for compact requests.
        if let Some(rows) = page.states {
            for row in rows {
                println!("{}", serde_json::to_string(&row)?);
            }
        } else {
            for row in page.data {
                println!("{}", serde_json::to_string(&row)?);
            }
        }
        if page.next_cursor.value().is_none() {
            break;
        }
        params.cursor = page.next_cursor;
    }
    server.close().await;
    Ok(())
}
