//! The execution seam: which host runs a tool call, the job lifecycle,
//! and the one error a host can answer with before a backend exists.
//!
//! The contract ships before any backend implementation (spec phase 1):
//! callers resolve a backend from the call's [`ExecutionHost`], and the
//! refusal for a host without a backend is a fixed sentence, never a
//! panic and never a half-run tool.

pub use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};

use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};

pub mod local;
pub use local::LocalBackend;

/// The `host` property every tool schema carries. Injected once, in
/// `catalog::sidecar_tool`, the same way the timeout field is — a tool
/// that declares its own `host` is refused there.
pub fn host_property() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "enum": ["client", "container"],
        "description": "Execution host for this call; defaults to this session's workspace host. Only 'container' may override."
    })
}

/// One job's position in its lifecycle. Forward-only: a terminal state
/// has no outgoing transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Accepted,
    Running,
    Finished,
    Failed,
    Cancelled,
    TimedOut,
}

impl JobState {
    /// Whether `self → next` is a transition the contract allows.
    pub fn can_transition(self, next: JobState) -> bool {
        use JobState::*;
        matches!(
            (self, next),
            (Accepted, Running)
                | (Accepted, Failed)
                | (Accepted, Cancelled)
                | (Running, Finished)
                | (Running, Failed)
                | (Running, Cancelled)
                | (Running, TimedOut)
        )
    }

    /// A terminal state accepts nothing further.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobState::Finished | JobState::Failed | JobState::Cancelled | JobState::TimedOut
        )
    }
}

/// What an executor reports about a job. `Output` frames carry a
/// sequence number so a reconnecting consumer can resume mid-stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEvent {
    State {
        job_id: u64,
        state: JobState,
    },
    Output {
        job_id: u64,
        seq: u64,
        channel: &'static str,
        text: String,
    },
}

/// The only failure `resolve` answers with today: a host whose backend
/// does not exist yet. The sentences are fixed copy (spec).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionError {
    BackendUnavailable(ExecutionHost),
}

impl std::fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecutionError::BackendUnavailable(ExecutionHost::Container) => write!(
                formatter,
                "The container execution backend is not available on this host yet."
            ),
            ExecutionError::BackendUnavailable(ExecutionHost::Client) => write!(
                formatter,
                "The client execution backend is not available on this host yet."
            ),
        }
    }
}

/// One execution backend. Backends never decide security: the pipeline
/// has already gated the call; this is where it runs.
pub trait ToolBackend: Send + Sync {
    fn host(&self) -> ExecutionHost;
    fn execute(&self, definition: &ToolDefinition, ctx: ToolCallContext) -> ToolFuture;
}

/// The backend for a host. `Client` runs on this machine (today's
/// spawn); `Container` arrives with its backend in a later phase.
pub fn resolve(host: ExecutionHost) -> Result<Box<dyn ToolBackend>, ExecutionError> {
    match host {
        ExecutionHost::Client => Ok(Box::new(LocalBackend)),
        ExecutionHost::Container => Err(ExecutionError::BackendUnavailable(host)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn job_states_only_move_forward() {
        assert!(JobState::Accepted.can_transition(JobState::Running));
        assert!(JobState::Running.can_transition(JobState::Finished));
        assert!(
            !JobState::Finished.can_transition(JobState::Running),
            "terminal states stay terminal"
        );
        assert!(!JobState::Running.can_transition(JobState::Accepted));
        assert!(JobState::TimedOut.is_terminal());
        assert!(!JobState::Running.is_terminal());
    }

    #[test]
    fn resolve_hands_out_the_local_backend_for_client() {
        let backend = resolve(ExecutionHost::Client).expect("client always resolves");
        assert_eq!(backend.host(), ExecutionHost::Client);
    }

    #[test]
    fn resolve_refuses_container_with_the_exact_sentence() {
        let error = match resolve(ExecutionHost::Container) {
            Ok(_) => panic!("no container backend yet"),
            Err(error) => error,
        };
        assert_eq!(
            error.to_string(),
            "The container execution backend is not available on this host yet."
        );
    }
}
