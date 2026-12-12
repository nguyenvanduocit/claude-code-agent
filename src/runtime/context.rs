use super::*;
use crate::replay::Recording;
use serde_json::Value;

/// Transcript pointer. The original CLI transcript must exist in the same project.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Checkpoint {
    /// Persisted CLI session ID.
    pub session: String,
    /// Last included assistant UUID. None follows the current transcript tip.
    pub message: Option<String>,
}
impl Checkpoint {
    /// Fork from the tip of an idle live session.
    pub fn capture(session: &Session) -> Result<Self> {
        if session.is_busy() {
            return Err(Error::Conflict);
        }
        Ok(Self { session: session.session_id().ok_or(Error::Missing)?, message: None })
    }
    pub(super) fn apply(&self, opts: &mut SessionOptions) -> Result<()> {
        if self.session.is_empty() || self.message.as_ref().is_some_and(String::is_empty) || opts.worktree.is_some() {
            return Err(Error::Invalid);
        }
        opts.resume = Some(self.session.clone());
        opts.resume_session_at = self.message.clone();
        opts.fork_session = true;
        opts.continue_conversation = false;
        opts.session_id = None;
        Ok(())
    }
    /// Start an independent branch sharing the workspace, never a Git worktree.
    pub async fn fork(&self, mut options: SessionOptions) -> Result<Agent> {
        self.apply(&mut options)?;
        Session::spawn(options, Initialize::default()).await.map(Agent::new).map_err(|_| Error::Execution)
    }
}

impl Recording {
    /// Inspect one prompted turn, zero-based. Includes preceding autonomous frames.
    pub fn at_turn(&self, index: usize) -> Result<Vec<Value>> {
        self.turns
            .get(index)
            .ok_or(Error::Missing)?
            .iter()
            .map(|line| serde_json::from_str(line).map_err(|_| Error::Invalid))
            .collect()
    }
    /// Locate the last top-level assistant message in a prompted turn.
    /// The JSONL recording enables inspection. A live fork additionally needs
    /// the CLI's persisted transcript.
    pub fn checkpoint(&self, index: usize) -> Result<Checkpoint> {
        let mut last = None;
        for frame in self.at_turn(index)? {
            if frame["type"] == "assistant" && frame["parent_tool_use_id"].is_null() {
                last = frame["uuid"]
                    .as_str()
                    .zip(frame["session_id"].as_str())
                    .map(|(m, s)| Checkpoint { session: s.into(), message: Some(m.into()) });
            }
            if frame["type"] == "result" {
                if frame["origin"].is_null() {
                    break;
                }
                last = None;
            }
        }
        last.ok_or(Error::Missing)
    }
    /// Replay from this turn offline without re-running hooks or tools.
    pub async fn replay_from(&self, index: usize, include_partial: bool) -> Result<Agent> {
        if index >= self.turns.len() {
            return Err(Error::Missing);
        }
        let trimmed =
            Self { turns: self.turns[index..].to_vec(), initialize_response: self.initialize_response.clone() };
        crate::replay::connect_recording(trimmed, SessionOptions { include_partial, ..Default::default() })
            .await
            .map(Agent::new)
            .map_err(|_| Error::Execution)
    }
}

/// Context compaction threshold and retention instructions.
#[derive(Clone, Serialize, Deserialize)]
pub struct ContextPolicy {
    /// Fraction of usable context, in (0,1].
    pub threshold: f64,
    /// Goals, paths and decisions to retain in the summary.
    pub preserve: String,
}
impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            threshold: 0.8,
            preserve: "Keep the objective, constraints, decisions, changed files, validation and remaining work."
                .into(),
        }
    }
}
impl ContextPolicy {
    /// Read a CLI usage summary. Unknown formats fail explicitly.
    pub fn utilization(usage: &Value) -> Result<f64> {
        let number = |keys: &[&str]| keys.iter().find_map(|k| usage[*k].as_f64());
        let fraction = if let Some(v) = number(&["percentage", "percent_used", "percentUsed"]) {
            v / 100.
        } else if let Some(v) = number(&["utilization"]) {
            v
        } else {
            number(&["totalTokens", "total_tokens", "used_tokens"]).ok_or(Error::Missing)?
                / number(&["maxTokens", "max_tokens", "context_window"]).ok_or(Error::Missing)?
        };
        if !fraction.is_finite() || fraction < 0. {
            return Err(Error::Invalid);
        }
        Ok(fraction)
    }
    /// Compact a quiescent agent when the threshold is reached. Returns true
    /// after a successful compact turn. Compaction can incur model cost.
    pub async fn maintain(&self, agent: &Agent) -> Result<bool> {
        if !(self.threshold > 0. && self.threshold <= 1.) {
            return Err(Error::Invalid);
        }
        if agent.session().is_busy() {
            return Err(Error::Conflict);
        }
        let usage = agent.session().context_usage(false).await.map_err(|_| Error::Execution)?;
        if Self::utilization(&usage)? < self.threshold {
            return Ok(false);
        }
        let mut events = crate::compaction::compact(agent, Some(&self.preserve)).await.map_err(|_| Error::Execution)?;
        while let Some(event) = events.next().await {
            match event {
                AgentEvent::Done(_) => return Ok(true),
                AgentEvent::Error(_) => break,
                _ => {}
            }
        }
        Err(Error::Execution)
    }
}
/// Portable handoff. Review its contents before sharing with another principal.
#[derive(Clone, Serialize, Deserialize)]
pub struct Handoff {
    /// Original objective.
    pub objective: String,
    /// Work completed, decisions and verification.
    pub summary: String,
    /// Ordered next steps.
    pub remaining: Vec<String>,
    /// Optional local transcript pointer.
    pub checkpoint: Option<Checkpoint>,
}
impl Handoff {
    /// Create a handoff from a task result and host-supplied next steps.
    pub fn from_output(job: &Job, out: &Output, remaining: Vec<String>) -> Self {
        Self { objective: job.prompt.clone(), summary: out.text.clone(), remaining, checkpoint: out.checkpoint().ok() }
    }
    /// Prepare the successor job. Use false to start with just the portable context.
    pub fn resume(&self, with_history: bool) -> Result<Job> {
        let mut job = Job::new(format!(
            "Continue this objective:\n{}\nPrevious work:\n{}\nRemaining work:\n{}",
            self.objective,
            self.summary,
            self.remaining.join("\n")
        ));
        if with_history {
            job.branch = Some(self.checkpoint.clone().ok_or(Error::Missing)?);
        }
        Ok(job)
    }
}
