//! Workspace binding: the execution host a session's record binds it
//! to, the sandbox default when nothing was chosen, and the account
//! visibility snapshot tool contexts carry.

use openbutler_protocol::session::ExecutionHost;

use super::super::TurnRunner;

/// The refusal a bound session gets when its workspace record cannot be
/// read: the call never falls back to a less contained host.
const WORKSPACE_READ_FAILURE: &str = "The workspace record could not be read.";

/// No workspace was chosen and this install owns no sandbox: there is
/// no agent computer to start on, so the turn names what is missing
/// (the owner's rule: no selection, no client host).
const NO_WORKSPACE_SENTENCE: &str =
    "This session has no workspace; pick a workspace before working.";

/// The execution host for a session with no workspace selection: the
/// account's own sandbox on an install that owns one, a refusal
/// anywhere else - never the client, because nothing was chosen.
pub(crate) fn sandbox_default(
    data_root: &std::path::Path,
    session_id: &str,
) -> Result<(ExecutionHost, String, String, bool), String> {
    if !crate::sandbox::lifecycle::agent_computer_on(data_root) {
        return Err(NO_WORKSPACE_SENTENCE.to_owned());
    }
    let owner = crate::store::sessions::owner_of(data_root, session_id);
    if owner.is_empty() {
        return Err(NO_WORKSPACE_SENTENCE.to_owned());
    }
    // No record means no machine affinity: the empty origin keeps the
    // call on this daemon's own backend (route_origin's local branch).
    // Host is Container here, so routing never consults locality.
    Ok((ExecutionHost::Container, owner, String::new(), false))
}

/// The execution host bound to a session's workspace record — the
/// client default until a record exists (selection stamps one). From the
/// moment a session IS bound, a store failure or a vanished row answers
/// an error: the pipeline forbids container-to-client downgrades, and a
/// transient read error must not smuggle one past that gate.
pub(crate) fn workspace_host_for(
    data_root: &std::path::Path,
    session_id: &str,
) -> Result<(ExecutionHost, String, String, bool), String> {
    let Some(path) = crate::state::record_path(data_root, session_id) else {
        return sandbox_default(data_root, session_id);
    };
    let Some(view) = crate::state::read_session_view(&path, session_id) else {
        return sandbox_default(data_root, session_id);
    };
    let Some(workspace_id) = view.meta.workspace_id else {
        return sandbox_default(data_root, session_id);
    };
    let record = crate::store::workspaces::WorkspaceStore::new(data_root)
        .get(&workspace_id)
        .map_err(|_| WORKSPACE_READ_FAILURE.to_owned())?
        .ok_or_else(|| WORKSPACE_READ_FAILURE.to_owned())?;
    // A scratch record from before the model change is not a
    // workspace: the junk drawer never selects a host, so a stale
    // binding resolves exactly like no binding at all.
    if record.kind == openbutler_protocol::session::WorkspaceKind::Scratch {
        return sandbox_default(data_root, session_id);
    }
    // The owner travels with the host: the container backend names the
    // account's own sandbox from it (never a guess at call time). The
    // origin travels with both: the router picks the backend machine
    // from it (spec: remote client executor). Locality travels too:
    // the router's local branch needs the record's provenance.
    Ok((record.host, record.owner, record.origin, record.local_ok))
}

/// Whether an account is unrestricted for session visibility (the
/// machine identity or a `sessions.any` holder), resolved from the
/// account store once per turn context instead of per tool call:
/// the snapshot the session tools read. An unknown account or a
/// store failure answers restricted — fail closed.
pub(crate) fn account_is_unrestricted(data_root: &std::path::Path, account: &str) -> bool {
    if account.is_empty() {
        return true;
    }
    crate::auth::UserStore::new(data_root)
        .role_and_capabilities(account)
        .map(|(_, capabilities)| {
            capabilities
                .iter()
                .any(|key| key == openbutler_protocol::Capability::SessionsAny.as_str())
        })
        .unwrap_or(false)
}

impl TurnRunner {
    /// The execution host bound to this session's workspace record; the
    /// client default until a record exists (selection stamps one).
    pub(crate) fn workspace_binding(
        &self,
    ) -> Result<(ExecutionHost, String, String, bool), String> {
        workspace_host_for(&self.data_root, &self.session_id)
    }
}
