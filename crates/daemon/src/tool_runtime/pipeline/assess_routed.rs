//! The routed gate: a remote workspace's scope is decided
//! daemon-side, lexically, before the gate sees the call.
//!
//! Since the bridge redesign (2026-12-12) the origin executor is a
//! tool-independent runner: it answers no classify probes. The
//! daemon computes scope from the declared workspace root string
//! and the call's target paths — no origin filesystem contact —
//! and only decomposable workspace tools route at all; daemon-world
//! tools (sessions, the question channel) keep the local gate over
//! their own definitions.

use openbutler_protocol::session::ExecutionHost;

use super::{GateDecision, ToolCallContext, ToolDefinition};

/// The gate with routing folded in: a remote workspace's
/// decomposable calls classify lexically against the declared
/// root, and an origin that never answers fails the job here —
/// before the proposal — with the pinned sentence.
/// `daemon_origin` is this install's machine id (same-machine
/// workspaces stay local).
pub async fn assess_routed(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    daemon_origin: &str,
) -> Result<GateDecision, crate::tool_runtime::execution::BackendFailure> {
    use crate::executor::{RouteDecision, route_origin};
    use crate::tool_runtime::execution::BackendFailure;

    // Decomposable remote calls always classify lexically and run
    // the scoped inner gate over that scope — the approval policy
    // (never included) applies inside it, after the state refusal;
    // the danger exemption is the sandbox axis there, not an early
    // arm here. A container runs on this daemon's machine whatever
    // the record says, so only client-hosted calls route.
    if context.host != ExecutionHost::Client {
        return Ok(super::assess::assess(definition, context));
    }
    match route_origin(&context.origin, daemon_origin, &context.origin_registry) {
        // The origin string alone never earns local execution: only a
        // record stamped machine-locally (or grandfathered) may run
        // here; anything else is unreachable, fail-closed.
        RouteDecision::Local if context.local_ok => Ok(super::assess::assess(definition, context)),
        RouteDecision::Local => Err(BackendFailure::OriginUnreachable),
        RouteDecision::Offline => Err(BackendFailure::OriginUnreachable),
        RouteDecision::Remote(handle) => {
            if !crate::executor::binding_allows(
                &context.origin,
                &context.account_id,
                &context.origin_registry,
            ) {
                return Err(BackendFailure::OriginUnreachable);
            }
            if crate::tool_runtime::execution::remote::is_decomposable(&definition.name) {
                // The spawn runs on the origin: the boundary fact is
                // the origin's own declared sandbox (hello), consumed
                // here — an origin that declared none is unbounded
                // exactly like a local host without one.
                let bounded = matches!(handle.sandbox.as_str(), "mxc" | "bwrap" | "seatbelt");
                let scope =
                    crate::tool_runtime::execution::remote::remote_scope(&definition.name, context);
                Ok(super::assess::assess_scoped_inner(
                    definition,
                    context,
                    scope,
                    false,
                    Some(bounded),
                ))
            } else {
                // Daemon-world tool: the gate reads its own definition
                // hook over daemon state, exactly as a local call.
                Ok(super::assess::assess(definition, context))
            }
        }
    }
}
