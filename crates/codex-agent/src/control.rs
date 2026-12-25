//! Acting on a turn while something else reads it.

use crate::error::Error;
use crate::policy;
use crate::protocol::TurnInterruptParams;
use crate::protocol::methods::TurnInterrupt;
use crate::server::Server;

/// A handle on a running turn, apart from the [`Turn`](crate::Turn) that yields its events.
#[derive(Clone)]
pub struct TurnControl {
    server: Server,
    thread_id: String,
    turn_id: String,
}

/// What [`TurnControl::interrupt`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptOutcome {
    /// The turn was stopped; its events end with status `interrupted`.
    Interrupted,
    /// It had already ended.
    AlreadyEnded,
}

impl TurnControl {
    pub(crate) fn new(server: Server, thread_id: String, turn_id: String) -> Self {
        Self { server, thread_id, turn_id }
    }

    /// Stop the turn. Returns once it has stopped; approvals it was waiting on are
    /// withdrawn.
    pub async fn interrupt(&self) -> Result<InterruptOutcome, Error> {
        let params = TurnInterruptParams::new(self.thread_id.clone(), self.turn_id.clone());
        match self.server.call::<TurnInterrupt>(params).await {
            Ok(_) => Ok(InterruptOutcome::Interrupted),
            Err(Error::Rpc { error, .. }) if policy::turn_is_over(&error) => Ok(InterruptOutcome::AlreadyEnded),
            Err(error) => Err(error),
        }
    }
}
