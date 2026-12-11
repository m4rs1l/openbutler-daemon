//! `session.load`, `session.entries-range`, `session.find-attachment`:
//! disk-authoritative reads of the connection's current chat.

use std::path::Path;

use openbutler_protocol::session::read;
use openbutler_protocol::{
    DaemonRequest, DaemonResponse, InlineAttachment, SessionEntriesRange, SessionRecordWindow,
};
use serde_json::{Value, json};

use super::super::{
    CHAT_NOT_FOUND, CUSTODIAN_LOAD_ERROR, DEFAULT_LOAD_WINDOW, DispatchState, Host,
    MAX_LOAD_WINDOW, SESSION_NOT_YOURS, failure, load_view, owned_session_ids, session_write,
    success,
};

pub(crate) fn load(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    let session_id = match request
        .parse::<openbutler_protocol::payloads::session::SessionLoadPayload>()
        .map(|payload| payload.session_id)
    {
        Err(error) => return failure(request, error.to_string()),
        Ok(session_id) => session_id,
    };
    // Ownership scope first: the id must belong to the acting
    // account before the record is opened at all.
    if let Some(ids) = owned_session_ids(data_dir, state)
        && !ids.contains(&session_id)
    {
        return failure(request, SESSION_NOT_YOURS.to_owned());
    }
    let entries_window = match request.payload.get("entriesWindow") {
        None | Some(Value::Null) => DEFAULT_LOAD_WINDOW,
        Some(value) => match value.as_i64() {
            Some(window) if (1..=MAX_LOAD_WINDOW).contains(&window) => window,
            _ => {
                return failure(
                    request,
                    "entriesWindow must be an integer between 1 and 2000.".to_owned(),
                );
            }
        },
    };
    // L3621: loading your own chat answers itself before any
    // gate — the disk read below is this build's snapshot.
    let is_current = state.current_session.as_deref() == Some(session_id.as_str());
    if !is_current {
        if session_id == crate::state::CUSTODIAN_SESSION_ID {
            return failure(request, CUSTODIAN_LOAD_ERROR.to_owned());
        }
        // L3626: switching away from a running chat waits for
        // the run to finish.
        if host.executor().is_some_and(|executor| {
            state
                .current_session
                .as_deref()
                .is_some_and(|current| executor.is_busy(current))
        }) {
            return failure(
                request,
                "Wait for the current run before switching chats.".to_owned(),
            );
        }
    }
    match load_view(data_dir, &session_id) {
        Some(mut view) => {
            // A tail window, always: one frame can never carry
            // an unbounded transcript. Older entries come from
            // `session.entries-range`.
            let total = view.entries.len() as i64;
            let from = (total - entries_window).max(0);
            let tail = view.entries.split_off(from as usize);
            view.entries = tail;
            state.current_session = Some(session_id);
            // attachChat rebinding (L3633: bindingKey =
            // chat.workspace.root): the connection belongs
            // to the loaded chat's workspace. The root
            // resolves through the same authority the
            // attach snapshot uses.
            if let Some(root) = session_write::chat_workspace_root(host, &view) {
                state.binding_key = Some(root);
            }
            let record = SessionRecordWindow {
                session: view,
                entries_from: Some(from),
                total_entries: Some(total),
            };
            success(
                request,
                serde_json::to_value(&record).unwrap_or_else(|_| json!({})),
            )
        }
        // A failed load leaves the connection's chat untouched,
        // as a failed chat switch leaves the current chat.
        None => failure(request, CHAT_NOT_FOUND.to_owned()),
    }
}

pub(crate) fn entries_range(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match request.parse::<openbutler_protocol::session::EntriesRangeRequest>() {
        Err(error) => failure(request, error.to_string()),
        Ok(range) => match state
            .current_session
            .as_deref()
            .and_then(|id| load_view(data_dir, id))
        {
            None => failure(request, CHAT_NOT_FOUND.to_owned()),
            Some(view) => {
                let total = view.entries.len() as u64;
                let (start, end) = range.resolve(total);
                let page = SessionEntriesRange {
                    from: start as i64,
                    to: end as i64,
                    total: total as i64,
                    entries: view.entries[start as usize..end as usize].to_vec(),
                };
                success(
                    request,
                    serde_json::to_value(page).unwrap_or_else(|_| json!({})),
                )
            }
        },
    }
}

pub(crate) fn find_attachment(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match request
        .parse::<openbutler_protocol::payloads::session::SessionFindAttachmentPayload>()
        .map(|payload| payload.attachment_id)
    {
        Err(error) => failure(request, error.to_string()),
        Ok(attachment_id) => match state
            .current_session
            .as_deref()
            .and_then(|id| load_view(data_dir, id))
        {
            None => failure(request, CHAT_NOT_FOUND.to_owned()),
            Some(view) => match read::find_inline_attachment(&view.entries, &attachment_id) {
                Some(file) => success(
                    request,
                    serde_json::to_value(InlineAttachment {
                        path: file.path.clone(),
                        media_type: file.media_type.clone(),
                    })
                    .unwrap_or_else(|_| json!({})),
                ),
                // Present-but-not-inline and absent ids both answer an
                // explicit null, never a failure.
                None => success(request, serde_json::Value::Null),
            },
        },
    }
}
