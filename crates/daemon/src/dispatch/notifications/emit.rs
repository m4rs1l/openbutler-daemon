//! `notifications.emit`: validate, store under the caller's account,
//! then push the live frame to that account's other connections.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};

use super::super::{DispatchState, Host, failure, success};

/// `notifications.emit`: parse the payload the contract documents, let
/// the service validate, redact and store it under the caller's
/// account, then push the live frame to that account's other
/// connections. The record is the truth; the push is best effort —
/// a dropped frame still leaves the inbox correct.
pub(crate) fn emit(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    let payload: openbutler_protocol::payloads::integrations::NotificationsEmitPayload =
        match request.parse() {
            Ok(payload) => payload,
            Err(error) => return failure(request, error.to_string()),
        };
    let kind = payload.kind;
    let title = payload.title;
    let body = payload.body;
    let level = payload.level;
    let session = payload.session;
    let dedupe_key = payload.dedupe_key;
    let extra = payload.extra;
    let emit = crate::notifications::Emit {
        kind,
        level,
        title,
        body,
        session,
        dedupe_key,
        extra,
        source: state.actor().to_owned(),
        user_id: state.user().to_owned(),
    };
    let recipient = state.user().to_owned();
    match crate::notifications::emit(data_dir, emit) {
        Ok((view, deduped)) => {
            let requester = state.sink.clone();
            let delivered = host.clients().broadcast_notification(
                &view.title,
                &view.body,
                requester.as_ref(),
                Some(recipient.as_str()),
            );
            success(
                request,
                serde_json::json!({
                    "id": view.id,
                    "deduped": deduped,
                    "notification": view,
                    "delivered": delivered,
                }),
            )
        }
        Err(error) => failure(request, error),
    }
}
