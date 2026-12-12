//! Per-member queueing over independently configured session pools.
use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

use crate::{Checkout, PoolConfig, PooledSession, SessionError, SessionPool};

/// A server-side registry of independent pools. Resolve the member ID from the
/// authenticated application principal. Each config must launch the CLI in that
/// member's own environment, with independent credentials and recording paths.
/// The host owns identity verification and CLI sign-in.
#[derive(Default)]
pub struct TeamPool {
    members: HashMap<String, Member>,
}

struct Member {
    sessions: SessionPool,
    resume_at: std::sync::Mutex<Option<Instant>>,
}

/// Registration or checkout failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TeamPoolError {
    /// No pool was registered for this member.
    #[error("unknown team member")]
    UnknownMember,
    /// Registering the same member twice would discard a live pool.
    #[error("member already registered")]
    DuplicateMember,
    /// Empty member ID or invalid concurrency limit.
    #[error("invalid team pool configuration")]
    InvalidConfig,
    /// The supplied delay exceeds the monotonic clock range.
    #[error("invalid retry delay")]
    InvalidDelay,
    /// The checkout deadline elapsed.
    #[error("timed out waiting for member capacity")]
    Timeout,
    /// The member's own CLI failed.
    #[error(transparent)]
    Session(#[from] SessionError),
}

impl TeamPool {
    /// Add one member before sharing the registry through an Arc.
    pub fn register(&mut self, id: String, config: PoolConfig) -> Result<(), TeamPoolError> {
        if id.trim().is_empty()
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&config.max_sessions)
        {
            return Err(TeamPoolError::InvalidConfig);
        }
        let std::collections::hash_map::Entry::Vacant(entry) = self.members.entry(id) else {
            return Err(TeamPoolError::DuplicateMember);
        };
        entry.insert(Member {
            sessions: SessionPool::new(config),
            resume_at: std::sync::Mutex::new(None),
        });
        Ok(())
    }

    fn member(&self, id: &str) -> Result<&Member, TeamPoolError> {
        self.members.get(id).ok_or(TeamPoolError::UnknownMember)
    }

    /// Apply a provider-supplied Retry-After delay to future checkouts of this
    /// member. Concurrent reports can extend the pause but never shorten it.
    pub fn retry_after(&self, id: &str, delay: Duration) -> Result<(), TeamPoolError> {
        let member = self.member(id)?;
        let until = Instant::now()
            .checked_add(delay)
            .ok_or(TeamPoolError::InvalidDelay)?;
        let mut resume = member
            .resume_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *resume = Some(resume.map_or(until, |current| current.max(until)));
        Ok(())
    }

    /// Wait for this member's cooldown and capacity, including CLI startup.
    /// A delayed checkout never resends an already submitted prompt.
    pub async fn acquire(
        &self,
        id: &str,
        checkout: Checkout,
        timeout: Duration,
    ) -> Result<PooledSession, TeamPoolError> {
        let member = self.member(id)?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(TeamPoolError::InvalidDelay)?;
        let wait = async {
            loop {
                if let Some(until) = member.paused_until() {
                    tokio::time::sleep_until(until).await;
                    continue;
                }
                let session = member.sessions.acquire_with(checkout.clone()).await?;
                // Another checkout may have reported a limit while this one queued.
                if member.paused_until().is_none() {
                    return Ok(session);
                }
            }
        };
        tokio::time::timeout_at(deadline, wait)
            .await
            .map_err(|_| TeamPoolError::Timeout)?
    }
}

impl Member {
    fn paused_until(&self) -> Option<Instant> {
        self.resume_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .filter(|until| *until > Instant::now())
    }
}
