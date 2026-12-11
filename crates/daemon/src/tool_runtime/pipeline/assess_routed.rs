//! The routed gate: classify through the origin before deciding.

use openbutler_protocol::session::ExecutionHost;

use super::{GateDecision, ToolCallContext, ToolDefinition};
use crate::settings::ApprovalMode;

/// The gate with the origin's classify folded in: a remote workspace
/// classifies through its subscribed origin before the gate sees it,
/// and an origin that never answers fails the job here — before the
/// proposal — with the pinned sentence. `daemon_origin` is this
/// install's machine id (same-machine workspaces stay local).
pub async fn assess_routed(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    daemon_origin: &str,
) -> Result<GateDecision, crate::tool_runtime::execution::BackendFailure> {
    use crate::executor::{RouteDecision, registry, route_origin};
    use crate::tool_runtime::execution::{BackendFailure, RemoteExecutorBackend, ToolBackend};
    // Full-access never consults scope, so it never pays for a probe;
    // a container runs on this daemon's machine whatever the record
    // says, so only client-hosted calls route.
    if context.approval_mode == ApprovalMode::FullAccess || context.host != ExecutionHost::Client {
        return Ok(super::assess::assess(definition, context));
    }
    match route_origin(&context.origin, daemon_origin, registry()) {
        // The origin string alone never earns local execution: only a
        // record stamped machine-locally (or grandfathered) may run
        // here; anything else is unreachable, fail-closed.
        RouteDecision::Local if context.local_ok => Ok(super::assess::assess(definition, context)),
        RouteDecision::Local => Err(BackendFailure::OriginUnreachable),
        RouteDecision::Offline => Err(BackendFailure::OriginUnreachable),
        RouteDecision::Remote(handle) => {
            if !crate::executor::binding_allows(&context.origin, &context.account_id, registry()) {
                return Err(BackendFailure::OriginUnreachable);
            }
            let backend = RemoteExecutorBackend::new(handle);
            match backend.classify(definition, context).await {
                // The spawn runs on the origin, so the local boundary
                // requirement does not apply (see `assess_scoped_inner`).
                Some(scope) => Ok(super::assess::assess_scoped_inner(
                    definition, context, scope, false,
                )),
                None => Err(BackendFailure::OriginUnreachable),
            }
        }
    }
}
