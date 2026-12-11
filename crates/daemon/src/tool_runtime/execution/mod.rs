//! The execution seam: which host runs a tool call, the job lifecycle,
//! and the one error a host can answer with before a backend exists.
//!
//! The contract ships before any backend implementation (spec phase 1):
//! callers resolve a backend from the call's [`ExecutionHost`], and the
//! refusal for a host without a backend is a fixed sentence, never a
//! panic and never a half-run tool.

pub use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};

use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tool_runtime::workspace_scope::WorkspaceScope;

pub mod container;
pub mod local;
pub mod remote;
pub use container::ContainerBackend;
pub use local::LocalBackend;
pub use remote::RemoteExecutorBackend;

/// The `host` property every tool schema carries. Injected once, in
/// `catalog::sidecar_tool`, the same way the timeout field is — a tool
/// that declares its own `host` is refused there.
///
/// The enum follows the feature setting (spec: the install chooses the
/// backend, resolved live): only with the agent computer on does the
/// schema offer `container`, so a call never asks for a computer that
/// does not exist — no runtime fallback, no usage-time surprise.
pub fn host_property() -> serde_json::Value {
    host_property_in(&crate::config::data_dir())
}

/// [`host_property`] over an explicit data directory (the tests drive
/// the setting without touching the machine's own).
pub fn host_property_in(data_dir: &std::path::Path) -> serde_json::Value {
    let has_container = crate::sandbox::lifecycle::agent_computer_on(data_dir);
    let hosts: &[&str] = if has_container {
        &["client", "container"]
    } else {
        &["client"]
    };
    serde_json::json!({
        "type": "string",
        "enum": hosts,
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

/// Why a call could not reach its backend — the typed carrier the
/// pipeline passes instead of a message string. Each cause renders its
/// own sentence in this `Display`: the one place a failure message is
/// written (the cause-keyed rule). Callers never build the text.
#[derive(Debug)]
pub enum BackendFailure {
    /// The workspace's origin has no live executor, or its pump died
    /// mid-flight: the pinned missing-origin sentence.
    OriginUnreachable,
    /// This install carries no backend for the requested host.
    Unavailable(ExecutionError),
}

impl std::fmt::Display for BackendFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendFailure::OriginUnreachable => {
                formatter.write_str(crate::executor::MISSING_ORIGIN_SENTENCE)
            }
            BackendFailure::Unavailable(error) => write!(formatter, "{error}"),
        }
    }
}

/// The install command for an origin machine on `platform`
/// (`windows-*`, `linux-*`, `macos-*`, ... as the executor declares
/// it at subscribe). Unknown platform gets the instruction form:
/// guessing an installer dialect for an unknown machine is worse
/// than saying it plainly.
pub fn install_command_for(platform: Option<&str>) -> String {
    match platform {
        Some(platform) if platform.starts_with("windows") => {
            "irm https://raw.githubusercontent.com/m4rs1l/openbutler/main/install.ps1 | iex"
                .to_owned()
        }
        Some(platform) if platform.starts_with("linux") || platform.starts_with("macos") => {
            "curl -fsSL https://raw.githubusercontent.com/m4rs1l/openbutler/main/install.sh | sh"
                .to_owned()
        }
        _ => "Install OpenButler on the origin machine, then run: openbutler executor start"
            .to_owned(),
    }
}

impl BackendFailure {
    /// Structured remediation for this failure at the origin:
    /// the install command for the platform that origin enrolled
    /// with. The pinned sentence stays the `error` field; this rides
    /// beside it so clients render the way out without recomputing.
    pub fn remediation(
        &self,
        data_dir: &std::path::Path,
        origin: &str,
    ) -> Option<serde_json::Value> {
        match self {
            BackendFailure::OriginUnreachable => {
                let platform = crate::store::executor_origins::ExecutorOriginStore::new(data_dir)
                    .platform_of(origin)
                    .ok()
                    .flatten();
                Some(serde_json::json!({
                    "installCommand": install_command_for(platform.as_deref())
                }))
            }
            BackendFailure::Unavailable(_) => None,
        }
    }
}

/// One execution backend. Backends never decide security: the pipeline
/// has already gated the call; this is where it runs.
pub trait ToolBackend: Send + Sync {
    fn host(&self) -> ExecutionHost;
    /// Classifies the call where the files live (spec: remote client
    /// executor, faz8a task 5). Local backends inherit the definition's
    /// own scope hook — `None` means "use it"; a remote backend asks
    /// its origin and answers `None` only when the probe died.
    fn classify(
        &self,
        definition: &ToolDefinition,
        context: &ToolCallContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<WorkspaceScope>> + Send + '_>>
    {
        let _ = (definition, context);
        Box::pin(async { None })
    }
    /// Whether a workspace without a reachable origin must fail the
    /// job with the pinned sentence instead of falling back to the
    /// local scope hook.
    fn requires_origin(&self) -> bool {
        false
    }
    fn execute(&self, definition: &ToolDefinition, ctx: ToolCallContext) -> ToolFuture;
}

/// The backend for a host. `Client` runs on this machine (today's
/// spawn); `Container` drives the account's container through the
/// control-plane transport, and a host without an engine (or an
/// account-less local session) keeps the unavailable refusal.
pub fn resolve(host: ExecutionHost) -> Result<Box<dyn ToolBackend>, ExecutionError> {
    resolve_for(host, "")
}

/// [`resolve`] with the call's account: the container backend names the
/// account's own sandbox. The feature setting decides - only with the
/// agent computer on does a container boundary exist here, so off
/// answers the fixed refusal instead of probing docker at call time.
pub fn resolve_for(
    host: ExecutionHost,
    account_id: &str,
) -> Result<Box<dyn ToolBackend>, ExecutionError> {
    resolve_for_in(host, account_id, &crate::config::data_dir())
}

/// [`resolve_for`] over an explicit data directory (the tests drive the
/// shape marker without touching the machine's own).
pub fn resolve_for_in(
    host: ExecutionHost,
    account_id: &str,
    data_dir: &std::path::Path,
) -> Result<Box<dyn ToolBackend>, ExecutionError> {
    match host {
        ExecutionHost::Client => Ok(Box::new(LocalBackend)),
        ExecutionHost::Container => {
            let has_container = crate::sandbox::lifecycle::agent_computer_on(data_dir);
            if !has_container || account_id.is_empty() {
                return Err(ExecutionError::BackendUnavailable(host));
            }
            Ok(Box::new(
                ContainerBackend::with_docker(account_id)
                    .map_err(|_| ExecutionError::BackendUnavailable(host))?,
            ))
        }
    }
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn install_command_matches_the_origin_platform() {
        assert!(install_command_for(Some("windows-x86_64")).contains("install.ps1"));
        assert!(install_command_for(Some("linux-x86_64")).contains("install.sh"));
        assert!(install_command_for(Some("macos-aarch64")).contains("install.sh"));
        assert!(install_command_for(None).contains("executor start"));
        assert!(
            install_command_for(Some("plan9-arm64")).contains("executor start"),
            "unknown platforms get the instruction form, not a guessed dialect"
        );
    }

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
    fn resolve_refuses_container_without_an_account_with_the_exact_sentence() {
        // No signed-in owner: there is no account's container to run
        // in, and the sentence stays the fixed copy.
        let error = match resolve(ExecutionHost::Container) {
            Ok(_) => panic!("an account-less session must not resolve a container"),
            Err(error) => error,
        };
        assert_eq!(
            error.to_string(),
            "The container execution backend is not available on this host yet."
        );
    }

    #[test]
    fn resolve_for_with_an_account_hands_out_the_container_backend() {
        // The feature setting drives the decision: agentSandbox on in a
        // throwaway data dir hands out the backend; off refuses (pinned
        // below).
        let dir = std::env::temp_dir().join(format!("ob-shape-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n").unwrap();
        let backend =
            resolve_for_in(ExecutionHost::Container, "alice", &dir).expect("feature on resolves");
        assert_eq!(backend.host(), ExecutionHost::Container);

        std::fs::write(
            dir.join("settings.yaml"),
            "daemon:\n  agentSandbox: false\n",
        )
        .unwrap();
        let error = resolve_for_in(ExecutionHost::Container, "alice", &dir)
            .err()
            .expect("feature off refuses");
        assert_eq!(
            error.to_string(),
            "The container execution backend is not available on this host yet."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The recorded shape of one exec that reached the fake transport.
    type RecordedExec = (String, Vec<String>, Option<String>);

    /// A fake transport: records the exec and answers a fixed output.
    struct FakeTransport {
        execs: std::sync::Mutex<Vec<RecordedExec>>,
    }

    impl crate::sandbox::SandboxTransport for FakeTransport {
        fn create<'a>(
            &'a self,
            _request: &'a crate::sandbox::CreateRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(())))
        }
        fn start<'a>(
            &'a self,
            _name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(())))
        }
        fn stop<'a>(
            &'a self,
            _name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(())))
        }
        fn inspect<'a>(
            &'a self,
            _name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok("{}".to_owned())))
        }
        fn remove<'a>(
            &'a self,
            _name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(())))
        }
        fn exec<'a>(
            &'a self,
            name: &'a str,
            command: &'a [String],
            working_dir: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<crate::sandbox::ExecOutput, String>>
                    + Send
                    + 'a,
            >,
        > {
            self.execs.lock().unwrap().push((
                name.to_owned(),
                command.to_vec(),
                working_dir.map(str::to_owned),
            ));
            Box::pin(std::future::ready(Ok(crate::sandbox::ExecOutput {
                stdout: "in-container\n".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            })))
        }
    }

    fn shell_context(host: ExecutionHost) -> crate::tool_runtime::pipeline::ToolCallContext {
        use crate::tool_runtime::pipeline::ToolCallContext;
        let context = ToolCallContext::new(
            serde_json::json!({ "command": "echo hi" }),
            crate::settings::ApprovalMode::FullAccess,
            std::path::PathBuf::from("/workspace"),
            host,
            std::path::PathBuf::from("/scratch"),
            std::path::PathBuf::from("/state"),
            "ses-1".to_owned(),
            None,
        )
        .expect("valid context");
        context.with_account("alice")
    }

    fn shell_definition() -> crate::tool_runtime::pipeline::ToolDefinition {
        crate::tool_runtime::pipeline::ToolDefinition {
            provider_id: "test",
            name: "execute_command",
            description: String::new(),
            parameters: serde_json::json!({}),
            effect_json: "{}",
            max_result_chars: 4096,
            scope: |_| crate::tool_runtime::workspace_scope::WorkspaceScope::Workspace,
            execute: |_| {
                Box::pin(async { serde_json::json!({ "status": "completed", "local": true }) })
            },
        }
    }

    #[tokio::test]
    async fn the_container_backend_routes_the_shell_through_the_transport() {
        let fake = FakeTransport {
            execs: std::sync::Mutex::new(Vec::new()),
        };
        let backend = ContainerBackend::new("alice", std::sync::Arc::new(fake));
        let result = backend
            .execute(&shell_definition(), shell_context(ExecutionHost::Container))
            .await;
        assert_eq!(result["status"], "completed");
        assert_eq!(result["stdout"], "in-container\n");
        assert!(
            result.get("local").is_none(),
            "the shell never falls back to the local spawn"
        );
    }

    #[tokio::test]
    async fn other_tools_keep_their_local_implementation_over_the_mount() {
        let fake = FakeTransport {
            execs: std::sync::Mutex::new(Vec::new()),
        };
        let backend = ContainerBackend::new("alice", std::sync::Arc::new(fake));
        let definition = crate::tool_runtime::pipeline::ToolDefinition {
            name: "file_read",
            ..shell_definition()
        };
        let result = backend
            .execute(&definition, shell_context(ExecutionHost::Container))
            .await;
        assert_eq!(result["local"], true, "the mount path stays local");
    }

    #[tokio::test]
    async fn an_accountless_session_answers_the_fixed_sentence() {
        let fake = FakeTransport {
            execs: std::sync::Mutex::new(Vec::new()),
        };
        let backend = ContainerBackend::new("", std::sync::Arc::new(fake));
        let result = backend
            .execute(&shell_definition(), shell_context(ExecutionHost::Container))
            .await;
        assert_eq!(
            result["error"],
            "The container execution backend is not available on this host yet."
        );
    }
}
