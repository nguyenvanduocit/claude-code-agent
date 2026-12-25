use serde::Deserialize;

use crate::protocol::{ApprovalsReviewer, AskForApproval, ReasoningEffort, SandboxPolicy};

/// What a thread runs with, as `thread/start` or `thread/resume` reported it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Settings {
    /// The model.
    pub model: String,
    /// Who serves it.
    pub model_provider: String,
    /// The working directory.
    pub cwd: String,
    /// When approval is asked.
    pub approval_policy: AskForApproval,
    /// Who is asked.
    pub approvals_reviewer: ApprovalsReviewer,
    /// What commands may touch.
    pub sandbox: SandboxPolicy,
    /// The reasoning effort, when one is set.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The service tier, when one is set.
    pub service_tier: Option<String>,
}
