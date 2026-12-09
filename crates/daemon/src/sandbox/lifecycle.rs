//! Account-boundary sandbox lifecycle (owner hard rule): the account's
//! container exists from the moment the account does and dies with it -
//! never on first use. Cold start belongs to account creation, not to
//! the user's first container tool call.
//!
//! The container is the agent's own computer: it carries its own tree
//! (`<state>-sandbox/<usr-id>/root/` - below the root only the agent's
//! own folders live, `root/proje1/...`) and the agent picks its
//! workspace inside it. Only the docker shape carries containers (the
//! native shape is one-shot by design); every function is a no-op on
//! any other shape.
//!
//! Every failure answers audit.sandbox_lifecycle(failed) so the owner
//! sees it — a silent half-created account is never allowed.

use std::path::{Path, PathBuf};

use crate::sandbox::{
    CreateRequest, InstallShape, Mount, NetworkPolicy, client::SandboxClient, container_name,
    labels,
};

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

/// The account was created: its container exists now (docker shape).
pub fn ensure_account(data_dir: &Path, account_id: &str) -> Result<(), String> {
    if !InstallShape::read(data_dir).is_some_and(|shape| shape.has_container()) {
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
/// tree is account data and goes on every install shape, whatever the
/// engine answers - a dead plane must not orphan the directory
/// ("remove deletes fundamentally"); the container part is
/// best-effort and its failure still reaches the audit chain.
pub fn remove_account(data_dir: &Path, account_id: &str) -> Result<(), String> {
    let mut failures = Vec::new();
    if InstallShape::read(data_dir).is_some_and(|shape| shape.has_container())
        && let Err(error) = SandboxClient::new().sandbox_op_sync(op_payload("remove", account_id))
    {
        failures.push(format!("the container could not be removed: {error}"));
    }
    let tree = account_tree(data_dir).join(account_id);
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
pub fn stop_account(data_dir: &Path, account_id: &str) -> Result<(), String> {
    if !InstallShape::read(data_dir).is_some_and(|shape| shape.has_container()) {
        return Ok(());
    }
    SandboxClient::new()
        .sandbox_op_sync(op_payload("stop", account_id))
        .map(|_| ())
        .map_err(|error| lifecycle_error("stop", account_id, error))
}
