//! The session-control actions — `send`, `approve`, `stop`, `compact`,
//! `queue`, `answer`, `select-model`: every arm that validates a payload
//! and reaches the turn executor through a seam. The router wraps each
//! result in the envelope; nothing here builds responses.

use openbutler_protocol::entry::UserEntrySource;
use serde_json::{Value, json};

use super::{
    CHAT_NOT_FOUND, DispatchState, Host, NO_PENDING_APPROVAL, NO_PENDING_QUESTION, NO_RUNNING_TASK,
    SESSION_NOT_YOURS, prepare_send, record_pick_in_settings, schedule,
};
use crate::agent::{ControlOutcome, QueueAction};

/// Ownership scope for every session-control action: sending into,
/// stopping, compacting, steering or deciding inside another
/// account's session is acting inside it, so the acting account
/// must own it — the one identity predicate
/// (`DispatchState::session_scope`), on every door. An unreadable
/// stamp answers empty and refuses: fail closed.
fn owns_session(data_dir: &std::path::Path, state: &DispatchState, session_id: &str) -> bool {
    match state.session_scope() {
        super::SessionScope::Unrestricted => true,
        super::SessionScope::OwnedBy(user) => {
            crate::store::sessions::owner_of(data_dir, session_id) == user.as_str()
        }
    }
}

/// `session.send`: validate the message, prepare the turn, accept
/// first and run in the background — the legacy fire-and-forget.
pub fn send(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::session::SessionSendPayload =
        request.parse().map_err(|error| error.to_string())?;
    let message = payload.message;
    let parsed = super::session_send::parse_queued_message(&message)?;
    let Some(session_id) = state.current_session.clone() else {
        return Err(CHAT_NOT_FOUND.to_owned());
    };
    if !owns_session(data_dir, state, &session_id) {
        return Err(SESSION_NOT_YOURS.to_owned());
    }
    let source = state.client_kind.unwrap_or(UserEntrySource::Terminal);
    let turn = prepare_send(
        host,
        data_dir,
        &session_id,
        parsed.text,
        parsed.images,
        source,
    )
    // No prefix: prepare errors already carry their user-facing
    // sentence (chat missing, provider not configured, credential
    // store unavailable); dressing them as send failures misleads.
    ?;
    let Some(executor) = host.executor() else {
        return Err("Could not send the message: the host has no turn executor.".to_owned());
    };
    // The legacy contract: accept first, run in the background.
    executor.spawn_turn(session_id, turn);
    Ok(json!({ "accepted": true }))
}

/// `session.approve`: resolve the pending approval (id-guarded).
/// Accepted only when a pending approval actually matched; a stale
/// id or a finished turn is a refusal with its own sentence. The
/// session must belong to the acting account (see `owns_session`).
pub fn approve(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    // `parseApprovalDecision` + `requireString(approvalId, 64)`
    // (daemon-host L3525-3531), then the seam decides.
    let payload: openbutler_protocol::payloads::session::SessionApprovePayload =
        request.parse().map_err(|error| error.to_string())?;
    let approved = payload.decision;
    let approval_id = payload.approval_id;
    let Some(session_id) = state.current_session.clone() else {
        return Err(CHAT_NOT_FOUND.to_owned());
    };
    if !owns_session(data_dir, state, &session_id) {
        return Err(SESSION_NOT_YOURS.to_owned());
    }
    let Some(executor) = host.executor() else {
        return Err("The host has no turn executor.".to_owned());
    };
    match executor.approve(&session_id, &approval_id, approved) {
        ControlOutcome::Applied => Ok(json!({ "accepted": true })),
        ControlOutcome::StaleId => Err(NO_PENDING_APPROVAL.to_owned()),
        ControlOutcome::NoRunner => Err(NO_RUNNING_TASK.to_owned()),
    }
}

/// `session.stop`: stop the active turn; a schedule lane also moves
/// its stop generation and, without `keepQueue`, drops its pending
/// events with the source's sentence.
pub fn stop(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    // Source (daemon-host L3552 → stopPersistentRun → stopNamedRun
    // L2271): fire-and-forget `stop` with `keepQueue`/`holdQueue` as
    // plain `=== true` checks — no validation. A persistent lane also
    // moves its stop generation (refusing a firing captured before
    // this stop) and, without `keepQueue`, its pending events go
    // `ignored` with the source's sentence.
    let payload: openbutler_protocol::payloads::session::SessionStopPayload =
        request.parse().map_err(|error| error.to_string())?;
    let Some(executor) = host.executor() else {
        return Err("The host has no turn executor.".to_owned());
    };
    if let Some(session_id) = state.current_session.clone() {
        if !owns_session(data_dir, state, &session_id) {
            return Err(SESSION_NOT_YOURS.to_owned());
        }
        let keep_queue = payload.keep_queue == Some(true);
        // The source resolves the controller back to its persistent
        // key; this build scans the schedule state map for the
        // session it minted.
        let lane_key = schedule::persistent_lane_key(data_dir, &session_id);
        if let Some(lane_key) = lane_key.as_deref() {
            if !keep_queue {
                host.bump_stop_generation(lane_key);
            }
            // The source's cancel runs inside the handler — its failure
            // fails the request (never a silent skip).
            schedule::cancel_pending_schedule_events(data_dir, lane_key, keep_queue)?;
        }
        // Accepted only when a runner was actually asked to stop.
        return match executor.stop(&session_id, keep_queue) {
            ControlOutcome::Applied => Ok(json!({ "accepted": true })),
            ControlOutcome::NoRunner | ControlOutcome::StaleId => Err(NO_RUNNING_TASK.to_owned()),
        };
    }
    Err(CHAT_NOT_FOUND.to_owned())
}

/// `session.compact`: run or defer the session's compaction — the
/// controller owns the deferral.
pub fn compact(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    // Source (daemon-host L3514): `recovery` is validated when present
    // and the request is fire-and-forget — the controller owns
    // deferral (queued while a run is busy).
    let payload: openbutler_protocol::payloads::session::SessionCompactPayload =
        request.parse().map_err(|error| error.to_string())?;
    let recovery = payload.recovery;
    let Some(executor) = host.executor() else {
        return Err("The host has no turn executor.".to_owned());
    };
    let Some(session_id) = state.current_session.clone() else {
        return Err(CHAT_NOT_FOUND.to_owned());
    };
    if !owns_session(data_dir, state, &session_id) {
        return Err(SESSION_NOT_YOURS.to_owned());
    }
    // Deferral is acceptance here: the controller queues the
    // compaction behind a busy run, and a setup failure inside it
    // surfaces as a session notice, never as this answer.
    executor.compact(session_id, recovery);
    Ok(json!({ "accepted": true }))
}

/// `session.queue`: steer or remove one queued message through the
/// seam; the runner's refusals are this action's error text.
pub fn queue(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    // Source (daemon-host L3544-3552): requireString(sessionId, 64) +
    // requireString(messageId, 64) + the closed `queueAction` set,
    // then manage through the seam — the runner's refusals are this
    // action's error text.
    let payload: openbutler_protocol::payloads::session::SessionQueuePayload =
        request.parse().map_err(|error| error.to_string())?;
    let session_id = payload.session_id;
    let message_id = payload.message_id;
    let action = match payload.queue_action.as_str() {
        "steer" => QueueAction::Steer,
        "remove" => QueueAction::Remove,
        _ => return Err("Invalid queue action.".to_owned()),
    };
    if state.current_session.as_deref() != Some(session_id.as_str()) {
        return Err("The active session has changed.".to_owned());
    }
    if !owns_session(data_dir, state, &session_id) {
        return Err(SESSION_NOT_YOURS.to_owned());
    }
    let Some(executor) = host.executor() else {
        return Err("The host has no turn executor.".to_owned());
    };
    executor
        .manage_queue(&session_id, &message_id, action)
        .map(|()| json!({ "accepted": true }))
}

/// `session.answer`: resolve the waiting question (id-guarded,
/// `None` dismisses). Accepted only when a pending question actually
/// matched. The session must belong to the acting account (see
/// `owns_session`).
pub fn answer(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    // Source (daemon-host L3532-3544): requireString(questionId, 64) +
    // the two answer shapes, then accept immediately.
    let payload: openbutler_protocol::payloads::session::SessionAnswerPayload =
        request.parse().map_err(|error| error.to_string())?;
    let question_id = payload.question_id;
    let answer = payload.answer;
    let Some(executor) = host.executor() else {
        return Err("The host has no turn executor.".to_owned());
    };
    let Some(session_id) = state.current_session.clone() else {
        return Err(CHAT_NOT_FOUND.to_owned());
    };
    if !owns_session(data_dir, state, &session_id) {
        return Err(SESSION_NOT_YOURS.to_owned());
    }
    match executor.answer(&session_id, &question_id, answer) {
        ControlOutcome::Applied => Ok(json!({ "accepted": true })),
        ControlOutcome::StaleId => Err(NO_PENDING_QUESTION.to_owned()),
        ControlOutcome::NoRunner => Err(NO_RUNNING_TASK.to_owned()),
    }
}

/// `session.select-model`: the pick waits at the turn boundary;
/// remembering it in settings is best effort — a failed remember
/// logs and still answers accepted.
pub fn select_model(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    // Source (daemon-host L3559-3581): requireString(providerId, 256) +
    // requireString(modelId, 512), the pick waits at the turn
    // boundary, and the settings record is best effort — a failed
    // remember logs and still answers accepted.
    let payload: openbutler_protocol::payloads::session::SessionSelectModelPayload =
        request.parse().map_err(|error| error.to_string())?;
    let provider_id = payload.provider_id;
    let model_id = payload.model_id;
    if let Some(session_id) = state.current_session.clone() {
        if !owns_session(data_dir, state, &session_id) {
            return Err(SESSION_NOT_YOURS.to_owned());
        }
        host.queue_model_pick(&session_id, provider_id.clone(), model_id.clone());
    }
    // Remembering the pick writes the host-global settings file: an
    // unrestricted caller (machine identity or `sessions.any`)
    // teaches the shared picker; a scoped member's pick still lands
    // for its own session above without mutating host state.
    if state.session_scope() != super::SessionScope::Unrestricted {
        return Ok(json!({ "accepted": true }));
    }
    match record_pick_in_settings(data_dir, &provider_id, &model_id) {
        Ok(()) => {
            // Refresh the host copy so the next read sees the
            // remembered list (the source reloads lazily).
            if let Err(error) = host.reload_settings(data_dir) {
                host.logger().warn(
                    "session.model_record_failed",
                    serde_json::json!({"provider": provider_id, "model": model_id, "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                );
            }
        }
        Err(message) => host.logger().warn(
            "session.model_record_failed",
            serde_json::json!({"provider": provider_id, "model": model_id, "error": message})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        ),
    }
    Ok(json!({ "accepted": true }))
}
