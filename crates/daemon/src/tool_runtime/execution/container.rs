//! The backend that runs tool calls in the account's container (spec
//! phase 5's `host=container` path): `execute_command` travels as an
//! exec through the control plane, every other tool runs through its
//! own local function over the shared workspace mount — the mount is
//! the container's window into the same tree.
//!
//! The backend never opens a socket: it drives the same validated
//! transport seam the plane exposes.

use super::{ExecutionHost, ToolBackend};
use crate::sandbox::{DockerTransport, SandboxTransport, UNAVAILABLE, container_name};
use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};

/// Runs calls for one account's container. `account_id` empty means a
/// local session with no signed-in owner: the container path answers
/// the fixed unavailable sentence instead of guessing an account.
pub struct ContainerBackend {
    account_id: String,
    transport: std::sync::Arc<dyn SandboxTransport>,
    /// Environment additions for every exec (the restricted-mode
    /// proxy variables; empty in every other mode).
    proxy_env: Vec<String>,
}

impl ContainerBackend {
    /// The backend with the platform transport for one account.
    pub fn new(
        account_id: impl Into<String>,
        transport: std::sync::Arc<dyn SandboxTransport>,
    ) -> Self {
        Self {
            account_id: account_id.into(),
            transport,
            proxy_env: Vec::new(),
        }
    }

    /// The docker-backed constructor; the client is lazy, so a host
    /// without an engine answers the unavailable sentence on first use.
    pub fn with_docker(
        account_id: impl Into<String>,
        data_dir: &std::path::Path,
        logger: &crate::logging::Logger,
    ) -> Result<Self, String> {
        let account_id = account_id.into();
        let state = crate::settings::sandbox::load_account_sandbox(data_dir, &account_id, logger)
            .unwrap_or_default();
        let proxy_env = if state.network == crate::settings::sandbox::SandboxNetworkMode::Restricted
        {
            crate::settings::sandbox::proxy_env(&account_id)
        } else {
            Vec::new()
        };
        Ok(Self {
            account_id,
            transport: std::sync::Arc::new(DockerTransport::connect()?),
            proxy_env,
        })
    }
}

impl ToolBackend for ContainerBackend {
    fn host(&self) -> ExecutionHost {
        ExecutionHost::Container
    }

    fn execute(&self, definition: &ToolDefinition, ctx: ToolCallContext) -> ToolFuture {
        // Only the shell travels: every other tool reads and writes the
        // same workspace tree through the mount, with its own local
        // implementation (scope checks and all).
        if definition.name != "execute_command" {
            return (definition.execute)(&ctx);
        }
        let account_id = self.account_id.clone();
        let transport = std::sync::Arc::clone(&self.transport);
        let proxy_env = self.proxy_env.clone();
        Box::pin(async move {
            let Some(command) = ctx.input.get("command").and_then(|value| value.as_str()) else {
                return serde_json::json!({ "status": "invalid", "error": "command must be a string." });
            };
            if account_id.is_empty() {
                return serde_json::json!({ "status": "failed", "error": UNAVAILABLE });
            }
            let name = container_name(&account_id);
            // The workspace mount is the container's window onto the
            // session's tree: an absolute cwd inside it travels, and a
            // relative one starts at `/workspace`.
            let workspace_mount = crate::sandbox::WORKSPACE_TARGET;
            let working_dir = {
                let cwd = ctx
                    .input
                    .get("cwd")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                match cwd {
                    None => Some(workspace_mount.to_owned()),
                    Some(cwd) if std::path::Path::new(cwd).is_absolute() => {
                        // Normalize first (`.`/`..` collapse), then
                        // the segment-aware under-workspace check: a
                        // sibling sharing the string prefix, or a
                        // traversal back out, falls back to the mount
                        // root — the scope gate already refused
                        // outside paths, so this is belt and braces
                        // with the container's own root.
                        match crate::sandbox::normalize_container_cwd(cwd) {
                            Some(normalized) if crate::sandbox::under_workdir(&normalized) => {
                                Some(normalized)
                            }
                            _ => Some(workspace_mount.to_owned()),
                        }
                    }
                    Some(relative) => {
                        match crate::sandbox::normalize_container_cwd(&format!(
                            "{workspace_mount}/{relative}"
                        )) {
                            Some(normalized) if crate::sandbox::under_workdir(&normalized) => {
                                Some(normalized)
                            }
                            _ => Some(workspace_mount.to_owned()),
                        }
                    }
                }
            };
            let argv = ["sh", "-c", command];
            match transport
                .exec_stream(
                    &name,
                    &argv.map(str::to_owned),
                    working_dir.as_deref(),
                    &proxy_env,
                    ctx.output_sink.clone(),
                )
                .await
            {
                Ok(output) => serde_json::json!({
                    "status": if output.exit_code == 0 { "completed" } else { "failed" },
                    "exitCode": output.exit_code,
                    "stdout": crate::tools::execute_command::clean_output(&output.stdout),
                    "stderr": crate::tools::execute_command::clean_output(&output.stderr),
                    "truncated": false,
                }),
                Err(error) => serde_json::json!({ "status": "failed", "error": error }),
            }
        })
    }
}
