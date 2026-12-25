//! A thread: its settings, and starting turns on it.

use crate::error::Error;
use crate::policy::{self, SettingMismatch};
use crate::protocol::methods::{ThreadStart, TurnStart};
use crate::protocol::{ThreadStartParams, ThreadStartResponse, TurnStartParams, UserInput};
use crate::server::Server;
use crate::turn::Turn;

/// A conversation on a server.
pub struct Thread {
    server: Server,
    settings: ThreadStartResponse,
    mismatches: Vec<SettingMismatch>,
}

impl Server {
    /// Start a thread. See [`Thread::mismatches`] for what the server did otherwise.
    pub async fn start_thread(&self, params: ThreadStartParams) -> Result<Thread, Error> {
        let mut requested = serde_json::to_value(&params).map_err(Error::Encode)?;
        if let Some(map) = requested.as_object_mut() {
            map.entry("approvalsReviewer").or_insert_with(|| "user".into());
        }
        let settings = self.call::<ThreadStart>(params).await?;
        let effective = serde_json::to_value(&settings).map_err(Error::Encode)?;
        let mismatches = policy::mismatches(&requested, &effective);
        for m in &mismatches {
            tracing::warn!(field = m.field, "the server did not apply a requested setting");
        }
        Ok(Thread { server: self.clone(), settings, mismatches })
    }
}

impl Thread {
    /// The thread's id.
    pub fn id(&self) -> &str {
        &self.settings.thread.id
    }

    /// The settings the server reported when the thread started.
    pub fn settings(&self) -> &ThreadStartResponse {
        &self.settings
    }

    /// Requested settings the server did not apply.
    pub fn mismatches(&self) -> &[SettingMismatch] {
        &self.mismatches
    }

    /// Start a turn with this input.
    pub async fn start_turn(&self, input: Vec<UserInput>) -> Result<Turn, Error> {
        self.start_turn_with(TurnStartParams::new(input, String::new())).await
    }

    /// Start a turn with full params; `thread_id` is set here.
    ///
    /// While a turn is running this steers it: the returned [`Turn`] has only the
    /// events from now on.
    pub async fn start_turn_with(&self, mut params: TurnStartParams) -> Result<Turn, Error> {
        params.thread_id = self.id().to_owned();
        // Before the request, so events that beat its reply wait in the queue.
        let notifications = self.server.subscribe_thread(self.id());
        let response = self.server.call::<TurnStart>(params).await?;
        Ok(Turn::new(self.server.clone(), response.turn.id, self.id().to_owned(), notifications))
    }
}
