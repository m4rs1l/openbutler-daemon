//! `daemon.install` and `daemon.uninstall` - the login entry, written by the
//! host. The client asks over the local pipe; every string the platform
//! receives (Run command line, value name, unit text) and the guard that
//! refuses a foreign value live in [`crate::autostart`], beside the process
//! that registers itself.

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

/// `daemon.install`: register this host binary at sign-in. No payload today -
/// the entry names the very process answering the request, so a caller cannot
/// point the login at another program.
pub(super) fn install(request: &DaemonRequest) -> Result<Value, String> {
    let _ = request;
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let sentence = crate::autostart::install(&crate::autostart::Entry::new(program))?;
    Ok(json!({ "sentence": sentence }))
}

/// `daemon.uninstall`: remove this host's login entry. Idempotent: nothing to
/// remove is still success, and an entry that belongs to another command is
/// refused unchanged by the same guard the install path uses.
pub(super) fn uninstall(request: &DaemonRequest) -> Result<Value, String> {
    let _ = request;
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let sentence = crate::autostart::uninstall(&program)?;
    Ok(json!({ "sentence": sentence }))
}
