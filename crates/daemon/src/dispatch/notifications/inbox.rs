//! `notifications.list` / `notifications.mark-read`: the caller's rows,
//! its count, and the screen the host composes.

use std::path::Path;

use openbutler_protocol::screen::Tone;
use openbutler_protocol::{DaemonRequest, DaemonResponse, ScreenLine};

use super::super::{DispatchState, SessionScope, failure, success};

/// The caller's inbox scope, from the one identity predicate:
/// `None` (unrestricted) or `Some(user)` for its own rows only.
pub(crate) fn notification_scope(state: &DispatchState) -> Option<String> {
    match state.session_scope() {
        SessionScope::Unrestricted => None,
        SessionScope::OwnedBy(user) => Some(user),
    }
}

/// `notifications.list`: the rows, the count, and the screen the host
/// composes — marks and attention tones included, so no client decides
/// what a row says.
pub(crate) fn list(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    let payload: openbutler_protocol::payloads::integrations::NotificationsListPayload =
        match request.parse() {
            Ok(payload) => payload,
            Err(error) => return failure(request, error.to_string()),
        };
    let limit = payload.limit;
    let unread_only = payload.unread_only;
    let kind = payload.kind;
    let (rows, unread) = crate::notifications::list(
        data_dir,
        limit as usize,
        unread_only,
        kind.as_deref(),
        notification_scope(state).as_deref(),
    );
    success(
        request,
        serde_json::json!({
            "notifications": rows,
            "unread": unread,
            "lines": notification_lines(&rows),
        }),
    )
}

/// `notifications.mark-read`: one id or the whole inbox; the count of
/// rows that actually changed comes back.
pub(crate) fn mark_read(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    let payload: openbutler_protocol::payloads::integrations::NotificationsMarkReadPayload =
        match request.parse() {
            Ok(payload) => payload,
            Err(error) => return failure(request, error.to_string()),
        };
    let all = payload.all;
    let id = payload.notification_id;
    match crate::notifications::mark_read(
        data_dir,
        if all { None } else { id.as_deref() },
        notification_scope(state).as_deref(),
    ) {
        Ok(marked) => success(request, serde_json::json!({ "marked": marked })),
        Err(error) => failure(request, error),
    }
}

/// The inbox screen: one line per row — read mark, attention tag,
/// headline, and the id (scripts select by it). Read rows fall to the
/// plain tone; an unread error or warn carries the attention tone.
fn notification_lines(
    rows: &[openbutler_protocol::notifications::NotificationView],
) -> Vec<ScreenLine> {
    if rows.is_empty() {
        return vec![ScreenLine::plain("No notifications.")];
    }
    rows.iter()
        .map(|row| {
            let mark = if row.read { "●" } else { "○" };
            // if/else, not a string-literal match: the catalog test reads
            // every line-starting arm literal in this file as an action.
            let (tone, tag) = if row.level == "error" {
                (Tone::Warn, "[error] ")
            } else if row.level == "warn" {
                (Tone::Warn, "[warn] ")
            } else {
                (Tone::Info, "")
            };
            let tone = if row.read { Tone::Plain } else { tone };
            ScreenLine::with(tone, format!("{mark} {tag}{}  {}", row.title, row.id))
        })
        .collect()
}
