//! A spoken conversation on a thread, on the login the server already has.
//!
//! Sound goes straight between the caller's WebRTC peer and OpenAI; the server
//! passes on the two session descriptions and reports what is said. The peer may
//! be on another machine than the server. For this machine's microphone and
//! speaker there is [`LocalVoice`](crate::LocalVoice).

use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc;

use crate::error::Error;
use crate::protocol::methods::{ThreadRealtimeAppendSpeech, ThreadRealtimeAppendText, ThreadRealtimeStart, ThreadRealtimeStop};
use crate::protocol::{
    RealtimeConversationVersion, RealtimeOutputModality, ServerNotification, ThreadRealtimeAppendSpeechParams,
    ThreadRealtimeAppendTextParams, ThreadRealtimeStartParams, ThreadRealtimeStartTransport,
    ThreadRealtimeStartTransportWebrtc, ThreadRealtimeStopParams,
};
use crate::server::Server;
use crate::thread::Thread;
use crate::turn::Routed;

/// How long the server may take to bring the answer to an offer.
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// Who said something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    /// The person.
    User,
    /// The voice that talks to them.
    Assistant,
}

/// What a conversation yields.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    /// More words of what is being said.
    Heard {
        /// Who is speaking.
        speaker: Speaker,
        /// The words since the last event.
        delta: String,
    },
    /// All of what was said, once it has been said.
    Said {
        /// Who spoke.
        speaker: Speaker,
        /// The whole text.
        text: String,
    },
    /// The voice passed this request to the thread. Codex starts a turn for it, which
    /// [`Thread::turns`] follows, or steers the running one, and has the voice speak the answer.
    Asked {
        /// The request.
        text: String,
    },
    /// Any other notification of the thread, those of its turns included.
    Notification(Box<ServerNotification>),
    /// The conversation ended; the last event.
    Ended {
        /// Why, in the server's words.
        reason: Option<String>,
    },
}

/// Acts on a conversation while something else reads it.
#[derive(Clone)]
pub struct LiveControl {
    server: Server,
    thread_id: String,
}

impl LiveControl {
    /// Have the voice say this.
    pub async fn say(&self, text: impl Into<String>) -> Result<(), Error> {
        let params = ThreadRealtimeAppendSpeechParams::new(text.into(), self.thread_id.clone());
        self.server.call::<ThreadRealtimeAppendSpeech>(params).await.map(drop)
    }

    /// Put typed text of the person into the conversation.
    pub async fn type_text(&self, text: impl Into<String>) -> Result<(), Error> {
        let params = ThreadRealtimeAppendTextParams::new(text.into(), self.thread_id.clone());
        self.server.call::<ThreadRealtimeAppendText>(params).await.map(drop)
    }

    /// Hang up. A turn the conversation started goes on.
    pub async fn stop(&self) -> Result<(), Error> {
        let params = ThreadRealtimeStopParams::new(self.thread_id.clone());
        self.server.call::<ThreadRealtimeStop>(params).await.map(drop)
    }
}

/// Hangs up when dropped: a call nobody follows still uses up the plan.
struct HangUp(Option<LiveControl>);

impl Drop for HangUp {
    fn drop(&mut self) {
        if let Some(control) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if let Err(error) = control.stop().await {
                    tracing::warn!(%error, "a dropped conversation could not be hung up");
                }
            });
        }
    }
}

/// A spoken conversation in progress. Dropping it hangs up.
pub struct Live {
    control: LiveControl,
    hang_up: HangUp,
    answer_sdp: String,
    notifications: mpsc::UnboundedReceiver<Routed>,
    ended: bool,
}

impl Thread {
    /// Start talking on this thread. `offer_sdp` is the offer of a WebRTC peer that
    /// has an audio track and a data channel named `oai-events`; give it
    /// [`Live::answer_sdp`] in return.
    ///
    /// Needs a ChatGPT login, and uses its plan's Codex budget by the minute.
    pub async fn start_live(&self, offer_sdp: String) -> Result<Live, Error> {
        let mut params = ThreadRealtimeStartParams::new(RealtimeOutputModality::Audio, String::new());
        params.version = RealtimeConversationVersion::V3.into();
        self.start_live_with(offer_sdp, params).await
    }

    /// [`Thread::start_live`] with full params; `thread_id` and `transport` are set here.
    pub async fn start_live_with(
        &self,
        offer_sdp: String,
        mut params: ThreadRealtimeStartParams,
    ) -> Result<Live, Error> {
        params.thread_id = self.id().to_owned();
        params.transport =
            ThreadRealtimeStartTransport::Webrtc(ThreadRealtimeStartTransportWebrtc::new(offer_sdp)).into();
        let control = LiveControl { server: self.server().clone(), thread_id: self.id().to_owned() };
        // Before the request, so events that beat its reply wait in the queue.
        let mut notifications = control.server.subscribe_thread(self.id());
        // From here on every way out but success hangs up.
        let hang_up = HangUp(Some(control.clone()));
        control.server.call::<ThreadRealtimeStart>(params).await?;
        let answer = tokio::time::timeout(ANSWER_WAIT, answer(&control.server, &mut notifications));
        let answer_sdp = answer
            .await
            .map_err(|_| Error::Timeout { method: "thread/realtime/start".to_owned(), after: ANSWER_WAIT })??;
        Ok(Live { control, hang_up, answer_sdp, notifications, ended: false })
    }
}

async fn answer(server: &Server, notifications: &mut mpsc::UnboundedReceiver<Routed>) -> Result<String, Error> {
    loop {
        match notifications.recv().await {
            Some((_, ServerNotification::ThreadRealtimeSdp(n))) => return Ok(n.sdp),
            Some((_, ServerNotification::ThreadRealtimeError(n))) => return Err(Error::Live(n.message)),
            Some(_) => {}
            None => return Err(gone(server).await),
        }
    }
}

async fn gone(server: &Server) -> Error {
    if server.is_open() { Error::ThreadGone } else { Error::Closed { exit: server.exit().await } }
}

impl Live {
    /// The answer to the offer, for the peer that made it.
    pub fn answer_sdp(&self) -> &str {
        &self.answer_sdp
    }

    /// A handle to act on the conversation while this is being read.
    pub fn control(&self) -> LiveControl {
        self.control.clone()
    }

    /// The next event; `None` after the conversation ended or failed. An
    /// [`Error::Live`] may be followed by more events.
    pub async fn next(&mut self) -> Option<Result<LiveEvent, Error>> {
        if self.ended {
            return None;
        }
        let Some((_, notification)) = self.notifications.recv().await else {
            self.end();
            return Some(Err(gone(&self.control.server).await));
        };
        let event = match notification {
            ServerNotification::ThreadRealtimeError(n) => return Some(Err(Error::Live(n.message))),
            ServerNotification::ThreadRealtimeClosed(n) => {
                self.end();
                LiveEvent::Ended { reason: n.reason.value().cloned() }
            }
            other => event(other),
        };
        Some(Ok(event))
    }

    fn end(&mut self) {
        self.ended = true;
        // Nothing left to hang up; a later conversation on the thread is not ours to end.
        self.hang_up.0 = None;
    }
}

fn event(notification: ServerNotification) -> LiveEvent {
    match &notification {
        ServerNotification::ThreadRealtimeTranscriptDelta(n) => {
            if let Some(speaker) = speaker(&n.role) {
                return LiveEvent::Heard { speaker, delta: n.delta.clone() };
            }
        }
        ServerNotification::ThreadRealtimeTranscriptDone(n) => {
            if let Some(speaker) = speaker(&n.role) {
                return LiveEvent::Said { speaker, text: n.text.clone() };
            }
        }
        ServerNotification::ThreadRealtimeItemAdded(n) => {
            if let Some(text) = request(&n.item) {
                return LiveEvent::Asked { text: text.to_owned() };
            }
        }
        _ => {}
    }
    LiveEvent::Notification(Box::new(notification))
}

fn speaker(role: &str) -> Option<Speaker> {
    match role {
        "user" => Some(Speaker::User),
        "assistant" => Some(Speaker::Assistant),
        _ => None,
    }
}

fn request(item: &Value) -> Option<&str> {
    (item.get("type")?.as_str()? == "handoff_request").then(|| item.get("input_transcript")?.as_str())?
}
