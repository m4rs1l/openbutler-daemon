//! `whoami`: who this connection is, stated by the host.

use openbutler_protocol::DaemonRequest;
use serde_json::json;

use crate::dispatch::success;
use crate::dispatch::{DispatchState, Host};

/// Who this connection is: the host states it - the account (or
/// the machine on the pipe), its role, the door it came through,
/// and the keys it holds. The client renders the line; the flags
/// add the rest.
pub fn whoami(
    host: &Host,
    state: &DispatchState,
    request: &DaemonRequest,
) -> openbutler_protocol::DaemonResponse {
    // Who the acting connection is: the account and role it
    // carries - on a remote door and on a pipe connection that
    // signed in. Only a sessionless local connection is the
    // machine itself; "remote or not" is `info`'s question,
    // not this one's.
    let (line, user, role, door) = if state.remote || state.has_session() {
        let mut user = state.user().to_owned();
        let mut device = String::new();
        if let Some(entry) = state.roster_id.and_then(|id| host.clients().attachment(id)) {
            if !entry.user.is_empty() {
                user = entry.user;
            }
            device = entry.device;
        }
        let who = if device.is_empty() {
            user.clone()
        } else {
            format!("{user} ({device})")
        };
        let door = if state.remote { "tcp" } else { "pipe" };
        (
            format!("{who} — {} — via {door}", state.role()),
            user,
            state.role().to_owned(),
            door,
        )
    } else {
        (
            "local admin — via pipe".to_owned(),
            String::new(),
            String::new(),
            "pipe",
        )
    };
    success(
        request,
        json!({
            "line": line,
            "user": user,
            "role": role,
            "door": door,
            "keys": state.capabilities(),
        }),
    )
}
