//! Routing: where a call with a workspace origin runs.

use super::registry::{OriginHandle, OriginRegistry};

/// Where a call with this workspace origin runs (spec: remote client
/// executor, faz8a task 4).
#[derive(Debug)]
pub enum RouteDecision {
    /// This daemon's own machine — or a legacy record with no origin.
    Local,
    /// A subscribed origin's live pump.
    Remote(OriginHandle),
    /// The origin is known but no executor answered: the caller
    /// produces the pinned missing-origin sentence.
    Offline,
}

/// Picks the backend for a workspace origin. Pure: registry reads
/// only — the daemon's own machine and the empty origins legacy
/// records carry never route remote.
pub fn route_origin(
    origin: &str,
    daemon_origin: &str,
    executors: &OriginRegistry,
) -> RouteDecision {
    if origin.is_empty() || origin == daemon_origin {
        return RouteDecision::Local;
    }
    match executors.get(origin) {
        Some(handle) => RouteDecision::Remote(handle),
        None => RouteDecision::Offline,
    }
}

/// Whether `account_id` may route work to `origin`: the use side of
/// the subscribe binding. A workspace record may name another
/// machine's origin at attach, but calls run only when the record's
/// owner is the account that claimed that origin — a member cannot
/// point its record at a victim's subscribed executor and have jobs
/// run as the victim's OS user. An unbound slot (no recorded claim)
/// keeps the historical route.
pub fn binding_allows(origin: &str, account_id: &str, executors: &OriginRegistry) -> bool {
    match executors.binding(origin) {
        None => true,
        Some(binding) => binding.account_id == account_id,
    }
}
