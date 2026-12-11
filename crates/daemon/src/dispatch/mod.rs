//! Action routing: the single dispatch point.
//!
//! `handle` validates every action against the envelope rules, routes it,
//! and answers as one protocol response — no other module constructs
//! responses. The shared record (`Host`, `DispatchState`) lives in
//! `host/`; per-domain actions that outgrew the router live in
//! `attach/`, `config_report/`, `session_control/`,
//! `permissions/`, `schedule/` and `session_send/`.

mod about;
mod approve;
mod attach;
mod autostart;
mod catalog_pick;
pub mod clients;
mod commands;
mod config_report;
pub mod fanout;
mod host;
mod keys;
mod logs;
mod model_list;
mod permissions;
pub mod rate;
pub(crate) mod schedule;
mod session_control;
pub mod session_send;
pub(crate) mod session_write;
mod sessions_prune;
mod skills;
mod update;
mod usage_report;
mod users;

pub use host::{DispatchState, Host, SessionScope, program_name};

/// Every refusal the host composes lives in one module, keyed by cause:
/// the gate, a handler and every door answer the same words for the same
/// reason (see `sentences`).
mod sentences;
pub(crate) use sentences::{
    CHAT_NOT_FOUND, CUSTODIAN_LOAD_ERROR, RATE_LIMITED, SESSION_NOT_YOURS, SIGN_IN_FIRST,
};

/// The pre-attach partition (daemon-host.ts L3179-3311): host-wide
/// actions that answer with no attachment and need no bindingKey.
/// `attach` is its own branch (L3312); `session.list` is host-wide
/// only while the connection is unattached (L3303).
const PRE_ATTACH: &[&str] = &[
    "status",
    "whoami",
    "about.report",
    "config.report",
    "catalog.listProviders",
    "catalog.listModels",
    "catalog.listToolModels",
    "auto_review.approve",
    "usage.report",
    "stop",
    "auth.logout",
    "device.list",
    "device.revoke",
    "settings.reload",
    "settings.setup",
    "settings.setup.review",
    "admin.backup",
    "user.list",
    "user.add",
    "user.remove",
    "user.disable",
    "user.enable",
    "user.passwd",
    "mcp.manage",
    "settings.set-agent-computer",
    "settings.set-listen",
    "settings.set-trusted-paths",
    "settings.set-update",
    "keys.list",
    "keys.add",
    "keys.remove",
    "permissions.set-mode",
    "permissions.manage",
    "schedule.manage",
    "skills.list",
    "sessions.prune",
    "logs.tail",
    "logs.query",
    "logs.set-level",
    "audit.query",
    "notifications.emit",
    "notifications.list",
    "notifications.mark-read",
    "daemon.enable",
    "daemon.disable",
    "daemon.update",
    "telegram.status",
    "telegram.pair",
    "telegram.test",
    "ledger.events",
    "ledger.actions",
    "ledger.prune",
    "events.retry",
    "session.search",
];

/// The bindingKey size gate (daemon-host.ts L151).
pub const MAX_WORKSPACE_PATH_BYTES: usize = 32 * 1024;

/// `session.load` answers a tail window by default so one frame can never
/// carry an unbounded transcript — the legacy CLI crashed on records over
/// the 32 MiB frame cap. Older entries come from
/// `session.entries-range`, which pages the chat this connection loaded;
/// the `entriesFrom`/`totalEntries` markers say so.
const DEFAULT_LOAD_WINDOW: i64 = 200;
/// The largest window a caller may ask for — the same ceiling the attach
/// window uses.
const MAX_LOAD_WINDOW: i64 = 2000;

use std::path::Path;

use openbutler_protocol::action::{Exposure, find as find_action, is_known};
use openbutler_protocol::entry::UserEntrySource;
use openbutler_protocol::runtime::RuntimeViewData;
use openbutler_protocol::runtime::view::{ApprovalMode, ReasoningSupport};
use openbutler_protocol::screen::Tone;
use openbutler_protocol::session::{SessionSummary, SessionView, read};
use openbutler_protocol::{
    DAEMON_PROTOCOL_VERSION, DaemonRequest, DaemonResponse, InlineAttachment, ScreenLine,
    SessionEntriesRange, SessionListAnswer, SessionRecordWindow, SessionSearchAnswer,
    SessionSearchMatch, validate_request,
};
use serde_json::{Value, json};

use crate::agent::TurnRequest;
use crate::ledger;
use crate::state::{self, WorkspaceFilter};

/// The one dispatch point: validate the envelope, route the action, and
/// record the answer in the host's registry — whichever door the answer
/// travels back through (framed or HTTP), one recording point covers it.
pub fn handle(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The connection restates who it is with the request (the clientName /
    // clientVersion convention): fill this entry's client pair before the
    // action runs, so the status screen shows the stated identity. Only the
    // pair — user and device stay admission's facts.
    if let Some(id) = state.roster_id
        && let Some(name) = request.payload.get("clientName").and_then(Value::as_str)
    {
        let version = request
            .payload
            .get("clientVersion")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        host.clients()
            .identify(id, None, None, Some((name, version)));
    }
    // The connection's own pace (rate.rs): a stream that outpaces a human
    // client is answered with a refusal instead of being served. The HTTP
    // door opens a fresh state per request, so its semaphore stays the
    // bulkhead there; the refusal still passes through the metrics record
    // below like any other failure. The session's budget is the second
    // gate: one actor's short-lived connections share it, so reconnecting
    // cannot reset the per-connection pace.
    let answer = if state.rate.try_acquire() && host.session_admits(state.actor()) {
        route(host, data_dir, state, request)
    } else {
        failure(request, RATE_LIMITED.to_owned())
    };
    host.metrics().record(
        &request.action,
        matches!(&answer, DaemonResponse::Success { .. }),
    );
    answer
}

/// The routing itself — every gate in order, then the match.
fn route(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    if let Err(error) = validate_request(request) {
        return failure(request, error.to_string());
    }
    // The catalog is the surface (protocol `action`): a name it does not
    // declare is not an action, whatever this router happens to implement.
    if !is_known(&request.action) {
        return failure(request, sentences::unknown_action(&request.action));
    }
    // The partition (L3179-3311 vs L3478): everything outside the
    // pre-attach set proves this connection is bound to the workspace
    // it names — session.list included, host-wide only while
    // unattached (L3303).
    let needs_binding = match request.action.as_str() {
        "attach" => false,
        "session.list" => state.binding_key.is_some(),
        action => !PRE_ATTACH.contains(&action),
    };
    if needs_binding && let Err(error) = binding_gate(state, request) {
        return failure(request, error);
    }
    // `session.command` carries a name, not an effect: the registry
    // resolves it to a request the cases below already implement, so a
    // name never grows a case of its own. Resolution runs after the
    // binding gate (L3492 follows L3478): an unattached connection
    // never reaches the registry.
    let action = if request.action == "session.command" {
        match commands::daemon_command_action(request) {
            Ok(target) => target,
            Err(error) => return failure(request, error),
        }
    } else {
        request.action.as_str()
    };
    // Resolving a name never leaves the catalog: the target must be a
    // declared action too, and its exposure decides who may call it.
    let Some(entry) = find_action(action) else {
        return failure(request, sentences::unknown_action(&request.action));
    };
    if entry.exposure == Exposure::Local
        && (state.remote || state.session_scope() != SessionScope::Unrestricted)
    {
        audit_event(
            data_dir,
            state,
            "audit.refused",
            entry.name,
            "denied",
            "exposure",
        );
        return failure(request, sentences::local_refusal(entry.name));
    }
    // The capability gate, right beside exposure: every connection -
    // the host pipe included - runs only actions its keys carry. The
    // pipe's machine identity holds the local admin set, so agent work
    // needs a signed-in account and the refusal says so by name. An
    // empty key set (unknown or disabled account, load failure) denies
    // everything: fail closed, never open.
    if !state.allows(entry.capability.as_str()) {
        audit_event(
            data_dir,
            state,
            "audit.refused",
            entry.name,
            "denied",
            "capability",
        );
        if !state.remote && !state.has_session() {
            return failure(request, SIGN_IN_FIRST.to_owned());
        }
        return failure(request, "Permission denied.".to_owned());
    }
    // The view-only gate on the resolved action (L3497-3499): the flag
    // answers for every action - the legacy gate never asked which
    // partition the name came from, and conditioning it on the binding
    // would let a view-only session reach every mutating pre-attach
    // action (settings, keys, admin).
    if state.read_only && !entry.view_only {
        audit_event(
            data_dir,
            state,
            "audit.refused",
            entry.name,
            "denied",
            "view-only",
        );
        return failure(request, "This subagent session is view-only.".to_owned());
    }
    match action {
        // Who this connection is: the host states it - the account (or
        // the machine on the pipe), its role, the door it came through,
        // and the keys it holds. The client renders the line; the flags
        // add the rest.
        "whoami" => {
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
        "status" => {
            // The client states the actions it knows; a malformed list is
            // refused before the answer is built — the typed parse owns
            // the shape gate in the arm's original position.
            if let Err(error) =
                request.parse::<openbutler_protocol::payloads::identity::StatusPayload>()
            {
                return failure(request, error.to_string());
            }
            let mut payload = serde_json::to_value(host.status()).unwrap_or_else(|_| json!({}));
            // The inbox count belongs to the daemon's answer: the host
            // counts, the client only renders the number.
            if let Some(object) = payload.as_object_mut() {
                object.insert(
                    "notifications".to_owned(),
                    json!({
                        "unread": crate::notifications::unread_count(
                            data_dir,
                            notification_scope(state).as_deref(),
                        )
                    }),
                );
                // The acting account's keys travel in the host's own
                // answer: a client renders what it may see from here,
                // never from a guess (an absent list = nothing visible).
                let keys: Vec<String> = state
                    .capabilities()
                    .iter()
                    .map(|key| (*key).to_owned())
                    .collect();
                object.insert("capabilities".to_owned(), json!(keys));
                // The attached connections as the host knows them: the
                // roster carries what admission recorded and each request
                // restated, so both the rows and the array below state
                // only facts each side owns.
                let mut attachments = host.clients().attached();
                // The roster is other accounts' presence facts: a
                // scoped caller sees only its own connections.
                if let SessionScope::OwnedBy(user) = state.session_scope() {
                    attachments.retain(|entry| entry.account == user);
                }
                let clients: Vec<Value> = attachments
                    .iter()
                    .map(|entry| {
                        json!({
                            "user": entry.user,
                            "device": entry.device,
                            "client": stated(&entry.client),
                            "version": stated(&entry.version),
                            "door": entry.door.as_str(),
                            "since": iso_seconds(entry.since_ms),
                        })
                    })
                    .collect();
                object.insert("clients".to_owned(), json!(clients));
                if let Some(lines) = object
                    .get_mut("lines")
                    .and_then(|value| value.as_array_mut())
                {
                    // The session row is connection-scoped: a remote
                    // connection names the identity admission resolved for
                    // it (the raw account id when no roster entry exists,
                    // e.g. the per-request HTTP door), a signed-in pipe
                    // connection names its account the way whoami does,
                    // and only a sessionless pipe is this machine's
                    // local admin.
                    let session = if state.remote || state.has_session() {
                        let mut user = state.user().to_owned();
                        let mut device = String::new();
                        if let Some(entry) =
                            state.roster_id.and_then(|id| host.clients().attachment(id))
                        {
                            if !entry.user.is_empty() {
                                user = entry.user;
                            }
                            device = entry.device;
                        }
                        let door = if state.remote { "tcp" } else { "pipe" };
                        if device.is_empty() {
                            format!("{} \u{2014} via {door}", user)
                        } else {
                            format!("{} ({}) \u{2014} via {door}", user, device)
                        }
                    } else {
                        "local admin \u{2014} via pipe".to_owned()
                    };
                    lines.push(json!({
                        "tone": "plain",
                        "text": format!("{:<10} {}", "session:", session),
                    }));
                    // The attached list: only when someone is attached,
                    // one row per connection in registration order.
                    if !attachments.is_empty() {
                        lines.push(json!({
                            "tone": "plain",
                            "text": format!(
                                "{:<10} {} attached",
                                "clients:",
                                attachments.len()
                            ),
                        }));
                        for entry in &attachments {
                            lines.push(json!({
                                "tone": "plain",
                                "text": attachment_row(entry),
                            }));
                        }
                    }
                    // Compatibility is the host's decision too: the client
                    // states which actions it knows, the host compares them
                    // with its own catalog and composes the advice; the
                    // versions only pick which side is behind.
                    if let Some(names) = request.payload.get("actions").and_then(Value::as_array) {
                        let known: std::collections::HashSet<&str> =
                            names.iter().filter_map(Value::as_str).collect();
                        let declared: std::collections::HashSet<&str> =
                            openbutler_protocol::ACTIONS
                                .iter()
                                .map(|action| action.name)
                                .collect();
                        let unknown_to_client: Vec<&str> =
                            declared.difference(&known).copied().collect();
                        let unknown_to_host: Vec<&str> =
                            known.difference(&declared).copied().collect();
                        if let Some(advice) = compatibility_advice(
                            env!("CARGO_PKG_VERSION"),
                            request.payload.get("clientVersion").and_then(Value::as_str),
                            &unknown_to_client,
                            &unknown_to_host,
                        ) {
                            lines.push(json!({ "tone": "info", "text": advice }));
                        }
                    }
                }
            }
            success(request, payload)
        }
        // Unattached: the whole picker (L3303). An attached
        // connection lists only the workspace it is bound to (L3584
        // lists the attachment's controller — one workspace).
        "session.list" => {
            let filter = match state.binding_key.as_deref() {
                Some(key) => WorkspaceFilter::Exactly(key.to_owned()),
                None => WorkspaceFilter::Any,
            };
            match state::list_sessions(data_dir, &filter) {
                Ok(mut sessions) => {
                    // Ownership scope on the picker: a member sees the
                    // rows it owns (and nobody's unowned ones).
                    if let Some(ids) = owned_session_ids(data_dir, state) {
                        sessions.retain(|session| ids.contains(&session.id));
                    }
                    // The picker screen, composed here: one line per row,
                    // or the empty sentence. A client prints it.
                    let lines = session_list_lines(&sessions);
                    success(
                        request,
                        serde_json::to_value(SessionListAnswer { sessions, lines })
                            .unwrap_or_else(|_| json!({ "sessions": [], "lines": [] })),
                    )
                }
                Err(error) => failure(request, error.to_string()),
            }
        }
        // Search over the derived index. No binding: the question is about
        // every saved session on this machine, not only the one this
        // connection happens to have open.
        "session.search" => {
            let payload: openbutler_protocol::payloads::session::SessionSearchPayload =
                match request.parse() {
                    Ok(payload) => payload,
                    Err(error) => return failure(request, error.to_string()),
                };
            let query = payload.query;
            let limit = payload.limit;
            let offset = payload.offset;
            let include_outputs = payload.include_outputs;
            // Ownership scope on search: a member pulls the whole result
            // window, scopes it against its own ids, and pages the
            // filtered set — so its `total` and offset mean its rows. An
            // admin pages the index directly (None = unrestricted).
            let scope = owned_session_ids(data_dir, state);
            let (page_limit, page_offset) = match scope {
                Some(_) => (crate::index::MAX_LIMIT, 0),
                None => (limit, offset),
            };
            let search = crate::index::SearchRequest {
                query: query.clone(),
                limit: page_limit,
                offset: page_offset,
                include_outputs,
            };
            let started = std::time::Instant::now();
            match crate::index::search(data_dir, &search) {
                Ok(result) => {
                    let elapsed_ms = started.elapsed().as_millis();
                    let mut matches: Vec<SessionSearchMatch> = result
                        .matches
                        .iter()
                        .filter_map(|row| serde_json::from_value(row.clone()).ok())
                        .collect();
                    let (total, truncated) = match &scope {
                        None => (result.total, result.truncated),
                        Some(ids) => {
                            matches.retain(|row| ids.contains(&row.session_id));
                            let total = matches.len() as i64;
                            let truncated = result.truncated || total > offset + limit;
                            matches = matches
                                .into_iter()
                                .skip(offset as usize)
                                .take(limit as usize)
                                .collect();
                            (total, truncated)
                        }
                    };
                    let lines = session_search_lines(
                        &query,
                        &matches,
                        total,
                        &result.terms,
                        &result.dropped,
                        truncated,
                        elapsed_ms,
                    );
                    let answer = SessionSearchAnswer {
                        matches,
                        total,
                        terms: result.terms,
                        dropped: result.dropped,
                        truncated,
                        lines,
                    };
                    success(
                        request,
                        serde_json::to_value(answer).unwrap_or_else(|_| json!({})),
                    )
                }
                Err(error) => failure(request, error.to_string()),
            }
        }
        // Disk-authoritative reads: the saved record is the whole truth in
        // this build — there is no live session to prefer.
        "session.load" => match request
            .parse::<openbutler_protocol::payloads::session::SessionLoadPayload>()
            .map(|payload| payload.session_id)
        {
            Err(error) => failure(request, error.to_string()),
            Ok(session_id) => {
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
                    if session_id == state::CUSTODIAN_SESSION_ID {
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
        },
        "attach" => match attach::attach_chat(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "session.entries-range" => {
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
        "session.find-attachment" => match request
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
        },
        "telegram.status" => success(
            request,
            json!({ "state": "disabled", "paired": false, "username": null, "error": null }),
        ),
        // No telegram service exists in this build, which is exactly the
        // source's `telegram?.getStatus() ?? disabled` and its
        // not-configured guard: setup, pairing and the test message
        // arrive with the telegram slice.
        "telegram.pair" | "telegram.test" => failure(
            request,
            "Telegram is not configured. Run `openbutler telegram setup` first.".to_owned(),
        ),
        "session.new" => match session_write::new_chat(host, data_dir, state, request) {
            Ok(()) => success(request, json!({ "accepted": true })),
            Err(error) => failure(request, error),
        },
        "session.flush" => match session_write::flush(data_dir, state) {
            Ok(()) => success(request, json!({ "saved": true })),
            Err(error) => failure(request, error),
        },
        "session.add-entry" => match session_write::add_entry(data_dir, state, request) {
            Ok(()) => success(request, json!({ "accepted": true })),
            Err(error) => failure(request, error),
        },
        "runtime.save-reasoning" => match session_write::save_reasoning(data_dir, state, request) {
            Ok(()) => success(request, json!({ "saved": true })),
            Err(error) => failure(request, error),
        },
        "runtime.save-show-reasoning" => {
            match session_write::save_show_reasoning(data_dir, state, request) {
                Ok(()) => success(request, json!({ "saved": true })),
                Err(error) => failure(request, error),
            }
        }
        "runtime.save-approval-mode" => {
            match session_write::save_approval_mode(data_dir, state, request) {
                Ok(()) => success(request, json!({ "saved": true })),
                Err(error) => failure(request, error),
            }
        }
        "session.send" => match session_control::send(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "session.approve" => match session_control::approve(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "session.stop" => match session_control::stop(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "session.compact" => match session_control::compact(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "session.queue" => match session_control::queue(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "session.answer" => match session_control::answer(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "session.select-model" => {
            match session_control::select_model(host, data_dir, state, request) {
                Ok(payload) => success(request, payload),
                Err(error) => failure(request, error),
            }
        }
        "stop" => {
            // The source's `typeof` gate (daemon-host.ts L3192): any value
            // that is not a boolean is refused, null included; an absent
            // flag is an ordinary stop. The typed parse keeps the gate.
            let payload: openbutler_protocol::payloads::identity::StopPayload =
                match request.parse() {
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
                crate::supervisor::clear_user_stopped(data_dir);
            } else {
                // An ordinary stop is a decision the health pass must not
                // undo five seconds later.
                crate::supervisor::mark_user_stopped(data_dir);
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
            eprintln!(
                "OpenButler host {} requested over IPC.",
                if restarting { "restart" } else { "stop" }
            );
            // The connection performs the request after the ack is written
            // (the source wrote the response, then asked for the stop on
            // the next tick; exiting first would lose the answer).
            state.shutdown_after_response = true;
            success(request, json!({ "stopping": true }))
        }
        "settings.reload" => match host.reload_settings(data_dir) {
            // The source handler answers a successful reload with `status()`.
            Ok(()) => success(
                request,
                serde_json::to_value(host.status()).unwrap_or_else(|_| json!({})),
            ),
            Err(error) => failure(request, error.to_string()),
        },
        "mcp.manage" => match crate::settings::mcp::manage(host, data_dir, request, state.remote) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "settings.setup.review" => match crate::settings::setup::review(request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The wizard writes the same secret store `keys.add` writes. Both are
        // open to a signed-in remote session: the admin account is the trust
        // boundary, so a remote admin configures the host it owns. The
        // local-only rule that remains covers identity and process control
        // (`logs.tail`, `mcp.manage` add, `sessions.prune`).
        "settings.setup" => match crate::settings::setup::handle(host, data_dir, request) {
            Ok(payload) => {
                audit_event(data_dir, state, "audit.settings_changed", "setup", "ok", "");
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.settings_changed",
                    "setup",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        "settings.set-listen" => match crate::settings::listen::handle(host, data_dir, request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.settings_changed",
                    "listen",
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.settings_changed",
                    "listen",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        "settings.set-agent-computer" => {
            match crate::settings::agent_computer::handle(host, data_dir, request) {
                Ok(payload) => {
                    audit_event(
                        data_dir,
                        state,
                        "audit.settings_changed",
                        "agent-computer",
                        "ok",
                        "",
                    );
                    success(request, payload)
                }
                Err(error) => {
                    audit_event(
                        data_dir,
                        state,
                        "audit.settings_changed",
                        "agent-computer",
                        "failed",
                        &error,
                    );
                    failure(request, error)
                }
            }
        }
        "settings.set-trusted-paths" => {
            match crate::settings::trusted_paths::handle(host, data_dir, request) {
                Ok(payload) => {
                    audit_event(
                        data_dir,
                        state,
                        "audit.settings_changed",
                        "trusted-paths",
                        "ok",
                        "",
                    );
                    success(request, payload)
                }
                Err(error) => {
                    audit_event(
                        data_dir,
                        state,
                        "audit.settings_changed",
                        "trusted-paths",
                        "failed",
                        &error,
                    );
                    failure(request, error)
                }
            }
        }
        "settings.set-update" => match crate::settings::update::handle(host, data_dir, request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.settings_changed",
                    "update",
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.settings_changed",
                    "update",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },

        // The manager screen's whole state: host-wide, needs no binding, and
        // safe on a view-only attachment (counts, never key material).
        // The setup pickers read the host's catalog; nothing here is a
        // secret and no workspace is involved.
        "catalog.listProviders" => match catalog_pick::list_providers(host) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "catalog.listModels" => match catalog_pick::list_models(host, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The models a tool-using turn can run on, host-wide and filtered
        // here: rows, counts and the narrowing sentence are finished on this
        // side of the wire.
        "catalog.listToolModels" => match model_list::list_tool_models(host, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The denials auto-review recorded, and the one-shot retry a user may
        // grant for exactly one of them.
        "auto_review.approve" => match approve::manage(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "config.report" => match config_report::report(host, data_dir) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The Agent Skills the machine offers: a metadata scan of the
        // source's seven roots. Host-wide — no workspace binding needed.
        "skills.list" => match skills::list(data_dir, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // What this machine runs: version, shell, paths. Host-wide and
        // count-free — nothing here is a secret.
        "about.report" => match about::report(host, data_dir) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The provider key store: display fragments on read; a signed-in
        // session may write it (see the setup arm for the trust rule).
        "keys.list" => match keys::list(host) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The account directory: one read that records nothing, four
        // mutations whose ok/failed line names the account that asked.
        "auth.logout" => {
            // A session exists wherever admission minted one: the remote
            // socket and, since the pipe admits a `login` opening frame,
            // this door too. Without a sign-in there is nothing to revoke.
            if !state.has_session() {
                failure(
                    request,
                    "This connection has no session to sign out.".to_owned(),
                )
            } else {
                let actor = state.actor().to_owned();
                match crate::auth::SessionStore::new(data_dir).revoke(&actor, crate::auth::now_ms())
                {
                    Ok(revoked) => {
                        let sentence = if revoked {
                            "Signed out; this device's session is revoked.".to_owned()
                        } else {
                            "Signed out; this device's session was already gone.".to_owned()
                        };
                        audit_event(data_dir, state, "audit.session_revoked", &actor, "ok", "");
                        success(
                            request,
                            json!({
                                "revoked": revoked,
                                "lines": [crate::shape::screen_line("success", sentence)],
                            }),
                        )
                    }
                    Err(error) => {
                        let text = error.to_string();
                        audit_event(
                            data_dir,
                            state,
                            "audit.session_revoked",
                            &actor,
                            "failed",
                            &text,
                        );
                        failure(request, text)
                    }
                }
            }
        }
        // This account's own device sessions: the list renders only the
        // asking account's rows (the current one marked), the revoke takes
        // one id the store proves the account owns. Both refuse on the pipe
        // — the machine identity signs in nowhere, so it has no account.
        "device.list" => {
            // The account is the gate, not the door: a pipe connection
            // that signed in shows its own sessions too.
            if state.user().is_empty() {
                failure(request, SIGN_IN_FIRST.to_owned())
            } else {
                if let Err(error) =
                    request.parse::<openbutler_protocol::payloads::DeviceListPayload>()
                {
                    return failure(request, error.to_string());
                }
                let store = crate::auth::SessionStore::new(data_dir);
                match store.list_for_user(state.user(), crate::auth::now_ms()) {
                    Ok(sessions) => {
                        let current = state.actor();
                        let mut rows = Vec::with_capacity(sessions.len());
                        let mut lines = Vec::with_capacity(sessions.len() + 1);
                        lines.push(crate::shape::screen_line(
                            "plain",
                            format!("{:<10} {}", "sessions:", sessions.len()),
                        ));
                        for session in &sessions {
                            let is_current = session.id == current;
                            rows.push(json!({
                                "id": session.id,
                                "device": session.device,
                                "createdAt": iso_seconds(session.created_at_ms),
                                "lastSeenAt": iso_seconds(session.last_seen_at_ms),
                                "current": is_current,
                            }));
                            let device = if session.device.is_empty() {
                                String::new()
                            } else {
                                format!(" ({})", session.device)
                            };
                            let marker = if is_current { " (current)" } else { "" };
                            lines.push(crate::shape::screen_line(
                                "plain",
                                format!(
                                    "  {}{} — since {}, last seen {}{}",
                                    session.id,
                                    device,
                                    iso_seconds(session.created_at_ms),
                                    iso_seconds(session.last_seen_at_ms),
                                    marker,
                                ),
                            ));
                        }
                        success(request, json!({ "sessions": rows, "lines": lines }))
                    }
                    Err(error) => failure(request, error.to_string()),
                }
            }
        }
        "device.revoke" => {
            // The account is the gate, not the door (same as the list).
            if state.user().is_empty() {
                failure(request, SIGN_IN_FIRST.to_owned())
            } else {
                let payload: openbutler_protocol::payloads::DeviceRevokePayload =
                    match request.parse() {
                        Ok(payload) => payload,
                        Err(error) => return failure(request, error.to_string()),
                    };
                let session_id = payload.session_id;
                let store = crate::auth::SessionStore::new(data_dir);
                match store.owner(&session_id) {
                    Ok(None) => failure(request, "No such device session.".to_owned()),
                    Ok(Some(owner)) if owner != state.user() => {
                        failure(request, SESSION_NOT_YOURS.to_owned())
                    }
                    Ok(Some(_)) => match store.revoke(&session_id, crate::auth::now_ms()) {
                        Ok(revoked) => {
                            audit_event(
                                data_dir,
                                state,
                                "audit.session_revoked",
                                &session_id,
                                "ok",
                                "",
                            );
                            success(
                                request,
                                json!({
                                    "revoked": revoked,
                                    "lines": [crate::shape::screen_line(
                                        "success",
                                        format!("{session_id} revoked."),
                                    )],
                                }),
                            )
                        }
                        Err(error) => {
                            let text = error.to_string();
                            audit_event(
                                data_dir,
                                state,
                                "audit.session_revoked",
                                &session_id,
                                "failed",
                                &text,
                            );
                            failure(request, text)
                        }
                    },
                    Err(error) => failure(request, error.to_string()),
                }
            }
        }
        "user.list" => match users::list(data_dir) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "user.add" => {
            // Feature on: docker and the control plane must answer
            // BEFORE the account exists, so an account never stands
            // without its computer while the feature claims on.
            let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
            if let Err(error) = crate::sandbox::lifecycle::require_agent_computer_ready(data_dir) {
                audit_event(
                    data_dir,
                    state,
                    "audit.user_added",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            } else {
                match users::add(data_dir, request) {
                    Ok(payload) => {
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_added",
                            username_target(request),
                            "ok",
                            "",
                        );
                        // The account's container exists from this moment (owner
                        // hard rule: never on first use). A failure is reported,
                        // never silent - the account itself stands.
                        if let Some(account_id) = payload.get("id").and_then(Value::as_str)
                            && let Err(error) =
                                crate::sandbox::lifecycle::ensure_account(data_dir, account_id, on)
                        {
                            audit_event(
                                data_dir,
                                state,
                                "audit.sandbox_lifecycle",
                                account_id,
                                "failed",
                                &error,
                            );
                        }
                        success(request, payload)
                    }
                    Err(error) => {
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_added",
                            username_target(request),
                            "failed",
                            &error,
                        );
                        failure(request, error)
                    }
                }
            }
        }
        "user.passwd" if state.user().is_empty() => failure(request, SIGN_IN_FIRST.to_owned()),
        "user.passwd" => match users::passwd(data_dir, request, state.user()) {
            Ok(payload) => {
                audit_event(data_dir, state, "audit.password_changed", "self", "ok", "");
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.password_changed",
                    "self",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        "user.remove" => {
            // The account id must be read BEFORE the delete: `id_of`
            // after the row is gone always misses, which silently
            // skipped the container and tree cleanup (found in live
            // testing - the account went, its sandbox stayed).
            let account_id = request
                .get("username")
                .and_then(Value::as_str)
                .and_then(|username| {
                    crate::store::users::UserStore::new(data_dir)
                        .id_of(username)
                        .ok()
                });
            let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
            if let Err(error) = crate::sandbox::lifecycle::require_agent_computer_ready(data_dir) {
                audit_event(
                    data_dir,
                    state,
                    "audit.user_removed",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            } else {
                match users::remove(data_dir, request, state.user()) {
                    Ok(payload) => {
                        if let Some(account_id) = account_id
                            && let Err(error) =
                                crate::sandbox::lifecycle::remove_account(data_dir, &account_id, on)
                        {
                            audit_event(
                                data_dir,
                                state,
                                "audit.sandbox_lifecycle",
                                &account_id,
                                "failed",
                                &error,
                            );
                        }
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_removed",
                            username_target(request),
                            "ok",
                            "",
                        );
                        success(request, payload)
                    }
                    Err(error) => {
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_removed",
                            username_target(request),
                            "failed",
                            &error,
                        );
                        failure(request, error)
                    }
                }
            }
        }
        "user.disable" => {
            let username = request
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
            let account_id = crate::store::users::UserStore::new(data_dir).id_of(&username);
            // Feature on: resolve the account and prove the plane
            // answers BEFORE mutating — a missing id or a dead plane
            // refuses the whole op instead of silently skipping the
            // container stop.
            let refusal = if on {
                match &account_id {
                    Err(error) => Some(error.to_string()),
                    Ok(_) => {
                        crate::sandbox::lifecycle::require_agent_computer_ready(data_dir).err()
                    }
                }
            } else {
                None
            };
            if let Some(error) = refusal {
                if account_id.is_err() {
                    audit_event(
                        data_dir,
                        state,
                        "audit.sandbox_lifecycle",
                        &username,
                        "failed",
                        &error,
                    );
                }
                audit_event(
                    data_dir,
                    state,
                    "audit.user_disabled",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            } else {
                match users::disable(data_dir, request) {
                    Ok(payload) => {
                        // Disabled means stopped: the container must not keep
                        // running for an account that signed off.
                        if on
                            && let Ok(account_id) = &account_id
                            && let Err(error) =
                                crate::sandbox::lifecycle::stop_account(data_dir, account_id, on)
                        {
                            audit_event(
                                data_dir,
                                state,
                                "audit.sandbox_lifecycle",
                                account_id,
                                "failed",
                                &error,
                            );
                        }
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_disabled",
                            username_target(request),
                            "ok",
                            "",
                        );
                        success(request, payload)
                    }
                    Err(error) => {
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_disabled",
                            username_target(request),
                            "failed",
                            &error,
                        );
                        failure(request, error)
                    }
                }
            }
        }
        "user.enable" => {
            let username = request
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
            let account_id = crate::store::users::UserStore::new(data_dir).id_of(&username);
            // Feature on: same fail-closed shape as disable — resolve
            // and prove the plane before the account comes back.
            let refusal = if on {
                match &account_id {
                    Err(error) => Some(error.to_string()),
                    Ok(_) => {
                        crate::sandbox::lifecycle::require_agent_computer_ready(data_dir).err()
                    }
                }
            } else {
                None
            };
            if let Some(error) = refusal {
                if account_id.is_err() {
                    audit_event(
                        data_dir,
                        state,
                        "audit.sandbox_lifecycle",
                        &username,
                        "failed",
                        &error,
                    );
                }
                audit_event(
                    data_dir,
                    state,
                    "audit.user_enabled",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            } else {
                match users::enable(data_dir, request) {
                    Ok(payload) => {
                        // Back again: the account's container comes back now,
                        // not on its first call (the cold-start rule holds
                        // both ways).
                        if on
                            && let Ok(account_id) = &account_id
                            && let Err(error) =
                                crate::sandbox::lifecycle::ensure_account(data_dir, account_id, on)
                        {
                            audit_event(
                                data_dir,
                                state,
                                "audit.sandbox_lifecycle",
                                account_id,
                                "failed",
                                &error,
                            );
                        }
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_enabled",
                            username_target(request),
                            "ok",
                            "",
                        );
                        success(request, payload)
                    }
                    Err(error) => {
                        audit_event(
                            data_dir,
                            state,
                            "audit.user_enabled",
                            username_target(request),
                            "failed",
                            &error,
                        );
                        failure(request, error)
                    }
                }
            }
        }
        "workspace.acknowledge-root" => {
            // The workspace id is the FRAME id: the envelope consumes
            // `id`, so a payload copy can never arrive on the wire
            // (live testing: the payload parse always read "" and every
            // ack failed with "no such workspace"). Same
            // target-in-frame-id pattern as `job.cancel`.
            let id = request.id.clone();
            let result = crate::WorkspaceStore::new(data_dir)
                .acknowledge_root_warning(&id, state.user(), crate::auth::now_ms() as i64)
                .map(|()| json!({ "id": id }))
                .map_err(|error| error.to_string());
            match result {
                Ok(payload) => {
                    audit_event(
                        data_dir,
                        state,
                        "audit.root_warning_ack",
                        payload["id"].as_str().unwrap_or(""),
                        "ok",
                        "",
                    );
                    success(request, payload)
                }
                Err(error) => {
                    audit_event(
                        data_dir,
                        state,
                        "audit.root_warning_ack",
                        &id,
                        "failed",
                        &error,
                    );
                    failure(request, error)
                }
            }
        }
        "keys.add" => match keys::add(host, data_dir, request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.key_changed",
                    key_target(request),
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.key_changed",
                    key_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        "keys.remove" => match keys::remove(host, data_dir, request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.key_changed",
                    key_target(request),
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.key_changed",
                    key_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        // The usage screen's whole state: host-wide, needs no binding, and
        // safe on a view-only attachment (counts, never key material).
        "usage.report" => match usage_report::report(data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // Session retention: the host owns the files, so the host prunes
        // them. Local-only — the source ran this in the CLI process on the
        // host, and this port keeps that authority envelope.
        "sessions.prune" => match sessions_prune::prune(data_dir, request) {
            Ok(payload) => {
                audit_event(data_dir, state, "audit.pruned", "sessions", "ok", "");
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.pruned",
                    "sessions",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        // The machine log's tail: the host owns the file, so the host reads
        // it. Local-only — reading host files over a remote token is new
        // authority the source never granted.
        "logs.tail" => match logs::tail::tail(data_dir, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The log system's own surfaces: the host answers the query from
        // its ring and owns the level it applies (admin capability, like
        // any runtime state). The client renders, the host decides.
        "logs.query" => match logs::query(data_dir, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "logs.set-level" => match logs::set_level(host, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The audit chain's read surface: append-only evidence the host
        // verifies as it reads it.
        "audit.query" => match audit_query(data_dir, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The notification inbox: one human-facing service the host owns
        // — it validates, redacts and stores, pushes the live frame to
        // every other connection, and keeps the read state. View-only
        // sessions read (list); producing is not view-only work.
        "notifications.emit" => match emit_notification(host, data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "notifications.list" => match list_notifications(data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "notifications.mark-read" => match mark_notifications_read(data_dir, state, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        // The login entry: a machine change the host owns, so the host
        // writes it - the foreign-value guard, the unit text and the Run
        // command line all live beside the process that registers them.
        "daemon.enable" => match autostart::install(request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.autostart_changed",
                    "enable",
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.autostart_changed",
                    "enable",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        // The update pipeline: synchronized check, staged swap and the
        // self-restart, all on this host - the operator only asks.
        "daemon.update" => {
            match update::update_blocking(host, data_dir, state, crate::update::RELEASES_URL) {
                Ok(done) => {
                    let event = done.audit_event();
                    let code = done.audit_code().to_owned();
                    audit_event(data_dir, state, event, "daemon.update", "ok", &code);
                    success(request, json!({ "sentence": done.sentence() }))
                }
                Err(err) => {
                    audit_event(
                        data_dir,
                        state,
                        err.event,
                        "daemon.update",
                        "failed",
                        &err.message,
                    );
                    failure(request, err.message)
                }
            }
        }
        // The machine change lives on the control plane now; this door
        // only points there (a stale client may still ask).
        "daemon.disable" => failure(
            request,
            "The login entry is removed through the control plane: openbutler daemon uninstall."
                .to_owned(),
        ),
        // The snapshot writes host files, so the host writes them — the
        // same boundary as the login entry, one directory per ask.
        "admin.backup" => match crate::backup::run(data_dir) {
            Ok(payload) => {
                audit_event(data_dir, state, "audit.backup_taken", "", "ok", "");
                success(request, payload)
            }
            Err(error) => {
                audit_event(data_dir, state, "audit.backup_taken", "", "failed", &error);
                failure(request, error)
            }
        },
        "permissions.set-mode" => match permissions::set_mode(host, data_dir, request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.permissions_changed",
                    "mode",
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.permissions_changed",
                    "mode",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        "permissions.manage" => match permissions::manage(host, data_dir, request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.permissions_changed",
                    "manage",
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.permissions_changed",
                    "manage",
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        },
        "schedule.manage" => schedule::handle_schedule_manage(host, data_dir, request),
        "ledger.events" => {
            let payload: openbutler_protocol::payloads::observability::LedgerEventsPayload =
                match request.parse() {
                    Ok(payload) => payload,
                    Err(error) => return failure(request, error.to_string()),
                };
            match ledger::list_events(data_dir, payload.limit.as_ref()) {
                Ok(rows) => success(
                    request,
                    serde_json::to_value(rows).unwrap_or_else(|_| json!([])),
                ),
                Err(error) => failure(request, error.to_string()),
            }
        }
        "ledger.actions" => {
            let payload: openbutler_protocol::payloads::observability::LedgerActionsPayload =
                match request.parse() {
                    Ok(payload) => payload,
                    Err(error) => return failure(request, error.to_string()),
                };
            match ledger::list_actions(data_dir, payload.limit.as_ref()) {
                Ok(rows) => success(
                    request,
                    serde_json::to_value(rows).unwrap_or_else(|_| json!([])),
                ),
                Err(error) => failure(request, error.to_string()),
            }
        }
        "ledger.prune" => match ledger::prune(data_dir, request) {
            Ok(payload) => success(request, payload),
            Err(error) => failure(request, error),
        },
        "events.retry" => {
            let payload: openbutler_protocol::payloads::observability::EventsRetryPayload =
                match request.parse() {
                    Ok(payload) => payload,
                    Err(error) => return failure(request, error.to_string()),
                };
            match ledger::retry_event(data_dir, &payload.event_id) {
                Ok(queued) => success(request, json!({ "queued": queued })),
                Err(error) => failure(request, error.to_string()),
            }
        }
        other => {
            let _ = other;
            failure(request, sentences::unknown_action(&request.action))
        }
    }
}

/// The provider a key action named (audit evidence target); absent when
/// the payload carried none.
fn key_target(request: &DaemonRequest) -> &str {
    request
        .payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// The username a user-management arm names, or empty when the payload
/// carried none — the audit line still records the attempt.
fn username_target(request: &DaemonRequest) -> &str {
    request
        .payload
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// The session ids the acting account may reach, from the one
/// identity predicate (`DispatchState::session_scope`): `None` when
/// unrestricted (the machine identity or a `sessions.any` holder —
/// the role name itself grants nothing), `Some(set)` for a named
/// account on any door — the ids `session_owners` stamps with its
/// own row, so a session nobody owns belongs to nobody. A store
/// failure answers an empty set: fail closed, never open.
fn owned_session_ids(
    data_dir: &std::path::Path,
    state: &DispatchState,
) -> Option<std::collections::HashSet<String>> {
    match state.session_scope() {
        SessionScope::Unrestricted => None,
        SessionScope::OwnedBy(user) => Some(
            crate::store::sessions::owned_session_ids(data_dir, &user)
                .into_iter()
                .collect(),
        ),
    }
}

/// One admin action into the audit chain. Evidence is best-effort at
/// the dispatch layer: the action has already happened, so a chain
/// write problem is reported, never allowed to rewrite the answer.
/// `state.actor()` and the door (`pipe`/`tcp`) say who asked from where.
/// One attachment row of the `clients:` section: who stated it, which
/// client, which door, since when. An unstated name or version reads
/// `unknown`; an unstated device drops the parenthetical.
fn attachment_row(entry: &crate::dispatch::clients::Attachment) -> String {
    let who = if entry.user.is_empty() && entry.door.as_str() == "pipe" {
        // The sessionless pipe connection: this machine's local admin.
        "local admin".to_owned()
    } else if entry.device.is_empty() {
        entry.user.clone()
    } else {
        format!("{} ({})", entry.user, entry.device)
    };
    let client = if entry.client.is_empty() {
        "unknown".to_owned()
    } else {
        format!("{} {}", entry.client, stated(&entry.version))
    };
    format!(
        "  {} \u{2014} {} \u{2014} {}, since {}",
        who,
        client,
        entry.door.as_str(),
        iso_seconds(entry.since_ms)
    )
}

/// A stated value as the screen shows it: an empty one reads `unknown`.
fn stated(value: &str) -> String {
    if value.is_empty() {
        "unknown".to_owned()
    } else {
        value.to_owned()
    }
}

/// One epoch-millisecond stamp at second precision (UTC, `Z` suffix) —
/// the shape every `since` on the status screen uses.
fn iso_seconds(ms: u64) -> String {
    let stamp = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        stamp.year(),
        u8::from(stamp.month()),
        stamp.day(),
        stamp.hour(),
        stamp.minute(),
        stamp.second()
    )
}

/// The status advice for a catalog mismatch: the catalogs decide
/// WHETHER to speak, the versions pick WHICH side is behind, and without
/// usable versions only the direction the catalogs prove is stated
/// (the host's actions unknown to the client = this client is behind).
fn compatibility_advice(
    current: &str,
    client: Option<&str>,
    unknown_to_client: &[&str],
    unknown_to_host: &[&str],
) -> Option<&'static str> {
    if unknown_to_client.is_empty() && unknown_to_host.is_empty() {
        return None;
    }
    match (
        client.and_then(crate::update::parse_version),
        crate::update::parse_version(current),
    ) {
        (Some(client), Some(current)) => Some(if client < current {
            "This client is out of date: update it."
        } else if client > current {
            "The host is out of date: update it."
        } else {
            "Client and host do not match: update both."
        }),
        _ if !unknown_to_client.is_empty() && unknown_to_host.is_empty() => {
            Some("This client is out of date: update it.")
        }
        _ => Some("Client and host do not match: update both."),
    }
}

fn audit_event(
    data_dir: &Path,
    state: &DispatchState,
    event: &str,
    target: &str,
    result: &str,
    code: &str,
) {
    crate::audit::note(
        data_dir,
        crate::audit::Evidence {
            event,
            actor: state.actor(),
            user: state.user(),
            target,
            result,
            code,
            source: if state.remote { "tcp" } else { "pipe" },
        },
    );
}

/// `audit.query`: `{limit?, event?, actor?, result?, since?, until?,
/// order?}` → `{records: [...]}`, newest first by default (`order:
/// "oldest"` walks the chain the other way), the newest matching
/// records the chain carries.
fn audit_query(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::observability::AuditQueryPayload =
        request.parse().map_err(|error| error.to_string())?;
    let limit = payload.limit;
    let event = payload.event;
    let actor = payload.actor;
    let result = payload.result;
    let since = optional_stamp(request, "since")?;
    let until = optional_stamp(request, "until")?;
    let oldest = match request.get("order") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) if text == "oldest" => true,
        Some(Value::String(text)) if text == "newest" => false,
        Some(_) => return Err("order must be newest or oldest.".to_owned()),
    };
    let mut records = crate::audit::query(
        data_dir,
        &crate::audit::Filters {
            limit: limit as usize,
            event: event.as_deref(),
            actor: actor.as_deref(),
            result: result.as_deref(),
            since,
            until,
        },
    );
    // The chain reads oldest-first; the answer presents newest-first
    // unless the caller asked for the other end.
    if !oldest {
        records.reverse();
    }
    Ok(json!({ "records": records }))
}

/// One optional RFC 3339 boundary.
fn optional_stamp(
    request: &DaemonRequest,
    name: &str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => chrono::DateTime::parse_from_rfc3339(text)
            .map(|stamp| Some(stamp.with_timezone(&chrono::Utc)))
            .map_err(|_| format!("{name} must be an RFC 3339 timestamp.")),
        Some(_) => Err(format!("{name} must be an RFC 3339 timestamp.")),
    }
}

/// Success envelope at the current protocol version, echoing the request id.
/// Shared by the dispatcher and the admission gate: every response frame in
/// the daemon is built here.
pub(crate) fn envelope_success(id: &str, result: serde_json::Value) -> DaemonResponse {
    DaemonResponse::Success {
        version: DAEMON_PROTOCOL_VERSION,
        id: id.to_owned(),
        ok: true,
        result,
    }
}

/// Failure envelope at the current protocol version, echoing the request id.
pub(crate) fn envelope_failure(id: &str, error: &str) -> DaemonResponse {
    DaemonResponse::Failure {
        version: DAEMON_PROTOCOL_VERSION,
        id: id.to_owned(),
        ok: false,
        error: error.to_owned(),
    }
}

/// Success envelope for a dispatched request.
fn success(request: &DaemonRequest, result: serde_json::Value) -> DaemonResponse {
    envelope_success(&request.id, result)
}

/// Reads one saved record for the three disk-authoritative reads (location
/// rule + full parse); `None` covers an invalid id, a missing or oversized
/// or damaged file, or a mismatched identity — all "not found" to a client.
/// The bootstrap runtime view (documented in `agent-loop.md`): the model
/// facts come from the record this turn or attach opens; catalog-backed
/// fields stay empty rather than guessed. One builder for both callers —
/// `session.send` and `attach`.
fn bootstrap_runtime_view(
    meta: &openbutler_protocol::session::SessionMeta,
    workspace_root: Option<&str>,
    approval_mode: crate::settings::schema::ApprovalMode,
) -> RuntimeViewData {
    RuntimeViewData {
        supports_session_attachments: Some(true),
        supports_projects: Some(false),
        workspace_root: workspace_root.unwrap_or_default().to_owned(),
        model_name: meta.model_id.clone(),
        provider_name: None,
        provider_id: meta.provider_id.clone(),
        model_id: meta.model_id.clone(),
        context_window_tokens: None,
        custodian_context_limit_tokens: None,
        supports_vision: false,
        reasoning_variants: Vec::new(),
        reasoning_metadata_source: None,
        reasoning_support: ReasoningSupport::ModelUnsupported,
        reasoning_default: String::new(),
        reasoning_preference: String::new(),
        show_reasoning_default: false,
        reasoning_titles: None,
        approval_mode: Some(match approval_mode {
            crate::settings::schema::ApprovalMode::Workspace => ApprovalMode::Workspace,
            crate::settings::schema::ApprovalMode::AutoReview => ApprovalMode::AutoReview,
            crate::settings::schema::ApprovalMode::FullAccess => ApprovalMode::FullAccess,
        }),
    }
}

fn load_view(data_dir: &Path, session_id: &str) -> Option<SessionView> {
    let path = state::record_path(data_dir, session_id)?;
    state::read_session_view(&path, session_id)
}

/// The search screen: a header, one line per hit, and a footer naming the
/// keywords actually used. Composed here so no client decides what a row
/// says — the same rule the picker follows.
fn session_search_lines(
    query: &str,
    matches: &[SessionSearchMatch],
    total: i64,
    terms: &[String],
    dropped: &[String],
    truncated: bool,
    elapsed_ms: u128,
) -> Vec<ScreenLine> {
    if matches.is_empty() {
        return vec![ScreenLine::plain(format!("No matches for \"{query}\"."))];
    }
    let mut tiers: Vec<&str> = Vec::new();
    for row in matches {
        if !tiers.contains(&row.tier.as_str()) {
            tiers.push(row.tier.as_str());
        }
    }
    let noun = if total == 1 { "match" } else { "matches" };
    let mut lines = vec![ScreenLine::plain(format!(
        "Search \"{query}\" · {total} {noun} · {} · {elapsed_ms} ms",
        tiers.join(", ")
    ))];
    for row in matches {
        lines.push(ScreenLine::plain(format!(
            "{}  {}  {:<9}  {}",
            row.session_id, row.entry, row.kind, row.snippet
        )));
    }
    let mut footer = format!("searched {}", terms.join(", "));
    if !dropped.is_empty() {
        footer.push_str(&format!("; dropped {}", dropped.join(", ")));
    }
    if truncated {
        footer.push_str("; more matches exist than shown");
    }
    lines.push(ScreenLine::with(Tone::Info, footer));
    lines
}

/// The picker screen: one line per row — full id first (scripts select by
/// it), then activity, `provider/model` with the running marker, and the
/// title — or the source's empty sentence. Composed here so no client
/// decides what a row says.
fn session_list_lines(sessions: &[SessionSummary]) -> Vec<ScreenLine> {
    if sessions.is_empty() {
        return vec![ScreenLine::plain("No sessions.")];
    }
    sessions
        .iter()
        .map(|session| {
            let running = if session.running == Some(true) {
                " [running]"
            } else {
                ""
            };
            ScreenLine::plain(format!(
                "{}  {}  {}/{}{running}  {}",
                session.id,
                session.updated_at,
                session.provider_id,
                session.model_id,
                session.title
            ))
        })
        .collect()
}

/// The caller's inbox scope, from the one identity predicate:
/// `None` (unrestricted) or `Some(user)` for its own rows only.
fn notification_scope(state: &DispatchState) -> Option<String> {
    match state.session_scope() {
        SessionScope::Unrestricted => None,
        SessionScope::OwnedBy(user) => Some(user),
    }
}

/// `notifications.emit`: parse the payload the contract documents, let
/// the service validate, redact and store it under the caller's
/// account, then push the live frame to that account's other
/// connections. The record is the truth; the push is best effort —
/// a dropped frame still leaves the inbox correct.
fn emit_notification(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> Result<serde_json::Value, String> {
    let payload: openbutler_protocol::payloads::integrations::NotificationsEmitPayload =
        request.parse().map_err(|error| error.to_string())?;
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
    let (view, deduped) = crate::notifications::emit(data_dir, emit)?;
    let requester = state.sink.clone();
    let delivered = host.clients().broadcast_notification(
        &view.title,
        &view.body,
        requester.as_ref(),
        Some(recipient.as_str()),
    );
    Ok(serde_json::json!({
        "id": view.id,
        "deduped": deduped,
        "notification": view,
        "delivered": delivered,
    }))
}

/// `notifications.list`: the rows, the count, and the screen the host
/// composes — marks and attention tones included, so no client decides
/// what a row says.
fn list_notifications(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> Result<serde_json::Value, String> {
    let payload: openbutler_protocol::payloads::integrations::NotificationsListPayload =
        request.parse().map_err(|error| error.to_string())?;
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
    Ok(serde_json::json!({
        "notifications": rows,
        "unread": unread,
        "lines": notification_lines(&rows),
    }))
}

/// `notifications.mark-read`: one id or the whole inbox; the count of
/// rows that actually changed comes back.
fn mark_notifications_read(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> Result<serde_json::Value, String> {
    let payload: openbutler_protocol::payloads::integrations::NotificationsMarkReadPayload =
        request.parse().map_err(|error| error.to_string())?;
    let all = payload.all;
    let id = payload.notification_id;
    let marked = crate::notifications::mark_read(
        data_dir,
        if all { None } else { id.as_deref() },
        notification_scope(state).as_deref(),
    )?;
    Ok(serde_json::json!({ "marked": marked }))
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

/// `requireString(value, name, max)`: the protocol validator with its
/// fixed message, answered as this router's error type.
pub(crate) fn require(
    value: Option<&serde_json::Value>,
    name: &'static str,
    max_bytes: usize,
) -> Result<String, String> {
    openbutler_protocol::payload::require_string(value, name, max_bytes)
        .map_err(|error| error.to_string())
}

/// The bindingKey gate (daemon-host.ts L3478-3486): the string gate
/// runs first, then the key must equal this connection's binding — both
/// identity keys case-folded on Windows only (scopeMapKey,
/// workspace-origin.ts L35); POSIX compares the exact string.
fn binding_gate(state: &DispatchState, request: &DaemonRequest) -> Result<(), String> {
    let key = require(
        request.payload.get("bindingKey"),
        "bindingKey",
        MAX_WORKSPACE_PATH_BYTES,
    )?;
    match state.binding_key.as_deref() {
        Some(binding) if binding_key_eq(binding, &key) => Ok(()),
        _ => Err(sentences::NOT_ATTACHED.to_owned()),
    }
}

/// scopeMapKey parity: the identity key for workspace maps. Both
/// spellings are composed first: a file system that reports paths in NFD
/// (macOS) and a payload that arrives in NFC name one binding, so the
/// comparison normalizes instead of trusting the byte sequence.
fn binding_key_eq(binding: &str, key: &str) -> bool {
    use unicode_normalization::UnicodeNormalization;
    let binding: String = binding.nfc().collect();
    let key: String = key.nfc().collect();
    if cfg!(windows) {
        binding.to_lowercase() == key.to_lowercase()
    } else {
        binding == key
    }
}

/// Failure envelope for a dispatched request.
fn failure(request: &DaemonRequest, error: String) -> DaemonResponse {
    envelope_failure(&request.id, &error)
}

/// Resolves everything an accepted send needs: the chat's record, the
/// live settings (provider url, default workspace), the provider
/// secret, and the assembled system prompt.
/// The source's remember half (daemon-host L3574-3580): load fresh,
/// remember the pick, save through the write transaction — best effort;
/// the caller logs and still answers accepted.
pub(crate) fn record_pick_in_settings(
    data_dir: &Path,
    provider_id: &str,
    model_id: &str,
) -> Result<(), String> {
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    crate::settings::remember_provider_model(&mut loaded.store, provider_id, model_id)?;
    crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())
}

pub(crate) fn prepare_send(
    host: &Host,
    data_dir: &Path,
    session_id: &str,
    text: String,
    images: Vec<crate::agent::QueuedImage>,
    source: UserEntrySource,
) -> Result<TurnRequest, String> {
    let path = state::record_path(data_dir, session_id).ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let record =
        state::read_session_record(&path, session_id).ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let mut meta = record.meta;
    // The pick waits at the turn boundary: `prepare_send` reads it for
    // this request, and the runner takes it into the record when the
    // turn starts (legacy `selectModel` — never under a running request).
    if let Some((provider_id, model_id)) = host.peek_model_pick(session_id) {
        meta.provider_id = provider_id;
        meta.model_id = model_id;
    }
    let context = crate::agent::context::resolve_turn_context(host, data_dir, &meta)?;
    // The runtime view every published frame carries, until the full
    // `toRuntimeView` port lands with `session.attach`. Model facts come
    // from this turn's own choice; catalog-backed fields stay empty
    // rather than guessed (documented bootstrap in agent-loop.md).
    host.set_runtime_view(
        session_id,
        bootstrap_runtime_view(
            &meta,
            context.workspace_root.as_deref(),
            context.approval_mode,
        ),
    );
    crate::agent::context::prepare_turn(
        data_dir,
        crate::agent::context::TurnInputs {
            meta: &meta,
            workspace_root: context.workspace_root,
            provider_url: context.provider_url,
            provider_key: context.provider_key,
            provider_api_key: context.provider_api_key,
            home: None,
            source,
            text,
            images,
            approval_mode: context.approval_mode,
            command_shell: context.command_shell,
            approval_timeout_seconds: context.approval_timeout_seconds,
        },
    )
}

#[cfg(test)]
mod binding_key_tests {
    use super::binding_key_eq;

    /// macOS file systems report paths in NFD while a client's payload
    /// arrives in NFC; the two spellings of one string must still match.
    #[test]
    fn nfd_and_nfc_spellings_of_one_binding_match() {
        let nfc = "Caf\u{e9}/project"; // e-acute precomposed
        let nfd = "Cafe\u{301}/project"; // e + combining acute
        assert!(binding_key_eq(nfc, nfd));
        assert!(binding_key_eq(nfd, nfc));
    }

    /// The case fold survives normalization and only folds on Windows.
    #[test]
    fn case_folding_still_applies_only_on_windows() {
        let upper = "CAFE\u{e9}";
        let lower = "cafe\u{e9}";
        assert_eq!(binding_key_eq(upper, lower), cfg!(windows));
    }

    /// Normalization and the Windows case fold compose: a decomposed
    /// upper-case spelling matches a precomposed lower-case one there.
    #[test]
    fn normalization_composes_with_the_windows_case_fold() {
        let upper_nfd = "CAFE\u{301}"; // CAFÉ, decomposed
        let lower_nfc = "caf\u{e9}"; // café, precomposed
        assert_eq!(binding_key_eq(upper_nfd, lower_nfc), cfg!(windows));
    }
}

#[cfg(test)]
mod compatibility_tests {
    use super::compatibility_advice;

    /// A full catalog says nothing, whatever the versions are: the
    /// plain skew line already carries those.
    #[test]
    fn a_matching_catalog_says_nothing() {
        assert_eq!(
            compatibility_advice("0.0.16", Some("0.0.13"), &[], &[]),
            None
        );
        assert_eq!(compatibility_advice("0.0.16", None, &[], &[]), None);
    }

    /// With both versions readable, they pick the direction - a catalog
    /// delta only decides that the advice is spoken at all.
    #[test]
    fn the_versions_pick_the_direction() {
        assert_eq!(
            compatibility_advice("0.0.16", Some("0.0.13"), &["missing"], &[]),
            Some("This client is out of date: update it.")
        );
        assert_eq!(
            compatibility_advice("0.0.14", Some("0.0.16"), &[], &["extra"]),
            Some("The host is out of date: update it.")
        );
        assert_eq!(
            compatibility_advice("0.0.14", Some("0.0.14"), &["missing"], &["extra"]),
            Some("Client and host do not match: update both.")
        );
    }

    /// Without readable versions, only the direction the catalogs prove
    /// is stated; anything else is the neutral sentence.
    #[test]
    fn without_versions_only_the_proven_direction_is_stated() {
        assert_eq!(
            compatibility_advice("0.0.16", None, &["missing"], &[]),
            Some("This client is out of date: update it.")
        );
        assert_eq!(
            compatibility_advice("0.0.16", None, &[], &["extra"]),
            Some("Client and host do not match: update both.")
        );
        assert_eq!(
            compatibility_advice("0.0.16", None, &["missing"], &["extra"]),
            Some("Client and host do not match: update both.")
        );
        assert_eq!(
            compatibility_advice("not-a-version", Some("also-not"), &["missing"], &[]),
            Some("This client is out of date: update it.")
        );
    }
}
