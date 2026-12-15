//! Auto-review: the gate's own judgement for `auto-review` mode.
//!
//! The mode exists because `workspace` mode answers one question — "is the call
//! inside the workspace?" — and therefore runs a destructive command inside the
//! folder unattended. The judgement is built in two layers, cheapest first:
//!
//! 1. [`policy`]: deterministic rules that either prove a call read-only or
//!    refuse to judge it. No model, no latency, and every rule is a test
//!    fixture.
//! 2. The model reviewer (the source's `auto-review.ts`): **not ported yet**. It
//!    needs a schema-constrained sidecar call, which is a door-contract change;
//!    until that lands the gate treats "not proven safe" as "ask the owner".
//!
//! Divergence from the source, deliberate and recorded: without a reviewer the
//! mode is a *prover*, not a judge — it auto-approves only what it can prove
//! read-only and escalates everything else. That is strictly safer than
//! `workspace` mode (which approves everything inside the workspace) and it
//! never auto-approves something it cannot reason about. When the reviewer
//! lands it inherits exactly the [`policy::Judgement::Escalate`] tail.

pub mod approvals;
pub mod cache;
pub mod decision;
pub mod policy;
pub mod prompt;
pub mod request;
pub mod reviewer;

use crate::tool_runtime::pipeline::{GateDecision, GateReason, ToolCallContext, ToolDefinition};
use crate::tool_runtime::workspace_scope::WorkspaceScope;

/// The gate's answer for `auto-review` mode.
pub fn gate(definition: &ToolDefinition, context: &ToolCallContext) -> GateDecision {
    gate_scoped(definition, context, (definition.scope)(context))
}

/// The same gate over an already-known scope — the origin's classify
/// answer for a remote call (spec: remote client executor, faz8a task
/// 5); the judgement itself never changes.
pub fn gate_scoped(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
) -> GateDecision {
    match scope {
        // Outside the workspace the answer does not depend on the mode.
        WorkspaceScope::Outside => GateDecision::NeedsApproval {
            gate_reason: GateReason::OutsideWorkspace,
        },
        WorkspaceScope::Unknown => GateDecision::NeedsApproval {
            gate_reason: GateReason::UnknownScope,
        },
        // The state set never reaches the policy judgement: it is not
        // approvable in any mode.
        WorkspaceScope::State => GateDecision::Refused {
            message: crate::self_protected::REFUSAL.to_owned(),
        },
        WorkspaceScope::Workspace => match policy::judge(&definition.name, &context.input) {
            policy::Judgement::Proven => GateDecision::AutoApproved,
            // `manual-review` is the source's own reason for "a scope that
            // neither auto-approves nor classifies" (registry L349); it fits
            // exactly here, so the reason vocabulary stays closed.
            policy::Judgement::Escalate => GateDecision::NeedsApproval {
                gate_reason: GateReason::ManualReview,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use crate::tool_runtime::pipeline::GateReason;

    use super::gate;
    use crate::settings::ApprovalMode;
    use crate::tool_runtime::pipeline::{
        GateDecision, ToolCallContext, ToolDefinition, ToolFuture,
    };
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    use openbutler_protocol::session::ExecutionHost;

    fn definition(scope: WorkspaceScope) -> ToolDefinition {
        fn workspace(_: &ToolCallContext) -> WorkspaceScope {
            WorkspaceScope::Workspace
        }
        fn outside(_: &ToolCallContext) -> WorkspaceScope {
            WorkspaceScope::Outside
        }
        fn unknown(_: &ToolCallContext) -> WorkspaceScope {
            WorkspaceScope::Unknown
        }
        fn state(_: &ToolCallContext) -> WorkspaceScope {
            WorkspaceScope::State
        }
        fn execute(_: &ToolCallContext) -> ToolFuture {
            Box::pin(async { json!({}) })
        }
        let scope_fn: fn(&ToolCallContext) -> WorkspaceScope = match scope {
            WorkspaceScope::Workspace => workspace,
            WorkspaceScope::Outside => outside,
            WorkspaceScope::Unknown => unknown,
            WorkspaceScope::State => state,
        };
        ToolDefinition {
            provider_id: "openbutler".into(),
            name: "execute_command".into(),
            description: String::new(),
            parameters: json!({}),
            effect_json: "{}",
            max_result_chars: 16_000,
            scope: scope_fn,
            execute,
        }
    }

    fn context(command: &str) -> ToolCallContext {
        ToolCallContext {
            input: json!({ "command": command }),
            timeout_seconds: 60,
            approval_mode: ApprovalMode::AutoReview,
            workspace_root: PathBuf::from("."),
            host: ExecutionHost::Client,
            scratch_root: PathBuf::from("."),
            data_dir: PathBuf::from("."),
            account_id: String::new(),
            sessions_unrestricted: false,
            origin: String::new(),
            local_ok: false,
            trusted_paths: Vec::new(),
            native_boundary: false,
            session_id: "ses-000000001".to_owned(),
            command_shell: None,
            ask: None,
            stop: None,
            mcp: None,
            output_sink: None,
            origin_registry: std::sync::Arc::new(crate::executor::OriginRegistry::default()),
            logger: crate::logging::Logger::discarded(),
        }
    }

    #[test]
    fn a_proven_reader_inside_the_workspace_runs_unattended() {
        assert_eq!(
            gate(
                &definition(WorkspaceScope::Workspace),
                &context("ls -la src")
            ),
            GateDecision::AutoApproved
        );
    }

    #[test]
    fn everything_else_asks_the_owner() {
        assert_eq!(
            gate(
                &definition(WorkspaceScope::Workspace),
                &context("rm -rf build")
            ),
            GateDecision::NeedsApproval {
                gate_reason: GateReason::ManualReview
            }
        );
        // Outside and unknown scopes keep the workspace mode's reasons: the
        // mode must not widen the door.
        assert_eq!(
            gate(&definition(WorkspaceScope::Outside), &context("ls")),
            GateDecision::NeedsApproval {
                gate_reason: GateReason::OutsideWorkspace
            }
        );
        assert_eq!(
            gate(&definition(WorkspaceScope::Unknown), &context("ls")),
            GateDecision::NeedsApproval {
                gate_reason: GateReason::UnknownScope
            }
        );
    }
}
