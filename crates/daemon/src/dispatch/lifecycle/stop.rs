//! `stop`: signal the replacement, broadcast, and shut down after the ack.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::json;

use super::super::{DispatchState, Host, failure, success};

pub(crate) fn stop(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    request: &DaemonRequest,
) -> openbutler_protocol::DaemonResponse {
    // The source's `typeof` gate (daemon-host.ts L3192): any value
    // that is not a boolean is refused, null included; an absent
    // flag is an ordinary stop. The typed parse keeps the gate.
    let payload: openbutler_protocol::payloads::identity::StopPayload = match request.parse() {
        Ok(payload) => payload,
        Err(error) => return failure(request, error.to_string()),
    };
    let restarting = payload.restart;
    // The replacement comes up at this host's exit: it waits on
    // the start lock this host holds and boots the moment the
    // shutdown releases it. A failed spawn is a refusal, never a
    // dead host - nothing was announced and nothing shuts down.
    if restarting {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                return failure(
                    request,
                    format!("Could not locate the running build: {error}"),
                );
            }
        };
        let spawn = state
            .restart_spawn
            .unwrap_or(crate::update::spawn_for_restart);
        if let Err(error) = spawn(&exe) {
            return failure(request, error);
        }
    }
    // Every other admitted connection hears the stop; the requester
    // reads it in its own response. The source's restart-only
    // reattach state keys (`host.restart.workspace:<key>`) belong to
    // the attach runtime this build does not have yet.
    if restarting {
        // A warm restart carries the host over itself: any earlier
        // operator stop no longer applies.
        if let Err(error) = crate::supervisor::clear_user_stopped(data_dir) {
            return failure(request, error);
        }
    } else {
        // An ordinary stop is a decision the health pass must not
        // undo five seconds later. Unrecorded, it would be: refuse
        // the stop instead of pretending it was recorded.
        if let Err(error) = crate::supervisor::mark_user_stopped(data_dir) {
            return failure(request, error);
        }
    }
    let requester = state.sink.clone();
    host.clients().broadcast_notification(
        if restarting {
            "OpenButler host restarting"
        } else {
            "OpenButler host stopping"
        },
        if restarting {
            "Sessions will be saved. Reconnecting after the host restarts."
        } else {
            "The owner requested a shutdown."
        },
        requester.as_ref(),
        None,
    );
    host.logger().info(
        "host.log",
        serde_json::json!({"message": format!("OpenButler host {} requested over IPC.", if restarting { "restart" } else { "stop" })}).as_object().cloned().unwrap_or_default(),
    );
    // The connection performs the request after the ack is written
    // (the source wrote the response, then asked for the stop on
    // the next tick; exiting first would lose the answer).
    state.shutdown_after_response = true;
    success(request, json!({ "stopping": true }))
}
