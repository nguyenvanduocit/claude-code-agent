//! A thread: starting or resuming it, and starting turns on it.

use crate::error::Error;
use crate::policy::{self, SettingMismatch};
use crate::protocol::methods::{Method, ThreadResume, ThreadStart, TurnStart};
use crate::protocol::{ThreadResumeParams, ThreadStartParams, TurnStartParams, UserInput};
use crate::server::Server;
use crate::settings::Settings;
use crate::turn::{Turn, Turns};

/// A conversation on a server. Clones are of the same one.
#[derive(Clone)]
pub struct Thread {
    server: Server,
    id: String,
    settings: Settings,
    mismatches: Vec<SettingMismatch>,
}

impl Server {
    /// Start a thread. See [`Thread::mismatches`] for what the server did otherwise.
    pub async fn start_thread(&self, params: ThreadStartParams) -> Result<Thread, Error> {
        self.open::<ThreadStart>(params).await
    }

    /// Load a thread from the server's `CODEX_HOME` and continue it. Its turns are
    /// not fetched unless `exclude_turns` is `Some(false)`. A thread the server has
    /// already loaded keeps its settings: see [`Thread::mismatches`].
    pub async fn resume_thread(&self, mut params: ThreadResumeParams) -> Result<Thread, Error> {
        params.exclude_turns.get_or_insert(true);
        self.open::<ThreadResume>(params).await
    }

    async fn open<M>(&self, params: M::Params) -> Result<Thread, Error>
    where
        M: Method,
        M::Response: serde::Serialize,
    {
        let mut requested = serde_json::to_value(&params).map_err(Error::Encode)?;
        if let Some(map) = requested.as_object_mut() {
            map.entry("approvalsReviewer").or_insert_with(|| "user".into());
        }
        let response = self.call::<M>(params).await?;
        let effective = serde_json::to_value(&response).map_err(Error::Encode)?;
        let decode = |source| Error::Decode { method: M::NAME.to_owned(), source };
        let settings: Settings = serde_json::from_value(effective.clone()).map_err(decode)?;
        let id: String = serde_json::from_value(effective["thread"]["id"].clone()).map_err(decode)?;
        let mismatches = policy::mismatches(&requested, &effective);
        for m in &mismatches {
            tracing::warn!(field = m.field, "the server did not apply a requested setting");
        }
        Ok(Thread { server: self.clone(), id, settings, mismatches })
    }
}

impl Thread {
    pub(crate) fn server(&self) -> &Server {
        &self.server
    }

    /// The thread's id: what resuming it takes.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The settings the server reported when the thread was opened.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Requested settings the server did not apply.
    pub fn mismatches(&self) -> &[SettingMismatch] {
        &self.mismatches
    }

    /// Follow the turns that start from now on.
    pub fn turns(&self) -> Turns {
        Turns::new(self.server.clone(), self.id.clone())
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
        params.thread_id = self.id.clone();
        // Before the request, so events that beat its reply wait in the queue.
        let notifications = self.server.subscribe_thread(&self.id);
        let response = self.server.call::<TurnStart>(params).await?;
        Ok(Turn::new(self.server.clone(), response.turn.id, self.id.clone(), notifications))
    }
}
