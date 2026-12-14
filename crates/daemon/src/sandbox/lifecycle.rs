//! Account-boundary sandbox lifecycle (owner hard rule): the account's
//! container exists from the moment the account does and dies with it -
//! never on first use. Cold start belongs to account creation, not to
//! the user's first container tool call.
//!
//! The container is the agent's own computer: it carries its own tree
//! (`<state>-sandbox/<usr-id>/root/` - below the root only the agent's
//! own folders live, `root/proje1/...`) and the agent picks its
//! workspace inside it. The feature is a runtime setting
//! (`daemon.agentSandbox`, absent = off) — never an install-time
//! choice; ensure/stop are no-ops while it is off.
//!
//! Every failure answers audit.sandbox_lifecycle(failed) so the owner
//! sees it — a silent half-created account is never allowed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::process_run::output_with_timeout;
use crate::sandbox::{
    CreateRequest, Mount, NetworkPolicy, client::SandboxClient, container_name, labels,
};

/// How long `docker info` may take before the engine counts as not
/// answering: a healthy daemon replies at once, a wedged one never.
const ENGINE_INFO_TIMEOUT: Duration = Duration::from_secs(5);

/// The host tree every account's container binds: a sibling of the
/// state directory (`<state>-sandbox`), never a child of it - the
/// state directory never mounts, and validate refuses a sandbox
/// rooted inside the state tree as a mis-installation (the spec
/// tests pin both sides).
pub fn account_tree(data_dir: &Path) -> PathBuf {
    let Some(name) = data_dir.file_name() else {
        return data_dir.join("openbutler-sandbox");
    };
    let mut suffixed = name.to_os_string();
    suffixed.push("-sandbox");
    let mut sibling = data_dir.to_path_buf();
    sibling.set_file_name(suffixed);
    sibling
}

/// The agent's own root inside that tree, where its workspaces live.
pub fn account_root(account_tree: &Path) -> PathBuf {
    account_tree.join("root")
}

/// Whether the docker engine answers `docker info` right now: a
/// missing binary or a dead daemon reads as "no". Probed live at
/// feature-enable and preflight time only — never at install.
pub(crate) fn engine_answers() -> bool {
    let mut command = std::process::Command::new("docker");
    command.arg("info");
    let Ok(output) = output_with_timeout(&mut command, ENGINE_INFO_TIMEOUT) else {
        return false;
    };
    output.status.success()
}

/// Whether the agent computer feature is on for this data directory:
/// the admin setting alone (`daemon.agentSandbox`), absent = off.
/// Docker presence is probed live at the operations that need it
/// (enable, preflight); this resolver never shells out, so hot paths
/// stay cheap. The result is cached on the settings file's
/// fingerprint (path + mtime + size): hot paths call this per tool
/// execution, and the file only changes through a settings save,
/// which changes the fingerprint. An unreadable settings file
/// resolves off (fail-closed).
pub fn agent_computer_on(data_dir: &Path) -> bool {
    use std::sync::Mutex;
    use std::time::SystemTime;
    type CacheEntry = Option<(std::path::PathBuf, Option<SystemTime>, u64, bool)>;
    static CACHE: std::sync::OnceLock<Mutex<CacheEntry>> = std::sync::OnceLock::new();
    let path = crate::settings::settings_path(data_dir);
    let fingerprint = std::fs::metadata(&path)
        .ok()
        .map(|meta| (meta.modified().ok(), meta.len()));
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some((cached_path, cached_mtime, cached_len, value)) = &*cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        let (mtime, len) = fingerprint.unwrap_or((None, 0));
        if *cached_path == path && *cached_mtime == mtime && *cached_len == len {
            return *value;
        }
    }
    let value = crate::settings::load_settings(data_dir)
        .map(|loaded| {
            loaded
                .store
                .daemon
                .and_then(|daemon| daemon.agent_sandbox)
                .unwrap_or(false)
        })
        .unwrap_or(false);
    let (mtime, len) = fingerprint.unwrap_or((None, 0));
    *cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((path, mtime, len, value));
    value
}

/// One-time upgrade migration: installs that predate the setting and
/// already carry sandbox trees keep their agent computer — when no
/// setting is saved and any account tree exists, persist on. A saved
/// setting is never rewritten. Returns whether it persisted.
pub fn migrate_agent_sandbox_setting(data_dir: &Path) -> Result<bool, String> {
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    if loaded
        .store
        .daemon
        .as_ref()
        .and_then(|daemon| daemon.agent_sandbox)
        .is_some()
    {
        return Ok(false);
    }
    let has_trees = std::fs::read_dir(account_tree(data_dir))
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false);
    if !has_trees {
        return Ok(false);
    }
    let mut daemon = loaded.store.daemon.clone().unwrap_or_default();
    daemon.agent_sandbox = Some(true);
    loaded.store.daemon = Some(daemon);
    crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
    Ok(true)
}

/// Fail-closed gate for account mutations while the feature is on:
/// docker must answer and the control plane must be reachable before
/// anything is mutated, so an account never stands without its
/// computer while the feature claims on. Off: always Ok, never dials.
pub fn require_agent_computer_ready(data_dir: &Path) -> Result<(), String> {
    if !agent_computer_on(data_dir) {
        return Ok(());
    }
    if !engine_answers() {
        return Err(crate::sandbox::UNAVAILABLE.to_owned());
    }
    plane_reachable()
}

pub(crate) fn plane_reachable() -> Result<(), String> {
    use std::net::TcpStream;
    use std::time::Duration;
    let addr: std::net::SocketAddr = (
        std::net::Ipv4Addr::LOCALHOST,
        openbutler_protocol::DEFAULT_CONTROL_PLANE_PORT,
    )
        .into();
    TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map(|_| ())
        .map_err(|_| "The agent computer is not reachable on this host yet.".to_owned())
}

/// Boot heal: with the feature on, every account's container exists
/// and runs. One row per account; the caller logs failures — heal
/// never fails the boot. Off: no rows, nothing dialed.
pub fn heal_agent_computers(data_dir: &Path) -> Vec<(String, Result<(), String>)> {
    if !agent_computer_on(data_dir) {
        return Vec::new();
    }
    let Ok(rows) = crate::auth::UserStore::new(data_dir).list() else {
        return Vec::new();
    };
    rows.into_iter()
        .map(|row| (row.id.clone(), ensure_account(data_dir, &row.id, true)))
        .collect()
}

/// The one mount: the account's root appears at `/root` inside the
/// container, and the agent's own folders live straight below it.
/// The directory is created before the container asks for it.
fn ensure_tree(data_dir: &Path, account_id: &str) -> Result<PathBuf, String> {
    let tree = account_tree(data_dir).join(account_id);
    let root = account_root(&tree);
    std::fs::create_dir_all(&root)
        .map_err(|error| format!("the account sandbox tree could not be created: {error}"))?;
    Ok(tree)
}

fn request_for(account_id: &str, tree: &Path) -> CreateRequest {
    let sandbox_root = tree
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("sandbox"));
    let (source, target) = crate::sandbox::mount_for(account_id, &sandbox_root);
    CreateRequest {
        name: container_name(account_id),
        labels: labels(account_id),
        mounts: vec![Mount {
            source,
            target,
            readonly: false,
        }],
        privileged: false,
        network: NetworkPolicy::Disabled,
    }
}

fn lifecycle_error(action: &str, account_id: &str, error: String) -> String {
    let _ = (action, account_id);
    error
}

fn op_payload(op: &str, account_id: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut payload = serde_json::Map::new();
    payload.insert("op".to_owned(), serde_json::json!(op));
    payload.insert(
        "name".to_owned(),
        serde_json::json!(container_name(account_id)),
    );
    payload
}

/// The account was created: its container exists now (feature on).
/// `on` is the caller's resolved feature state — the caller decides,
/// this fn only provisions.
pub fn ensure_account(data_dir: &Path, account_id: &str, on: bool) -> Result<(), String> {
    if !on {
        return Ok(());
    }
    let tree = ensure_tree(data_dir, account_id)?;
    let client = SandboxClient::new();
    let request = request_for(account_id, &tree);
    let mut payload = serde_json::Map::new();
    payload.insert("op".to_owned(), serde_json::json!("create"));
    payload.insert("name".to_owned(), serde_json::json!(request.name));
    payload.insert("labels".to_owned(), serde_json::json!(request.labels));
    payload.insert("mounts".to_owned(), serde_json::json!(request.mounts));
    payload.insert("privileged".to_owned(), serde_json::json!(false));
    payload.insert(
        "network".to_owned(),
        serde_json::json!({ "Disabled": null }),
    );
    // Idempotent on the plane's side too (409 is the reuse path), so a
    // retried create is never a failure. The container exists AND runs
    // from this moment (owner hard rule: never on first use) - a
    // created-but-stopped box is not a sandbox the agent can use.
    client
        .sandbox_op_sync(payload)
        .map_err(|error| lifecycle_error("create", account_id, error))?;
    client
        .sandbox_op_sync(op_payload("start", account_id))
        .map(|_| ())
        .map_err(|error| lifecycle_error("start", account_id, error))
}

/// The account was removed: its container and tree go with it. The
/// tree is account data and goes whether the feature is on or off,
/// whatever the engine answers - a dead plane must not orphan the
/// directory ("remove deletes fundamentally"); the container part is
/// best-effort and its failure still reaches the audit chain.
pub fn remove_account(data_dir: &Path, account_id: &str, on: bool) -> Result<(), String> {
    let mut failures = Vec::new();
    let tree = account_tree(data_dir).join(account_id);
    // The container may exist even with the feature off (disabled stops
    // containers, it does not delete them): attempt the removal when
    // the feature is on or a tree proves provisioning happened.
    if (on || tree.exists())
        && let Err(error) = SandboxClient::new().sandbox_op_sync(op_payload("remove", account_id))
    {
        failures.push(format!("the container could not be removed: {error}"));
    }
    if tree.exists()
        && let Err(error) = std::fs::remove_dir_all(&tree)
    {
        failures.push(format!("the account tree could not be removed: {error}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// The account was disabled: its container stops (it may come back on
/// enable). Enable reverses this with [`ensure_account`].
pub fn stop_account(_data_dir: &Path, account_id: &str, on: bool) -> Result<(), String> {
    if !on {
        return Ok(());
    }
    SandboxClient::new()
        .sandbox_op_sync(op_payload("stop", account_id))
        .map(|_| ())
        .map_err(|error| lifecycle_error("stop", account_id, error))
}
