//! `sandbox.network`: one account's sandbox egress mode and
//! domain allowlist. The account owner manages their own sandbox
//! (the catalog gate already required `sessions.write`); the
//! machine identity names any account. Every mutation persists
//! first, then applies to the running container live.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payloads::integrations::SandboxNetworkPayload;
use serde_json::{Value, json};

use super::DispatchState;
use crate::settings::sandbox::{
    SandboxNetworkMode, SandboxState, allowlist_add, allowlist_remove, load_account_sandbox,
    normalize_domain, save_account_sandbox,
};

fn username_id(data_dir: &Path, username: &str) -> Result<String, String> {
    crate::auth::UserStore::new(data_dir)
        .id_of(username)
        .map_err(|_| format!("Unknown account \"{username}\"."))
}

fn username_of(data_dir: &Path, account_id: &str) -> String {
    crate::auth::UserStore::new(data_dir)
        .username(account_id)
        .unwrap_or_else(|_| account_id.to_owned())
}

/// Resolves the target account: a scoped caller acts on its own
/// account (naming another is refused); the machine identity has
/// no account and must name one.
fn resolve_account(
    data_dir: &Path,
    caller: &str,
    named: Option<&str>,
    machine: bool,
) -> Result<String, String> {
    match (machine, caller.is_empty(), named) {
        (true, _, Some(name)) => username_id(data_dir, name),
        (true, _, None) => {
            Err("account is required: name the account with --account <username>.".to_owned())
        }
        (false, true, _) => Err("Sandbox network needs a signed-in account.".to_owned()),
        (false, false, None) => Ok(caller.to_owned()),
        (false, false, Some(name)) => {
            let id = username_id(data_dir, name)?;
            if id == caller {
                Ok(id)
            } else {
                Err("Cannot manage another account's sandbox.".to_owned())
            }
        }
    }
}

fn summarize(username: &str, state: &SandboxState) -> String {
    format!(
        "Sandbox network for {username} is {} ({} domains allowed).",
        state.network.as_str(),
        state.allowlist.len()
    )
}

pub fn handle(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
    logger: &crate::logging::Logger,
) -> Result<Value, String> {
    let payload: SandboxNetworkPayload = request.parse().map_err(|error| error.to_string())?;
    let account_id = resolve_account(
        data_dir,
        state.user(),
        payload.account.as_deref(),
        state.is_machine_identity(),
    )?;
    let username = username_of(data_dir, &account_id);
    let mut sandbox = load_account_sandbox(data_dir, &account_id, logger)?;

    let outcome: Result<String, String> = (|| match payload.command.as_str() {
        "get" => Ok(summarize(&username, &sandbox)),
        "set" => {
            let Some(raw) = payload.network.as_deref() else {
                return Err(
                    "sandbox.network set needs network: off, restricted, or open.".to_owned(),
                );
            };
            let Some(mode) = SandboxNetworkMode::parse(raw) else {
                return Err("network must be off, restricted, or open.".to_owned());
            };
            sandbox.network = mode;
            save_account_sandbox(data_dir, &account_id, &sandbox)?;
            crate::sandbox::lifecycle::apply_account_network(data_dir, &account_id, logger)
                .map_err(|error| format!("saved, but applying the change failed: {error}"))?;
            Ok(format!(
                "Sandbox network for {username} is now {}.",
                sandbox.network.as_str()
            ))
        }
        "allow" => {
            let Some(raw) = payload.domain.as_deref() else {
                return Err("sandbox.network allow needs a domain.".to_owned());
            };
            let Some(domain) = normalize_domain(raw) else {
                return Err("domain must be a domain name.".to_owned());
            };
            if !allowlist_add(&mut sandbox, &domain) {
                return Ok(format!(
                    "{domain} is already allowed for {username}'s sandbox."
                ));
            }
            save_account_sandbox(data_dir, &account_id, &sandbox)?;
            if sandbox.network == SandboxNetworkMode::Restricted {
                crate::sandbox::lifecycle::apply_account_network(data_dir, &account_id, logger)
                    .map_err(|error| format!("saved, but applying the change failed: {error}"))?;
            }
            Ok(format!("Allowed {domain} for {username}'s sandbox."))
        }
        "remove" => {
            let Some(raw) = payload.domain.as_deref() else {
                return Err("sandbox.network remove needs a domain.".to_owned());
            };
            let Some(domain) = normalize_domain(raw) else {
                return Err("domain must be a domain name.".to_owned());
            };
            if !allowlist_remove(&mut sandbox, &domain) {
                return Ok(format!(
                    "{domain} is not on {username}'s sandbox allowlist."
                ));
            }
            save_account_sandbox(data_dir, &account_id, &sandbox)?;
            if sandbox.network == SandboxNetworkMode::Restricted {
                crate::sandbox::lifecycle::apply_account_network(data_dir, &account_id, logger)
                    .map_err(|error| format!("saved, but applying the change failed: {error}"))?;
            }
            Ok(format!(
                "Removed {domain} from {username}'s sandbox allowlist."
            ))
        }
        _ => Err("sandbox.network action must be get, set, allow, or remove.".to_owned()),
    })();

    crate::audit::note(
        data_dir,
        crate::audit::Evidence {
            event: "audit.sandbox_network",
            actor: state.actor(),
            user: state.user(),
            target: &account_id,
            result: if outcome.is_ok() { "ok" } else { "failed" },
            code: &payload.command,
            source: "tcp",
        },
    );
    outcome.map(|sentence| {
        json!({
            "sentence": sentence,
            "network": sandbox.network.as_str(),
            "allowlist": sandbox.allowlist,
        })
    })
}
