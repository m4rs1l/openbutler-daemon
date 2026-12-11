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

#[cfg(test)]
mod tests {
    // Test fixtures speak with expect, the convention every test file
    // in this crate carries.
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::workspace_host_for;
    use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ob-test-ws-host-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    /// A session file bound to `workspace_id`, the shape the dispatch
    /// tests write (meta fields flat, `workspaceId` among them).
    fn write_bound_session(dir: &std::path::Path, sid: &str, workspace_id: &str) {
        let session_dir = dir.join("sessions").join(sid);
        std::fs::create_dir_all(&session_dir).expect("session dir");
        let body = format!(
            "{{\n  \"version\": 1,\n  \"id\": \"{sid}\",\n  \"title\": \"host test\",\n  \"createdAt\": \"2026-12-06T00:00:00.000Z\",\n  \"updatedAt\": \"2026-12-06T00:00:00.000Z\",\n  \"lastActivityAt\": \"2026-12-06T00:05:00.000Z\",\n  \"providerId\": \"p\",\n  \"modelId\": \"m\",\n  \"workspaceRoot\": \"C:/work/ws\",\n  \"workspaceId\": \"{workspace_id}\",\n  \"hasUserMessage\": true,\n  \"preview\": \"x\",\n  \"firstUserMessage\": \"start\",\n  \"lastAssistantMessage\": \"done\",\n  \"entries\": [\n    {{ \"kind\": \"user\", \"text\": \"start\", \"source\": \"terminal\" }}\n  ],\n  \"conversation\": [\n    {{ \"role\": \"user\", \"content\": \"start\" }}\n  ]\n}}\n"
        );
        std::fs::write(session_dir.join(format!("{sid}.json")), body).expect("session file");
    }

    #[test]
    fn a_bound_session_reads_its_container_host() {
        let dir = scratch("sanity");
        let sid = "ses-TEST00001";
        let record = crate::WorkspaceStore::new(&dir)
            .upsert(
                "",
                ExecutionHost::Container,
                WorkspaceKind::Selected,
                "C:/work/ws",
                crate::config::machine_id(&dir),
                true,
                1_700_000_000_000,
            )
            .expect("upsert");
        write_bound_session(&dir, sid, &record.id);
        assert_eq!(
            workspace_host_for(&dir, sid).expect("read").0,
            ExecutionHost::Container
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_failure_fails_closed_instead_of_downgrading_to_client() {
        let dir = scratch("corrupt");
        let sid = "ses-TEST00002";
        let record = crate::WorkspaceStore::new(&dir)
            .upsert(
                "",
                ExecutionHost::Container,
                WorkspaceKind::Selected,
                "C:/work/ws",
                crate::config::machine_id(&dir),
                true,
                1_700_000_000_000,
            )
            .expect("upsert");
        write_bound_session(&dir, sid, &record.id);
        // Break the store without SQL (the confinement rule keeps raw
        // statements inside the store and the ledger): the database
        // file stops being a database, so every read fails.
        std::fs::write(dir.join("openbutler.db"), b"not a database").expect("break the store");
        assert!(
            workspace_host_for(&dir, sid).is_err(),
            "a store failure must refuse, never fall back to the client host"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_vanished_workspace_record_fails_closed() {
        let dir = scratch("missing");
        let sid = "ses-TEST00003";
        write_bound_session(&dir, sid, "wsk-ZZZZZZZZZ");
        assert!(
            workspace_host_for(&dir, sid).is_err(),
            "a bound session whose record is gone must refuse"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No selection on an install that owns a sandbox: the agent starts
    /// on its own computer (the container), bound to the session's
    /// account - never on the client, because no workspace was chosen.
    #[test]
    fn a_session_without_a_workspace_starts_in_the_sandbox() {
        let dir = scratch("no-record-docker");
        let sid = "ses-TEST00004";
        crate::store::sessions::stamp_owner(&dir, sid, "usr-OWNER00001");
        std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n")
            .expect("settings");

        let (host, owner, _origin, _local_ok) =
            workspace_host_for(&dir, sid).expect("the sandbox default");
        assert_eq!(host, ExecutionHost::Container);
        assert_eq!(owner, "usr-OWNER00001");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No selection on an install without a container: there is no
    /// agent computer to fall back to, so the turn refuses until a
    /// workspace is picked (the owner's rule).
    #[test]
    fn a_session_without_a_workspace_on_a_sandboxless_install_refuses() {
        let dir = scratch("no-record-native");
        let sid = "ses-TEST00005";
        let error = workspace_host_for(&dir, sid).expect_err("no computer, no start");
        assert!(
            error.contains("pick a workspace"),
            "the fixed refusal sentence: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The account travels with the sandbox default; a session with no
    /// account stamp fails closed instead of guessing one.
    #[test]
    fn a_sandbox_default_without_an_account_fails_closed() {
        let dir = scratch("no-record-noowner");
        let sid = "ses-TEST00006";
        std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n")
            .expect("settings");

        assert!(
            workspace_host_for(&dir, sid).is_err(),
            "no account, no container: never a guessed owner"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scratch record from before the model change is not a
    /// workspace: it resolves exactly like no binding at all, so the
    /// stale rows on an existing install stop selecting the client.
    #[test]
    fn a_stale_scratch_record_resolves_to_the_sandbox_default() {
        let dir = scratch("stale-scratch");
        let sid = "ses-TEST00007";
        let record = crate::WorkspaceStore::new(&dir)
            .upsert(
                "",
                ExecutionHost::Client,
                WorkspaceKind::Scratch,
                "/tmp/opb/legacy",
                crate::config::machine_id(&dir),
                true,
                1_700_000_000_000,
            )
            .expect("upsert");
        write_bound_session(&dir, sid, &record.id);
        std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n")
            .expect("settings");
        crate::store::sessions::stamp_owner(&dir, sid, "usr-OWNER00002");

        let (host, owner, _origin, _local_ok) =
            workspace_host_for(&dir, sid).expect("the stale record is inert");
        assert_eq!(host, ExecutionHost::Container);
        assert_eq!(owner, "usr-OWNER00002");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
