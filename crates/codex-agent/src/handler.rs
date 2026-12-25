//! Answering what the server asks.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::error::RpcError;
use crate::policy;
use crate::protocol::{
    CommandExecutionApprovalDecision, CommandExecutionRequestApprovalParams, FileChangeApprovalDecision,
    FileChangeRequestApprovalParams, PermissionsRequestApprovalParams, PermissionsRequestApprovalResponse,
    ServerRequest,
};
use crate::wire::RequestId;

/// What a [`Handler`] decides about a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict<T> {
    /// Reply with this.
    Answer(T),
    /// Refuse, in the shape the method takes.
    Decline,
    /// Send nothing: someone else on a shared connection answers. The turn waits until then.
    Abstain,
}

/// The future a [`Handler`] method returns.
pub type HandlerFuture<'a, T> = Pin<Box<dyn Future<Output = Verdict<T>> + Send + 'a>>;

/// Answers the server's requests. Every method declines unless it is overridden,
/// and a request whose params do not decode, or whose handler panics, is declined.
///
/// Params keep only the fields this crate knows: a newer server may ask for more
/// than a handler can see.
///
/// Each request runs in a task of its own, dropped when the server withdraws the
/// request or is gone. A handler that holds a clone of its [`Server`](crate::Server)
/// keeps the process alive until [`Server::close`](crate::Server::close).
pub trait Handler: Send + Sync + 'static {
    /// `item/commandExecution/requestApproval`
    fn command_approval(
        &self,
        id: RequestId,
        params: CommandExecutionRequestApprovalParams,
    ) -> HandlerFuture<'_, CommandExecutionApprovalDecision> {
        let _ = (id, params);
        Box::pin(async { Verdict::Decline })
    }

    /// `item/fileChange/requestApproval`
    fn file_change_approval(
        &self,
        id: RequestId,
        params: FileChangeRequestApprovalParams,
    ) -> HandlerFuture<'_, FileChangeApprovalDecision> {
        let _ = (id, params);
        Box::pin(async { Verdict::Decline })
    }

    /// `item/permissions/requestApproval`
    fn permissions_approval(
        &self,
        id: RequestId,
        params: PermissionsRequestApprovalParams,
    ) -> HandlerFuture<'_, PermissionsRequestApprovalResponse> {
        let _ = (id, params);
        Box::pin(async { Verdict::Decline })
    }

    /// Every other request, unknown methods included. The answer is the raw result.
    fn other(&self, id: RequestId, request: ServerRequest) -> HandlerFuture<'_, Value> {
        let _ = (id, request);
        Box::pin(async { Verdict::Decline })
    }
}

/// The default handler.
pub(crate) struct DeclineAll;

impl Handler for DeclineAll {}

/// Ends a task when whoever waits for it stops waiting.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The reply to a request, or `None` to send nothing.
pub(crate) async fn answer(
    handler: Arc<dyn Handler>,
    id: RequestId,
    method: String,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    let request = ServerRequest::decode(&method, params);
    // A method we know whose params we do not: nobody can judge it.
    if matches!(&request, ServerRequest::Unknown { .. }) && policy::refusal(&method).is_ok() {
        return Some(policy::refusal(&method));
    }
    let asked = method.clone();
    // A task of its own, so that a panic is caught.
    let mut task = AbortOnDrop(tokio::spawn(async move {
        match request {
            ServerRequest::ItemCommandExecutionRequestApproval(p) => {
                decided(&asked, handler.command_approval(id, p).await, |d| json!({ "decision": d }))
            }
            ServerRequest::ItemFileChangeRequestApproval(p) => {
                decided(&asked, handler.file_change_approval(id, p).await, |d| json!({ "decision": d }))
            }
            ServerRequest::ItemPermissionsRequestApproval(p) => {
                decided(&asked, handler.permissions_approval(id, p).await, |r| json!(r))
            }
            other => decided(&asked, handler.other(id, other).await, |v| v),
        }
    }));
    match (&mut task.0).await {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(method, %error, "the handler failed; declined");
            Some(policy::refusal(&method))
        }
    }
}

fn decided<T>(method: &str, verdict: Verdict<T>, shape: impl FnOnce(T) -> Value) -> Option<Result<Value, RpcError>> {
    match verdict {
        Verdict::Answer(answer) => Some(Ok(shape(answer))),
        Verdict::Decline => Some(policy::refusal(method)),
        Verdict::Abstain => None,
    }
}
