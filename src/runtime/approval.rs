use super::*;
use crate::{CanUseTool, CanUseToolRequest, ToolDecision};
use tokio::sync::{mpsc, oneshot};

/// A pending human decision. Dropping it denies the request.
pub struct Approval {
    /// Host-defined action name.
    pub action: String,
    /// Details for the reviewing operator. May be sensitive.
    pub details: serde_json::Value,
    reply: oneshot::Sender<bool>,
}
impl Approval {
    /// True if the originating task was cancelled or timed out.
    pub fn expired(&self) -> bool {
        self.reply.is_closed()
    }
    /// Complete the decision once. False means it already expired.
    pub fn decide(self, allow: bool) -> bool {
        self.reply.send(allow).is_ok()
    }
}
/// Bounded human review queue. Queue time counts against the deadline.
#[derive(Clone)]
pub struct ApprovalQueue {
    tx: mpsc::Sender<Approval>,
    timeout: Duration,
}
impl ApprovalQueue {
    /// Separate operator receiver from the cloneable client.
    pub fn new(capacity: usize, timeout: Duration) -> Result<(Self, mpsc::Receiver<Approval>)> {
        if capacity == 0 || capacity > tokio::sync::Semaphore::MAX_PERMITS || timeout.is_zero() {
            return Err(Error::Invalid);
        }
        let (tx, rx) = mpsc::channel(capacity);
        Ok((Self { tx, timeout }, rx))
    }
    /// Wait for a positive decision. Disconnect and expiration fail closed.
    pub async fn ask(&self, action: impl Into<String>, details: serde_json::Value) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        let request = Approval { action: action.into(), details, reply };
        tokio::time::timeout(self.timeout, async {
            self.tx.send(request).await.map_err(|_| Error::Denied)?;
            if rx.await.unwrap_or(false) { Ok(()) } else { Err(Error::Denied) }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }
    /// Bridge to SessionOptions::can_use_tool. Only calls the CLI would
    /// normally prompt for reach this handler.
    pub fn tool_handler(&self) -> CanUseTool {
        let queue = self.clone();
        CanUseTool::new(move |req: CanUseToolRequest| {
            let queue = queue.clone();
            async move {
                match queue.ask(req.tool_name, req.input).await {
                    Ok(()) => ToolDecision::allow(),
                    Err(_) => ToolDecision::deny("Human approval missing or denied"),
                }
            }
        })
    }
}
