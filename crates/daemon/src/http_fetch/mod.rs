//! One bounded HTTP GET, shared by the catalog fetch and the update
//! check. The transport rules live in the shared `openbutler-update`
//! core; this module is the crate-local spelling its callers use.

pub(crate) use openbutler_update::{FetchError, get_bounded};
