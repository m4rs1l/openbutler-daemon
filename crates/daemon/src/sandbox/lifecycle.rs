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
    CreateNetwork, CreateRequest, Mount, client::SandboxClient, container_name,
    internal_network_name, labels, proxy_name,
};

/// The control-plane ops the lifecycle drives. Production is
/// [`SandboxClient`]; tests record the op sequence with a fake so
/// ordering rules (network before create) are pinned without a
/// Docker engine.
pub(crate) trait SandboxOps {
    fn sandbox_op_sync(
        &self,
        payload: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, String>;
}

impl SandboxOps for SandboxClient {
    fn sandbox_op_sync(
        &self,
        payload: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        SandboxClient::sandbox_op_sync(self, payload)
    }
}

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
pub fn heal_agent_computers(
    data_dir: &Path,
    logger: &crate::logging::Logger,
) -> Vec<(String, Result<(), String>)> {
    if !agent_computer_on(data_dir) {
        return Vec::new();
    }
    let Ok(rows) = crate::auth::UserStore::new(data_dir).list() else {
        return Vec::new();
    };
    rows.into_iter()
        .map(|row| {
            (
                row.id.clone(),
                ensure_account(data_dir, &row.id, true, logger),
            )
        })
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

fn request_for(
    account_id: &str,
    tree: &Path,
    state: &crate::settings::sandbox::SandboxState,
) -> CreateRequest {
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
        network: match state.network {
            crate::settings::sandbox::SandboxNetworkMode::Off => CreateNetwork::Disabled,
            crate::settings::sandbox::SandboxNetworkMode::Open => CreateNetwork::Bridge,
            crate::settings::sandbox::SandboxNetworkMode::Restricted => {
                CreateNetwork::Internal(internal_network_name(account_id))
            }
        },
        image: None,
        proxy: false,
    }
}

/// The proxy container's create request: pinned image, one
/// read-only configuration mount, internal network only (the
/// bridge attachment is a lifecycle connect, like the agent
/// box's mode changes).
fn proxy_request_for(account_id: &str, tree: &Path) -> CreateRequest {
    let mut proxy_labels = labels(account_id);
    proxy_labels.push(("openbutler.proxy".to_owned(), "true".to_owned()));
    CreateRequest {
        name: proxy_name(account_id),
        labels: proxy_labels,
        mounts: vec![Mount {
            source: tree.join("proxy").join("3proxy.cfg"),
            target: crate::sandbox::PROXY_CONFIG_TARGET.to_owned(),
            readonly: true,
        }],
        privileged: false,
        network: CreateNetwork::Internal(internal_network_name(account_id)),
        image: Some(crate::sandbox::PROXY_IMAGE.to_owned()),
        proxy: true,
    }
}

/// The `sandbox create` payload for one validated request.
fn create_payload(request: &CreateRequest) -> serde_json::Map<String, serde_json::Value> {
    let mut payload = serde_json::Map::new();
    payload.insert("op".to_owned(), serde_json::json!("create"));
    payload.insert("name".to_owned(), serde_json::json!(request.name));
    payload.insert("labels".to_owned(), serde_json::json!(request.labels));
    payload.insert("mounts".to_owned(), serde_json::json!(request.mounts));
    payload.insert("privileged".to_owned(), serde_json::json!(false));
    payload.insert(
        "network".to_owned(),
        match &request.network {
            CreateNetwork::Disabled => serde_json::json!({ "Disabled": null }),
            CreateNetwork::Bridge => serde_json::json!("Bridge"),
            CreateNetwork::Internal(name) => serde_json::json!({ "Internal": name }),
        },
    );
    if let Some(image) = &request.image {
        payload.insert("image".to_owned(), serde_json::json!(image));
    }
    if request.proxy {
        payload.insert("proxy".to_owned(), serde_json::json!(true));
    }
    payload
}

fn op_payload_named(op: &str, name: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut payload = serde_json::Map::new();
    payload.insert("op".to_owned(), serde_json::json!(op));
    payload.insert("name".to_owned(), serde_json::json!(name));
    payload
}

/// The networks one container is attached to, read back through
/// the inspect op (the reconcile decisions read this, never a
/// cached guess).
fn attached_networks<O: SandboxOps>(client: &O, name: &str) -> Result<Vec<String>, String> {
    let value = client.sandbox_op_sync(op_payload_named("inspect", name))?;
    let info_text = value
        .get("info")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("{}");
    let info: serde_json::Value =
        serde_json::from_str(info_text).unwrap_or(serde_json::Value::Null);
    let networks = info
        .pointer("/NetworkSettings/Networks")
        .and_then(serde_json::Value::as_object);
    Ok(networks
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default())
}

fn network_op<O: SandboxOps>(
    client: &O,
    op: &str,
    name: &str,
    network: Option<&str>,
    account_id: &str,
) -> Result<(), String> {
    let mut payload = op_payload_named(op, name);
    if let Some(network) = network {
        payload.insert("network".to_owned(), serde_json::json!(network));
    }
    client
        .sandbox_op_sync(payload)
        .map(|_| ())
        .map_err(|error| lifecycle_error(op, account_id, error))
}

/// Writes the proxy configuration the daemon generated from the
/// account allowlist, atomically (staging + rename), into the
/// proxy tree the agent container cannot see.
fn write_proxy_config(tree: &Path, allowlist: &[String]) -> Result<(), String> {
    let dir = tree.join("proxy");
    std::fs::create_dir_all(&dir).map_err(|error| {
        format!("the proxy configuration directory could not be created: {error}")
    })?;
    let staging = dir.join("3proxy.cfg.tmp");
    std::fs::write(&staging, crate::settings::sandbox::proxy_config(allowlist))
        .map_err(|error| format!("the proxy configuration could not be written: {error}"))?;
    std::fs::rename(&staging, dir.join("3proxy.cfg"))
        .map_err(|error| format!("the proxy configuration could not be installed: {error}"))
}

/// Stops the account's proxy container when it exists; absence is
/// the goal state, so every error is swallowed here.
fn stop_proxy<O: SandboxOps>(client: &O, account_id: &str) {
    let _ = client.sandbox_op_sync(op_payload_named("stop", &proxy_name(account_id)));
}

/// Ensures the account's egress proxy: configuration written,
/// container created when absent (attached to the internal
/// network plus the bridge), restarted when present so a
/// rewritten configuration takes effect.
fn ensure_proxy<O: SandboxOps>(
    client: &O,
    data_dir: &Path,
    account_id: &str,
    allowlist: &[String],
) -> Result<(), String> {
    let tree = account_tree(data_dir).join(account_id);
    write_proxy_config(&tree, allowlist)?;
    let net = internal_network_name(account_id);
    let proxy = proxy_name(account_id);
    client
        .sandbox_op_sync(op_payload_named("ensure-network", &net))
        .map(|_| ())
        .map_err(|error| lifecycle_error("ensure-network", account_id, error))?;
    let exists = client
        .sandbox_op_sync(op_payload_named("inspect", &proxy))
        .is_ok();
    if !exists {
        let request = proxy_request_for(account_id, &tree);
        client
            .sandbox_op_sync(create_payload(&request))
            .map_err(|error| lifecycle_error("create", account_id, error))?;
        network_op(
            client,
            "connect-network",
            &proxy,
            Some("bridge"),
            account_id,
        )?;
        client
            .sandbox_op_sync(op_payload_named("start", &proxy))
            .map(|_| ())
            .map_err(|error| lifecycle_error("start", account_id, error))?;
    } else {
        let _ = client.sandbox_op_sync(op_payload_named("stop", &proxy));
        let attached = attached_networks(client, &proxy).unwrap_or_default();
        if !attached.iter().any(|name| name == "bridge") {
            network_op(
                client,
                "connect-network",
                &proxy,
                Some("bridge"),
                account_id,
            )?;
        }
        client
            .sandbox_op_sync(op_payload_named("start", &proxy))
            .map(|_| ())
            .map_err(|error| lifecycle_error("start", account_id, error))?;
    }
    Ok(())
}

/// Brings one running account container's attachments in line
/// with its persisted network mode. The create path already
/// encodes the mode for fresh boxes; this covers flips on live
/// ones and heal-time drift.
fn reconcile_network<O: SandboxOps>(
    client: &O,
    data_dir: &Path,
    account_id: &str,
    state: &crate::settings::sandbox::SandboxState,
) -> Result<(), String> {
    use crate::settings::sandbox::SandboxNetworkMode;

    let agent = container_name(account_id);
    let net = internal_network_name(account_id);
    let attached = attached_networks(client, &agent)?;
    let on_bridge = attached.iter().any(|name| name == "bridge");
    let on_internal = attached.iter().any(|name| name == &net);
    match state.network {
        SandboxNetworkMode::Off => {
            if on_internal {
                network_op(client, "disconnect-network", &agent, Some(&net), account_id)?;
            }
            if on_bridge {
                network_op(
                    client,
                    "disconnect-network",
                    &agent,
                    Some("bridge"),
                    account_id,
                )?;
            }
            stop_proxy(client, account_id);
            Ok(())
        }
        SandboxNetworkMode::Open => {
            if on_internal {
                network_op(client, "disconnect-network", &agent, Some(&net), account_id)?;
            }
            if !on_bridge {
                network_op(
                    client,
                    "connect-network",
                    &agent,
                    Some("bridge"),
                    account_id,
                )?;
            }
            stop_proxy(client, account_id);
            Ok(())
        }
        SandboxNetworkMode::Restricted => {
            ensure_proxy(client, data_dir, account_id, &state.allowlist)?;
            if on_bridge {
                network_op(
                    client,
                    "disconnect-network",
                    &agent,
                    Some("bridge"),
                    account_id,
                )?;
            }
            if !on_internal {
                network_op(client, "connect-network", &agent, Some(&net), account_id)?;
            }
            Ok(())
        }
    }
}

/// Applies the account's persisted sandbox network state to its
/// running container (the dispatch door for mode changes; with
/// the feature off it is a no-op and the boot heal applies the
/// state when the feature comes on).
pub fn apply_account_network(
    data_dir: &Path,
    account_id: &str,
    logger: &crate::logging::Logger,
) -> Result<(), String> {
    if !agent_computer_on(data_dir) {
        return Ok(());
    }
    let state = crate::settings::sandbox::load_account_sandbox(data_dir, account_id, logger)
        .unwrap_or_default();
    let client = SandboxClient::new();
    reconcile_network(&client, data_dir, account_id, &state)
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
pub fn ensure_account(
    data_dir: &Path,
    account_id: &str,
    on: bool,
    logger: &crate::logging::Logger,
) -> Result<(), String> {
    let client = SandboxClient::new();
    ensure_account_with(data_dir, account_id, on, &client, logger)
}

fn ensure_account_with<O: SandboxOps>(
    data_dir: &Path,
    account_id: &str,
    on: bool,
    client: &O,
    logger: &crate::logging::Logger,
) -> Result<(), String> {
    if !on {
        return Ok(());
    }
    let tree = ensure_tree(data_dir, account_id)?;
    let state = crate::settings::sandbox::load_account_sandbox(data_dir, account_id, logger)
        .unwrap_or_default();
    let request = request_for(account_id, &tree, &state);
    // The internal network must exist before the container is
    // created against it: Docker resolves the endpoint at start
    // time, so create-then-start against a missing network wedges
    // the box in Created on every boot (reconcile below would have
    // created it, but start never reached it).
    if state.network == crate::settings::sandbox::SandboxNetworkMode::Restricted {
        let net = internal_network_name(account_id);
        client
            .sandbox_op_sync(op_payload_named("ensure-network", &net))
            .map_err(|error| lifecycle_error("ensure-network", account_id, error))?;
    }
    // Idempotent on the plane's side too (409 is the reuse path), so a
    // retried create is never a failure. The container exists AND runs
    // from this moment (owner hard rule: never on first use) - a
    // created-but-stopped box is not a sandbox the agent can use.
    client
        .sandbox_op_sync(create_payload(&request))
        .map_err(|error| lifecycle_error("create", account_id, error))?;
    let mut start_payload = op_payload("start", account_id);
    if state.network == crate::settings::sandbox::SandboxNetworkMode::Restricted {
        start_payload.insert(
            "env".to_owned(),
            serde_json::json!(crate::settings::sandbox::proxy_env(account_id)),
        );
    }
    client
        .sandbox_op_sync(start_payload)
        .map_err(|error| lifecycle_error("start", account_id, error))?;
    reconcile_network(client, data_dir, account_id, &state)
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
    if on || tree.exists() {
        let client = SandboxClient::new();
        if let Err(error) = client.sandbox_op_sync(op_payload("remove", account_id)) {
            failures.push(format!("the container could not be removed: {error}"));
        }
        let proxy = proxy_name(account_id);
        if let Err(error) = client.sandbox_op_sync(op_payload_named("remove", &proxy)) {
            failures.push(format!("the proxy container could not be removed: {error}"));
        }
        let mut payload = serde_json::Map::new();
        payload.insert("op".to_owned(), serde_json::json!("remove-network"));
        payload.insert(
            "name".to_owned(),
            serde_json::json!(internal_network_name(account_id)),
        );
        if let Err(error) = client.sandbox_op_sync(payload) {
            failures.push(format!("the sandbox network could not be removed: {error}"));
        }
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::ensure_account_with;
    use serde_json::{Map, Value};
    use std::sync::Mutex;

    /// Records every op payload and answers success uniformly:
    /// inspect reports no networks, everything else is a no-op.
    struct RecordingOps {
        ops: Mutex<Vec<Map<String, Value>>>,
    }

    impl super::SandboxOps for RecordingOps {
        fn sandbox_op_sync(&self, payload: Map<String, Value>) -> Result<Value, String> {
            self.ops.lock().unwrap().push(payload);
            Ok(serde_json::json!({ "info": "{}" }))
        }
    }

    fn op_names(ops: &RecordingOps) -> Vec<String> {
        ops.ops
            .lock()
            .unwrap()
            .iter()
            .filter_map(|payload| payload.get("op").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    /// Restricted fresh account: the internal network is ensured
    /// BEFORE the agent container is created against it (regression:
    /// create+start ran first and wedged the box in Created with
    /// "network not found" when reconcile never got to run).
    #[test]
    fn restricted_ensure_creates_the_network_before_the_container() {
        let dir = std::env::temp_dir().join(format!("ob-lifecycle-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tree = super::account_tree(&dir);
        let ops = RecordingOps {
            ops: Mutex::new(Vec::new()),
        };
        ensure_account_with(
            &dir,
            "usr-order01",
            true,
            &ops,
            &crate::logging::Logger::discarded(),
        )
        .expect("ensure restricted");
        let names = op_names(&ops);
        let network_at = names
            .iter()
            .position(|op| op == "ensure-network")
            .expect("network ensured");
        let create_at = names
            .iter()
            .position(|op| op == "create")
            .expect("container created");
        assert!(
            network_at < create_at,
            "ensure-network precedes create: {names:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tree);
    }
}
