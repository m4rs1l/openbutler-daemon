//! The turn kernel: the only place that knows all parts of a turn —
//! admission, the model stream, tool execution between steps, and
//! settlement. Subdomains depend on kernel types and their own port
//! traits, never on each other; cross-subdomain work goes through here.

pub(super) mod binding;
pub(super) mod drain;
pub(super) mod execution;
pub(super) mod settle;
pub(super) mod turn;
