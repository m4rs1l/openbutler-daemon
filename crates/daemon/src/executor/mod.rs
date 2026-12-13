//! Origin subscriptions: which executor is listening for which origin.
//!
//! In-memory only (spec: remote client executor, faz8a task 3): the
//! registry never persists and never holds secrets — a slot exists
//! exactly while the origin's connection does. One live executor per
//! origin: a newer subscribe from the **same account** displaces the
//! older handle, which closes its channel, so the displaced pump exits
//! on its next receive instead of stealing jobs. A subscribe from a
//! different account never displaces: the claim the connection proved
//! at admission owns the origin until its pump ends.
//!
//! The serve side — dial, pump, command running, lifecycle,
//! self-update — lives in the `openbutler-executor` repository since
//! the 2026-12-12 bridge redesign: the executor is a
//! tool-independent runner (one command in, streamed output out);
//! this module keeps only the daemon's registry, routing and the
//! refusal sentences the door speaks.

pub mod registry;
pub mod routing;

/// The pinned failure for a workspace whose origin never answers
/// (spec: remote client executor, faz8a task 5) — produced at route
/// time and reused verbatim when a routed call cannot reach its origin.
pub const MISSING_ORIGIN_SENTENCE: &str = "The origin machine for this workspace is offline: start its executor with openbutler executor start.";

/// No common wire version at hello because the executor is behind
/// (packaging spec section 7): the sentence names its fix.
pub const HELLO_REFUSED_EXECUTOR_STALE: &str = "No common executor protocol version. Update the executor (openbutler executor update), then reconnect.";
/// No common wire version at hello because the daemon is behind:
/// updating the executor can never fix this direction.
pub const HELLO_REFUSED_DAEMON_STALE: &str =
    "No common executor protocol version. Update the daemon, then reconnect.";

/// The executor-door wire versions this daemon speaks. The executor
/// negotiates against this range at hello; widening it is the one
/// place a future executor-door protocol version joins. Independent
/// of the client door's `DAEMON_PROTOCOL_VERSION`.
pub const PROTOCOL_MIN: u32 = openbutler_protocol::job::EXECUTOR_PROTOCOL_VERSION;
/// See [`PROTOCOL_MIN`].
pub const PROTOCOL_MAX: u32 = openbutler_protocol::job::EXECUTOR_PROTOCOL_VERSION;

pub use registry::{
    OriginBinding, OriginHandle, OriginRegistry, SubscribeOutcome, drain_waiters, registry,
};
pub use routing::{RouteDecision, binding_allows, route_origin};
