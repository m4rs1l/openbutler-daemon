//! Door-level refusals.

use std::time::Duration;

use super::config::{provider_error, stderr_suffix};

/// Door-level refusals. The message is the contract where it surfaces
/// to callers: it names what actually happened — never an internal
/// mechanism ("queue", "handshake") that the reader cannot act on.
#[derive(Debug, Clone, thiserror::Error)]
/// Why the door refused or broke.
pub enum DoorError {
    #[error("the model process did not finish starting within {window:?}{}", stderr_suffix(.detail))]
    HandshakeTimeout {
        window: Duration,
        detail: Option<String>,
    },
    #[error("the model process speaks sidecar contract {got}, but this host needs {expected}")]
    ProtocolVersionMismatch { expected: u32, got: u32 },
    #[error("{}", provider_error(.0))]
    ProviderNotAllowed(String),
    #[error("the model process broke the wire contract: {0}")]
    ProtocolViolation(String),
    #[error(
        "the host was already running its maximum number of model calls for the whole {0:?}, so this call never started"
    )]
    QueueTimeout(Duration),
    #[error("the model process accepted the call but sent nothing back")]
    FirstEventTimeout,
    #[error("the model process stopped sending in the middle of the answer")]
    InterEventTimeout,
    #[error("the call was cancelled")]
    Cancelled,
    #[error("the model process exited before the call finished")]
    ProcessExited,
    #[error("the model process could not start: {0}")]
    SpawnFailed(String),
    #[error("the model process link failed: {0}")]
    Io(String),
}
