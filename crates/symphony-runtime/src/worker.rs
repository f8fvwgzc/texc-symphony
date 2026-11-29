//! The worker boundary between the orchestrator and an agent run.
//!
//! The orchestrator never runs agents directly: it asks a [`WorkerFactory`] for a future per dispatch
//! and spawns it on its `JoinSet`. Production uses [`crate::runner::CodexWorkerFactory`] (workspace +
//! hooks + Codex turns); tests and embedders can supply their own (see [`FnWorkerFactory`]).
//!
//! A worker reports back only through its [`WorkerContext`]: Codex events go to `events`, the
//! workspace location to `reporter`, and termination is the future's own completion (the analogue of
//! the Elixir monitor `DOWN`). Cancellation is cooperative through `cancel`; a worker that does not
//! finish within the grace period is aborted (dropped).

// Modified 2026-10-25: backend selection and task specs on the worker context (Part B).
// Modified 2026-10-26: task isolation errors.

use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use futures::future::BoxFuture;
use symphony_codex::{Blocker, CodexError, EventSink, Inbox};
use symphony_core::{Issue, PromptError};
use symphony_trackers::TrackerError;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::tracker::FetchError;
use crate::workspace::WorkspaceError;

/// Message from a worker to the orchestrator (besides Codex events).
#[derive(Debug)]
pub(crate) enum WorkerMessage {
    /// `{:worker_runtime_info, issue_id, %{worker_host, workspace_path}}`.
    RuntimeInfo {
        run_id: u64,
        worker_host: Option<String>,
        workspace_path: String,
    },
    /// The final agent message of a task run (its result).
    TaskResult { run_id: u64, result: String },
    /// Whether this task run's backend delivers operator messages live during a turn
    /// ([`symphony_agents::AgentSession::can_steer`]); reported once the session is started.
    Steerable { run_id: u64, can_steer: bool },
}

/// Reports runtime facts about one run to the orchestrator. Sends never block or fail.
#[derive(Debug, Clone)]
pub struct WorkerReporter {
    run_id: u64,
    tx: Option<mpsc::UnboundedSender<WorkerMessage>>,
}

impl WorkerReporter {
    pub(crate) fn new(run_id: u64, tx: mpsc::UnboundedSender<WorkerMessage>) -> Self {
        Self {
            run_id,
            tx: Some(tx),
        }
    }

    /// A reporter that drops everything (for running an agent outside the orchestrator).
    pub fn detached() -> Self {
        Self {
            run_id: 0,
            tx: None,
        }
    }

    /// Reports the result text of a task run.
    pub fn task_result(&self, result: &str) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerMessage::TaskResult {
                run_id: self.run_id,
                result: result.to_owned(),
            });
        }
    }

    /// Reports whether this task run can be steered live (sent once, after the session starts),
    /// so the orchestrator can tell an operator whether a message reached the active turn.
    pub fn steerable(&self, can_steer: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerMessage::Steerable {
                run_id: self.run_id,
                can_steer,
            });
        }
    }

    /// Reports where the workspace lives (sent once, after the workspace is created).
    pub fn runtime_info(&self, worker_host: Option<&str>, workspace_path: &str) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerMessage::RuntimeInfo {
                run_id: self.run_id,
                worker_host: worker_host.map(str::to_owned),
                workspace_path: workspace_path.to_owned(),
            });
        }
    }
}

/// A task from the task API (`POST /api/v1/tasks`), run instead of a tracker issue.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskSpec {
    /// Task id.
    pub id: i64,
    /// The prompt, sent as-is (wrapped by the backend's `prompt_template`, if any).
    pub prompt: String,
    /// Repository cloned into the fresh workspace (`https://`, `ssh://` or `git@host:path`);
    /// `None` leaves the workspace empty.
    pub repo: Option<String>,
    /// Branch or tag to clone.
    pub branch: Option<String>,
    /// Wall-clock limit of the run in ms.
    pub timeout_ms: Option<u64>,
}

/// Everything a worker needs for one dispatch.
#[derive(Debug)]
pub struct WorkerContext {
    /// The (revalidated) issue.
    pub issue: Issue,
    /// Retry attempt (`None` on first dispatch); rendered as `{{ attempt }}`.
    pub attempt: Option<u32>,
    /// SSH worker host chosen by the orchestrator (`None` = local). One run never hops hosts.
    pub worker_host: Option<String>,
    /// Orchestrator-assigned run id (unique per runtime process).
    pub run_id: u64,
    /// Codex events of this run.
    pub events: EventSink,
    /// Runtime info channel.
    pub reporter: WorkerReporter,
    /// Cooperative cancellation (reconciliation, stall, shutdown).
    pub cancel: CancellationToken,
    /// How long the worker may take to wind down after `cancel` fires before it is aborted.
    pub cancel_grace: Duration,
    /// `backends` entry to run (`None`: `agent.backend`).
    pub backend: Option<String>,
    /// Set when this run executes a task instead of a tracker issue.
    pub task: Option<TaskSpec>,
    /// The operator's way into this run's turns (task runs only): the orchestrator holds the
    /// matching [`symphony_codex::InboxSender`]. The worker takes it once with [`Self::take_inbox`].
    pub inbox: Mutex<Option<Inbox>>,
}

impl WorkerContext {
    /// A context for running a worker outside the orchestrator (events/info are dropped unless
    /// `events` is replaced).
    pub fn standalone(issue: Issue) -> Self {
        Self {
            issue,
            attempt: None,
            worker_host: None,
            run_id: 0,
            events: EventSink::none(),
            reporter: WorkerReporter::detached(),
            cancel: CancellationToken::new(),
            cancel_grace: Duration::from_secs(5),
            backend: None,
            task: None,
            inbox: Mutex::new(None),
        }
    }

    /// Takes the operator inbox for this run. `None` after the first call, or for a run dispatched
    /// without one (tracker issues and standalone runs).
    pub fn take_inbox(&self) -> Option<Inbox> {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Why an agent run failed. [`symphony_core::error_chain`] of it is the reason used in
/// `"agent exited: <reason>"`; `Display` alone stops at the variant's tag.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RunError {
    /// Workspace creation or a fatal hook failed.
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    /// The Codex session failed.
    #[error(transparent)]
    Codex(#[from] CodexError),
    /// The prompt could not be rendered.
    #[error(transparent)]
    Prompt(#[from] PromptError),
    /// `{:issue_state_refresh_failed, reason}` between turns.
    #[error("issue_state_refresh_failed")]
    IssueStateRefresh(#[source] FetchError),
    /// The tracker's agent tools could not be bound.
    #[error("tool_binding_failed")]
    ToolBinding(#[source] TrackerError),
    /// The run names a backend that `backends` does not define.
    #[error("unknown_backend: {0}")]
    UnknownBackend(String),
    /// A task ran longer than its `timeout_ms`.
    #[error("task_timeout: {0}ms")]
    TaskTimeout(u64),
    /// A task's repository could not be cloned.
    #[error("task_clone_failed: {0}")]
    TaskClone(String),
    /// `isolation:` cannot be applied to this task run (no root for `task_uids`, an SSH worker,
    /// a failed chown or proxy start). The run fails instead of running unisolated.
    #[error("isolation_unavailable: {0}")]
    IsolationUnavailable(String),
    /// The task's repository token (`isolation.github_app`) could not be minted.
    #[error("task_credentials_failed")]
    TaskCredentials(#[source] crate::credentials::CredentialError),
    /// The run was cancelled by the orchestrator.
    #[error("cancelled")]
    Cancelled,
    /// Any other failure (custom workers).
    #[error("{0}")]
    Other(String),
}

impl RunError {
    /// `Some` when the run ended because Codex needs a human (the issue is blocked, not retried).
    pub fn blocker(&self) -> Option<Blocker> {
        match self {
            Self::Codex(err) => err.blocker(),
            _ => None,
        }
    }

    /// `true` when a model provider's usage or rate limit ended the run: the retry waits the
    /// longest backoff, and does not count toward the retry limit if no tokens were processed.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::Codex(CodexError::RateLimited(_)))
    }
}

/// The result of a worker future.
pub type WorkerResult = Result<(), RunError>;

/// Creates the future that performs one agent run.
pub trait WorkerFactory: Send + Sync + 'static {
    /// Starts a run. The returned future is spawned on the orchestrator's `JoinSet`; it must honour
    /// `ctx.cancel` (or tolerate being dropped).
    fn start(&self, ctx: WorkerContext) -> BoxFuture<'static, WorkerResult>;
}

/// A [`WorkerFactory`] from a closure (tests, embedding).
pub struct FnWorkerFactory<F>(pub F);

impl<F, Fut> WorkerFactory for FnWorkerFactory<F>
where
    F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WorkerResult> + Send + 'static,
{
    fn start(&self, ctx: WorkerContext) -> BoxFuture<'static, WorkerResult> {
        Box::pin((self.0)(ctx))
    }
}

impl<F> std::fmt::Debug for FnWorkerFactory<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FnWorkerFactory")
    }
}

#[cfg(test)]
mod tests {
    use symphony_core::error_chain;
    use symphony_trackers::{Provider, TransportError};

    use super::*;
    use crate::credentials::CredentialError;

    /// `"agent exited: <reason>"` reaches run history and the API, so a reason keeps its whole text
    /// even though `Display` of a wrapping variant now stops at its own tag.
    #[test]
    fn a_reason_reads_the_same_from_tag_to_root_cause() {
        let timeout = || TrackerError::request(Provider::Linear, TransportError::Timeout);
        let cases = [
            (
                RunError::IssueStateRefresh(FetchError::Tracker(timeout())),
                "issue_state_refresh_failed: linear_api_request: timeout",
            ),
            (
                RunError::IssueStateRefresh(FetchError::Timeout(2_000)),
                "issue_state_refresh_failed: tracker_timeout: 2000ms",
            ),
            (
                RunError::ToolBinding(timeout()),
                "tool_binding_failed: linear_api_request: timeout",
            ),
            (
                RunError::TaskCredentials(CredentialError::Signing),
                "task_credentials_failed: github_app_signing_failed",
            ),
            (RunError::Codex(CodexError::TurnTimeout), "turn_timeout"),
            (RunError::Other("boom".into()), "boom"),
        ];
        for (error, reason) in cases {
            assert_eq!(error_chain(&error), reason);
        }
    }
}
