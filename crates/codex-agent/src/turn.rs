//! One turn: its events, and what it came to.

use std::collections::VecDeque;

use serde_json::Value;
use tokio::sync::mpsc;

use crate::control::TurnControl;
use crate::error::Error;
use crate::protocol::{self, ServerNotification, ThreadItem, ThreadTokenUsage, TurnCompletedNotification};
use crate::server::Server;

/// Why a thread stopped accepting turns. Closing alone preserves resumable history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadEnd {
    Closed,
    Archived,
    Deleted,
}

impl ServerNotification {
    /// Identify a thread ending even between turns. Goal and realtime events
    /// have separate lifetimes and do not end the conversation.
    #[must_use]
    pub fn thread_end(&self) -> Option<(&str, ThreadEnd)> {
        match self {
            Self::ThreadClosed(n) => Some((&n.thread_id, ThreadEnd::Closed)),
            Self::ThreadArchived(n) => Some((&n.thread_id, ThreadEnd::Archived)),
            Self::ThreadDeleted(n) => Some((&n.thread_id, ThreadEnd::Deleted)),
            _ => None,
        }
    }
}

/// What a turn yields.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    /// A notification of this turn.
    Notification(Box<ServerNotification>),
    /// An item that started and will never complete.
    Abandoned(Box<ThreadItem>),
    /// The turn ended; the last event.
    Completed(Box<TurnOutcome>),
}

/// What a turn came to.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// Status and error.
    pub turn: protocol::Turn,
    /// The items seen, in the order they started.
    pub items: Vec<ThreadItem>,
    /// Ids of items that never completed.
    pub abandoned: Vec<String>,
    /// The thread's token usage, as last reported.
    pub token_usage: Option<ThreadTokenUsage>,
}

impl TurnOutcome {
    /// The text of the last agent message.
    pub fn final_text(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            ThreadItem::AgentMessage(message) => Some(message.text.as_str()),
            _ => None,
        })
    }
}

/// The items of a turn as they come in.
#[derive(Default)]
struct Tracker {
    /// (item, whether it completed)
    items: Vec<(ThreadItem, bool)>,
    token_usage: Option<ThreadTokenUsage>,
}

impl Tracker {
    fn find(&mut self, id: Option<&str>) -> Option<&mut (ThreadItem, bool)> {
        let id = id?;
        self.items.iter_mut().find(|(item, _)| item.id() == Some(id))
    }

    fn apply(&mut self, notification: &ServerNotification) {
        match notification {
            ServerNotification::ItemStarted(n) => {
                if self.find(n.item.id()).is_none() {
                    // Without an id nothing could ever complete it.
                    self.items.push((n.item.clone(), n.item.id().is_none()));
                }
            }
            ServerNotification::ItemCompleted(n) => match self.find(n.item.id()) {
                Some(slot) => *slot = (n.item.clone(), true),
                None => self.items.push((n.item.clone(), true)),
            },
            ServerNotification::ThreadTokenUsageUpdated(n) => self.token_usage = Some(n.token_usage.clone()),
            _ => {}
        }
    }

    fn open(&self) -> impl Iterator<Item = &ThreadItem> {
        self.items.iter().filter(|(_, done)| !done).map(|(item, _)| item)
    }

    fn outcome(&mut self, turn: protocol::Turn) -> TurnOutcome {
        let abandoned = self.open().filter_map(|item| item.id().map(str::to_owned)).collect();
        let items = std::mem::take(&mut self.items).into_iter().map(|(item, _)| item).collect();
        TurnOutcome { turn, items, abandoned, token_usage: self.token_usage.take() }
    }
}

/// A turn in progress. Reading it late, or never, holds nothing else up.
pub struct Turn {
    server: Server,
    id: String,
    thread_id: String,
    notifications: mpsc::UnboundedReceiver<Routed>,
    tracker: Tracker,
    queued: VecDeque<Result<TurnEvent, Error>>,
    ended: bool,
}

impl Turn {
    pub(crate) fn new(
        server: Server,
        id: String,
        thread_id: String,
        notifications: mpsc::UnboundedReceiver<Routed>,
    ) -> Self {
        let (tracker, queued) = Default::default();
        Self { server, id, thread_id, notifications, tracker, queued, ended: false }
    }

    /// The turn's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The id of its thread.
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// A handle to act on the turn while this is being read.
    pub fn control(&self) -> TurnControl {
        TurnControl::new(self.server.clone(), self.thread_id.clone(), self.id.clone())
    }

    /// The next event; `None` after the turn ended or failed.
    pub async fn next(&mut self) -> Option<Result<TurnEvent, Error>> {
        loop {
            if let Some(event) = self.queued.pop_front() {
                return Some(event);
            }
            if self.ended {
                return None;
            }
            match self.notifications.recv().await {
                // Preserve the reason before ThreadGone even without turn/completed.
                Some((_, notification)) if notification.thread_end().is_some() => {
                    self.queued.push_back(Ok(TurnEvent::Notification(Box::new(notification))));
                    self.end(Err(Error::ThreadGone));
                }
                Some((turn, notification)) if turn.as_deref() == Some(self.id.as_str()) => self.take(notification),
                Some(_) => {}
                None if self.server.is_open() => self.end(Err(Error::ThreadGone)),
                None => {
                    let exit = self.server.exit().await;
                    self.end(Err(Error::Closed { exit }));
                }
            }
        }
    }

    /// Wait for the turn to end, dropping its events.
    pub async fn outcome(mut self) -> Result<TurnOutcome, Error> {
        while let Some(event) = self.next().await {
            if let TurnEvent::Completed(outcome) = event? {
                return Ok(*outcome);
            }
        }
        Err(Error::Closed { exit: self.server.exit().await })
    }

    fn take(&mut self, notification: ServerNotification) {
        match notification {
            ServerNotification::TurnCompleted(n) => self.end(Ok(n.turn)),
            // The end of the turn, in a shape this crate cannot read: an error, not a wait for ever.
            ServerNotification::Unknown { method, params } if method == "turn/completed" => {
                match serde_json::from_value::<TurnCompletedNotification>(params.clone()) {
                    Err(source) => self.end(Err(Error::Decode { method, source })),
                    Ok(n) => self.end(Ok(n.turn)),
                }
            }
            other => {
                self.tracker.apply(&other);
                self.queued.push_back(Ok(TurnEvent::Notification(Box::new(other))));
            }
        }
    }

    fn end(&mut self, end: Result<protocol::Turn, Error>) {
        self.ended = true;
        let abandoned: Vec<ThreadItem> = self.tracker.open().cloned().collect();
        self.queued.extend(abandoned.into_iter().map(|item| Ok(TurnEvent::Abandoned(Box::new(item)))));
        self.queued.push_back(end.map(|turn| TurnEvent::Completed(Box::new(self.tracker.outcome(turn)))));
    }
}

/// The turns that start on a thread, whoever starts them: a spoken conversation starts
/// its own. A turn of [`Thread::start_turn`](crate::Thread::start_turn) is among them.
pub struct Turns {
    server: Server,
    thread_id: String,
    starts: mpsc::UnboundedReceiver<Started>,
}

impl Turns {
    pub(crate) fn new(server: Server, thread_id: String) -> Self {
        let starts = server.subscribe_starts(&thread_id);
        Self { server, thread_id, starts }
    }

    /// The next turn, from its first event; `None` once the thread or the server is gone.
    pub async fn next(&mut self) -> Option<Turn> {
        let (id, notifications) = self.starts.recv().await?;
        Some(Turn::new(self.server.clone(), id, self.thread_id.clone(), notifications))
    }
}

/// A turn that started: its id, and what is said of its thread from then on.
pub(crate) type Started = (String, mpsc::UnboundedReceiver<Routed>);

/// A thread's notification with its turn id.
pub(crate) type Routed = (Option<String>, ServerNotification);

/// The turn a notification belongs to, read from its raw params.
pub(crate) fn turn_of(params: &Value) -> Option<String> {
    params["turnId"].as_str().or_else(|| params["turn"]["id"].as_str()).map(str::to_owned)
}
