//! Read-only local monitoring. No prompts, model output or control endpoints.
use super::*;
use axum::{Json, Router as App, response::Html, routing::get};
use std::net::SocketAddr;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

/// A loopback-only HTTP server. Dropping this handle requests shutdown.
pub struct Dashboard {
    /// Bound address, including a system-selected port if requested.
    pub address: SocketAddr,
    stop: oneshot::Sender<()>,
    server: JoinHandle<std::io::Result<()>>,
}
impl Dashboard {
    /// Stop accepting connections and drain outstanding HTTP requests.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.stop.send(());
        self.server.await.map_err(|_| Error::Io)??;
        Ok(())
    }
}
impl Runtime {
    /// Serve the live overview at / and the same redacted data at /metrics.
    /// Only loopback addresses are accepted. Local processes can read this data.
    pub async fn dashboard(&self, address: SocketAddr) -> Result<Dashboard> {
        if !address.ip().is_loopback() {
            return Err(Error::Invalid);
        }
        let socket = TcpListener::bind(address).await?;
        let address = socket.local_addr()?;
        let runtime = self.clone();
        let app = App::new().route("/", get(|| async { Html(include_str!("dashboard.html")) })).route(
            "/metrics",
            get(move || {
                let rt = runtime.clone();
                async move {
                    let mut recent = rt.history().await.unwrap_or_default();
                    recent.reverse();
                    recent.truncate(25);
                    Json(serde_json::json!({"metrics":rt.metrics(),"recent":recent}))
                }
            }),
        );
        let (stop, rx) = oneshot::channel();
        let mut stopped = self.stop_signal();
        let server = tokio::spawn(async move {
            axum::serve(socket, app)
                .with_graceful_shutdown(async move {
                    tokio::select! {_=rx=>{},_=stopped.wait_for(Option::is_some)=>{}}
                })
                .await
        });
        Ok(Dashboard { address, stop, server })
    }
}
