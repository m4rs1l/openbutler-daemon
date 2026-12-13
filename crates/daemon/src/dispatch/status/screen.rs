//! `status`: the host's own rows plus this connection's session row.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

use super::super::notifications::notification_scope;
use crate::dispatch::{DispatchState, Host, SessionScope, failure, success};

pub fn status(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The client states the actions it knows; a malformed list is
    // refused before the answer is built — the typed parse owns
    // the shape gate in the arm's original position.
    if let Err(error) = request.parse::<openbutler_protocol::payloads::identity::StatusPayload>() {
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
        // The counter field is presence information too: a scoped
        // caller reads its own visible count, never the host total
        // the filtered roster above just declined to show.
        if matches!(state.session_scope(), SessionScope::OwnedBy(_)) {
            object.insert("connectedClients".to_owned(), json!(attachments.len()));
        }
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
                if let Some(entry) = state.roster_id.and_then(|id| host.clients().attachment(id)) {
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
                let declared: std::collections::HashSet<&str> = openbutler_protocol::ACTIONS
                    .iter()
                    .map(|action| action.name)
                    .collect();
                let unknown_to_client: Vec<&str> = declared.difference(&known).copied().collect();
                let unknown_to_host: Vec<&str> = known.difference(&declared).copied().collect();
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

/// One attachment row of the `clients:` section: who stated it, which
/// client, which door, since when. An unstated name or version reads
/// `unknown`; an unstated device drops the parenthetical.
pub(crate) fn attachment_row(entry: &crate::dispatch::clients::Attachment) -> String {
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
pub(crate) fn stated(value: &str) -> String {
    if value.is_empty() {
        "unknown".to_owned()
    } else {
        value.to_owned()
    }
}

/// One epoch-millisecond stamp at second precision (UTC, `Z` suffix) —
/// the shape every `since` on the status screen uses.
pub(crate) fn iso_seconds(ms: u64) -> String {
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
pub(crate) fn compatibility_advice(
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
