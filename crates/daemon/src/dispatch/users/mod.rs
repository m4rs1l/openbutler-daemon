//! The account lifecycle over the wire: `user.list` reads the directory,
//! the four mutating arms (`user.add`/`remove`/`disable`/`enable`) write it.
//!
//! Every decision stays in the store — a taken username, the requester's own
//! account, the last admin standing — and the host answers with the store's
//! own sentence, so the refusal a client sees is the one the host carries.
//! The verifier never enters an answer, and `user.list` records nothing
//! (reading the directory changes nothing; `keys.list` follows the same
//! rule) while the mutating arms record ok/failed against the account that
//! asked.

mod add;
mod disable;
mod enable;
mod remove;

pub(super) use add::add_account;
pub(super) use disable::disable_account;
pub(super) use enable::enable_account;
pub(super) use remove::remove_account;

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use crate::auth::UserStore;
use crate::shape::screen_line;

/// The account directory without verifiers: the rows for data readers
/// and the screen the client prints - the host composes both, so the
/// default answer is never a raw JSON dump in the terminal.
pub fn list(data_dir: &Path) -> Result<Value, String> {
    let rows = UserStore::new(data_dir)
        .list()
        .map_err(|error| error.to_string())?;
    let users: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "username": row.username,
                "role": row.role,
                "enabled": row.enabled,
                "createdAt": row.created_at,
            })
        })
        .collect();
    let mut lines = Vec::with_capacity(users.len() + 2);
    if users.is_empty() {
        lines.push(screen_line("plain", "No accounts.".to_owned()));
    } else {
        lines.push(screen_line(
            "plain",
            format!("{:<10} {}", "accounts:", users.len()),
        ));
        for row in &users {
            let status = if row["enabled"] == json!(true) {
                "enabled"
            } else {
                "disabled"
            };
            lines.push(screen_line(
                "plain",
                format!(
                    "  {:<12} {:<8} {}",
                    row["username"].as_str().unwrap_or_default(),
                    row["role"].as_str().unwrap_or_default(),
                    status
                ),
            ));
        }
    }
    Ok(json!({ "users": users, "lines": lines }))
}

/// Adds an account under a role; the answer carries the host's line and
/// the new `usr-` id, never the verifier. The first account on an empty
/// host is its admin whatever the payload asks for — an empty host needs
/// someone who can manage it, and `create` enforces that rule.
pub fn add(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::UserAddPayload =
        request.parse().map_err(|error| error.to_string())?;
    let username = payload.username;
    let password = payload.password;
    let role = payload.role;
    let store = UserStore::new(data_dir);
    let (summary, role) = if store.is_empty().map_err(|error| error.to_string())? {
        (
            store
                .create(&username, &password)
                .map_err(|error| error.to_string())?,
            "admin",
        )
    } else {
        (
            store
                .add(&username, &password, &role)
                .map_err(|error| error.to_string())?,
            role.as_str(),
        )
    };
    let sentence = format!("Account {} added with the {} role.", summary.username, role);
    Ok(json!({
        "id": summary.id,
        "username": summary.username,
        "role": role,
        "createdAt": summary.created_at,
        "lines": [screen_line("success", sentence)],
    }))
}

/// Removes an account together with everything that hangs from it. The
/// requester names itself through the connection, never the payload: a
/// client cannot ask to remove someone else under another identity.
pub fn remove(data_dir: &Path, request: &DaemonRequest, requester: &str) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::UserRemovePayload =
        request.parse().map_err(|error| error.to_string())?;
    let username = payload.username;
    UserStore::new(data_dir)
        .remove(requester, &username)
        .map_err(|error| error.to_string())?;
    let sentence = format!("Account {username} removed with its sessions.");
    Ok(json!({
        "username": username,
        "lines": [screen_line("success", sentence)],
    }))
}

/// Changes the caller's own password: current proof, next stored, and
/// every device session that account held dies with the old credential.
pub fn passwd(
    data_dir: &Path,
    request: &DaemonRequest,
    requester_user_id: &str,
) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::UserPasswdPayload =
        request.parse().map_err(|error| error.to_string())?;
    let current = payload.current;
    let next = payload.next;
    UserStore::new(data_dir)
        .change_password(requester_user_id, &current, &next)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "lines": [screen_line(
            "success",
            "Password changed; this account's device sessions were signed out.",
        )],
    }))
}

/// Signs an account off: sign-in stops and every device session it holds
/// is revoked in the same call.
pub fn disable(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::UserDisablePayload =
        request.parse().map_err(|error| error.to_string())?;
    let username = payload.username;
    UserStore::new(data_dir)
        .disable(&username)
        .map_err(|error| error.to_string())?;
    let sentence = format!("Account {username} signed off; its sessions revoked.");
    Ok(json!({
        "username": username,
        "lines": [screen_line("success", sentence)],
    }))
}

/// Signs a disabled account back in; the rows were kept.
pub fn enable(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::UserEnablePayload =
        request.parse().map_err(|error| error.to_string())?;
    let username = payload.username;
    UserStore::new(data_dir)
        .enable(&username)
        .map_err(|error| error.to_string())?;
    let sentence = format!("Account {username} can sign in again.");
    Ok(json!({
        "username": username,
        "lines": [screen_line("success", sentence)],
    }))
}
