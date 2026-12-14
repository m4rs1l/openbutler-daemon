//! The dispatch gates, in order, before the match: envelope
//! validation, the catalog surface, the binding partition, command
//! resolution, exposure, capability and view-only - then the
//! resolved action name the router matches on. A refusal is the
//! finished failure response; nothing here routes.

use std::path::Path;

use openbutler_protocol::action::{Exposure, find as find_action, is_known};
use openbutler_protocol::{DaemonRequest, DaemonResponse, validate_request};

use super::commands;
use super::envelope::failure;
use super::sentences;
use super::{DispatchState, MAX_WORKSPACE_PATH_BYTES, SIGN_IN_FIRST, SessionScope};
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
    "executor.origins",
    "settings.reload",
    "settings.setup",
    "settings.models",
    "settings.setup.review",
    "admin.backup",
    "admin.backup-list",
    "admin.backup-delete",
    "admin.backup-restore",
    "user.list",
    "user.add",
    "user.remove",
    "user.disable",
    "user.enable",
    "user.passwd",
    "mcp.manage",
    "oauth.begin",
    "oauth.complete",
    "sandbox.network",
    "settings.set-agent-computer",
    "settings.set-backup-schedule",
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
    "ledger.events",
    "ledger.actions",
    "ledger.prune",
    "events.retry",
    "session.search",
];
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
pub(super) fn binding_key_eq(binding: &str, key: &str) -> bool {
    use unicode_normalization::UnicodeNormalization;
    let binding: String = binding.nfc().collect();
    let key: String = key.nfc().collect();
    if cfg!(windows) {
        binding.to_lowercase() == key.to_lowercase()
    } else {
        binding == key
    }
}
/// Every gate in order, then the resolved action. `Err` carries
/// the finished refusal response (and its audit row, where the
/// gate records one); the router answers `Ok` by matching.
pub(super) fn check<'a>(
    data_dir: &Path,
    state: &DispatchState,
    request: &'a DaemonRequest,
) -> Result<&'a str, DaemonResponse> {
    if let Err(error) = validate_request(request) {
        return Err(failure(request, error.to_string()));
    }
    // The catalog is the surface (protocol `action`): a name it does not
    // declare is not an action, whatever this router happens to implement.
    if !is_known(&request.action) {
        return Err(failure(request, sentences::unknown_action(&request.action)));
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
        return Err(failure(request, error));
    }
    // `session.command` carries a name, not an effect: the registry
    // resolves it to a request the cases below already implement, so a
    // name never grows a case of its own. Resolution runs after the
    // binding gate (L3492 follows L3478): an unattached connection
    // never reaches the registry.
    let action = if request.action == "session.command" {
        match commands::daemon_command_action(request) {
            Ok(target) => target,
            Err(error) => return Err(failure(request, error)),
        }
    } else {
        request.action.as_str()
    };
    // Resolving a name never leaves the catalog: the target must be a
    // declared action too, and its exposure decides who may call it.
    let Some(entry) = find_action(action) else {
        return Err(failure(request, sentences::unknown_action(&request.action)));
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
        return Err(failure(request, sentences::local_refusal(entry.name)));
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
            return Err(failure(request, SIGN_IN_FIRST.to_owned()));
        }
        return Err(failure(request, "Permission denied.".to_owned()));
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
        return Err(failure(
            request,
            "This subagent session is view-only.".to_owned(),
        ));
    }
    Ok(action)
}
/// One admin action into the audit chain. Evidence is best-effort at
/// the dispatch layer: the action has already happened, so a chain
/// write problem is reported, never allowed to rewrite the answer.
pub(super) fn audit_event(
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
#[cfg(test)]
mod tests {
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
