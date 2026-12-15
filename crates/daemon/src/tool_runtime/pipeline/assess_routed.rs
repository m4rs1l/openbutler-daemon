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

/// Whether an origin's declared sandbox word names a real boundary.
/// The hello words are the probed backends (`mxc` / `bwrap` /
/// `seatbelt`) and, per executed job shape, their read-only
/// compounds (`mxc-read-only`, `bwrap-read-only`,
/// `seatbelt-read-only`, plain `read-only`) — every `*-read-only`
/// word is a bound execution. `plain`, `none` and the undeclared
/// empty word are unbounded: the executor ran without a boundary,
/// which under a danger session is the user's explicit choice the
/// gate already honors on the sandbox axis, never a missing probe.
pub(crate) fn origin_is_bounded(sandbox: &str) -> bool {
    matches!(sandbox, "mxc" | "bwrap" | "seatbelt" | "read-only") || sandbox.ends_with("-read-only")
}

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
                let bounded = origin_is_bounded(&handle.sandbox);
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

#[cfg(test)]
mod tests {
    use super::origin_is_bounded;

    #[test]
    fn probed_backends_are_bounded() {
        for word in ["mxc", "bwrap", "seatbelt"] {
            assert!(origin_is_bounded(word), "{word} must read bounded");
        }
    }

    #[test]
    fn read_only_compounds_are_bounded() {
        for word in [
            "read-only",
            "mxc-read-only",
            "bwrap-read-only",
            "seatbelt-read-only",
        ] {
            assert!(origin_is_bounded(word), "{word} must read bounded");
        }
    }

    #[test]
    fn plain_none_and_undeclared_are_unbounded() {
        for word in ["plain", "none", ""] {
            assert!(!origin_is_bounded(word), "{word} must read unbounded");
        }
    }
}
