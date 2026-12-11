//! `settings.set-agent-computer`: the agent computer feature switch —
//! the per-account docker containers as one admin-controlled feature.
//!
//! Enable requires docker answering right now (refused before anything
//! is written), persists the setting, then provisions every account.
//! Disable persists off first (provisioning stops immediately), then
//! stops every container. Remove persists off, then deletes every
//! container with its tree and all sandbox data — irreversible, and
//! the answer says so per account. Every per-account outcome is in
//! the answer; nothing fails silently behind a success.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payloads::identity::{AgentComputerOp, SetAgentComputerPayload};
use serde_json::{Value, json};

use crate::dispatch::Host;
use crate::sandbox::lifecycle;

fn persist(host: &Host, data_dir: &Path, value: bool) -> Result<(), String> {
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    let listen = loaded
        .store
        .daemon
        .as_ref()
        .and_then(|daemon| daemon.listen.clone());
    loaded.store.daemon = Some(crate::settings::schema::DaemonSettings {
        listen,
        agent_sandbox: Some(value),
    });
    crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
    host.reload_settings(data_dir)
        .map_err(|error| error.to_string())
}

fn run_all<F>(data_dir: &Path, operation: F) -> Result<Vec<Value>, String>
where
    F: Fn(&str) -> Result<(), String>,
{
    let rows = crate::auth::UserStore::new(data_dir)
        .list()
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| match operation(&row.id) {
            Ok(()) => json!({ "id": row.id, "ok": true }),
            Err(error) => json!({ "id": row.id, "error": error }),
        })
        .collect())
}

/// The answer: machine-readable state + per-account results, and the
/// finished screen lines (the daemon composes them; clients print).
fn answer(state: &str, done: &str, results: Vec<Value>) -> Value {
    let mut lines = vec![crate::shape::screen_line(
        "plain",
        format!("agent computer: {state}"),
    )];
    for row in &results {
        let id = row["id"].as_str().unwrap_or_default();
        lines.push(match row["error"].as_str() {
            Some(error) => crate::shape::screen_line("plain", format!("  {id} failed: {error}")),
            None => crate::shape::screen_line("plain", format!("  {id} {done}")),
        });
    }
    json!({ "state": state, "results": results, "lines": lines })
}

/// Applies one feature operation and answers the resulting state with
/// the per-account outcomes.
pub fn handle(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: SetAgentComputerPayload = request.parse().map_err(|error| error.to_string())?;
    match payload.op {
        AgentComputerOp::Enable => {
            if !lifecycle::engine_answers() {
                return Err(crate::sandbox::UNAVAILABLE.to_owned());
            }
            persist(host, data_dir, true)?;
            let results = run_all(data_dir, |id| lifecycle::ensure_account(data_dir, id, true))?;
            Ok(answer("on", "container running", results))
        }
        AgentComputerOp::Disable => {
            let was_on = lifecycle::agent_computer_on(data_dir);
            persist(host, data_dir, false)?;
            let results = run_all(data_dir, |id| lifecycle::stop_account(data_dir, id, was_on))?;
            Ok(answer("off", "container stopped", results))
        }
        AgentComputerOp::Remove => {
            let was_on = lifecycle::agent_computer_on(data_dir);
            persist(host, data_dir, false)?;
            let results = run_all(data_dir, |id| {
                lifecycle::remove_account(data_dir, id, was_on)
            })?;
            Ok(answer("removed", "removed with its sandbox data", results))
        }
    }
}
