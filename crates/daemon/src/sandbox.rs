//! The sandbox spec: container naming, labels, mounts, and the fail-closed
//! validation every create payload passes before it may reach the Docker
//! socket (spec: "Docker isolation rules", "Docker socket — the control
//! plane holds it").
//!
//! Everything here is pure. The control plane calls [`validate_create`]
//! and refuses on the first violated rule; the daemon never imports a
//! socket path, it only builds requests from these constructors.

use std::path::{Path, PathBuf};

/// The container path every account's workspace is mounted at.
pub const WORKSPACE_TARGET: &str = "/workspace";

/// A mount: where the host tree appears inside the container.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub source: PathBuf,
    pub target: String,
    pub readonly: bool,
}

/// Network policy for a create: off unless an allowlist is configured.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NetworkPolicy {
    Disabled,
    Allowlist(Vec<String>),
}

/// The exact shape the control plane accepts for `sandbox create`.
/// Unknown fields never decode: the request type is the allowlist.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub mounts: Vec<Mount>,
    pub privileged: bool,
    pub network: NetworkPolicy,
}

/// The account id alphabet: letters, digits, underscore and dash, 1-64.
/// Anything else (path separators, dots, spaces, shell metacharacters)
/// never becomes part of a name or a path.
fn is_account_id(account_id: &str) -> bool {
    !account_id.is_empty()
        && account_id.len() <= 64
        && account_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

fn refuse(reason: &str) -> Result<(), String> {
    Err(format!("Sandbox create refused: {reason}"))
}

/// The deterministic container name for one account.
///
/// Panics on an invalid account id: callers resolve the id from the
/// authenticated account record, so an invalid id is a programming
/// error, not user input. The validation tests pin the alphabet.
pub fn container_name(account_id: &str) -> String {
    assert!(
        is_account_id(account_id),
        "account id `{account_id}` is outside the sandbox alphabet"
    );
    format!("openbutler-sandbox-{account_id}")
}

/// The ownership labels a container carries (create filters and inspect
/// checks read them back).
pub fn labels(account_id: &str) -> Vec<(String, String)> {
    assert!(
        is_account_id(account_id),
        "account id `{account_id}` is outside the sandbox alphabet"
    );
    vec![("openbutler.account".to_owned(), account_id.to_owned())]
}

/// The one mount for an account: its sandbox tree appears at
/// `sandbox_root/<account>` inside the container as `/workspace`.
pub fn mount_for(account_id: &str, sandbox_root: &Path) -> (PathBuf, String) {
    assert!(
        is_account_id(account_id),
        "account id `{account_id}` is outside the sandbox alphabet"
    );
    (sandbox_root.join(account_id), WORKSPACE_TARGET.to_owned())
}

/// True when `path` is inside `root` after a lexical normalisation that
/// collapses `.` and `..` (no filesystem access: this is a predicate
/// over the payload, and the real boundary is the container itself).
fn lexical_inside(path: &Path, root: &Path) -> bool {
    let normalise = |value: &Path| -> PathBuf {
        let mut parts: Vec<std::ffi::OsString> = Vec::new();
        for component in value.components() {
            match component {
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                std::path::Component::CurDir => {}
                other => parts.push(other.as_os_str().to_owned()),
            }
        }
        parts.iter().collect()
    };
    let path = normalise(path);
    let root = normalise(root);
    path.starts_with(&root)
}

/// The fail-closed validation the control plane runs before any docker
/// call. Every refusal starts with the fixed prefix.
pub fn validate_create(request: &CreateRequest, state_dir: &Path) -> Result<(), String> {
    if request.privileged {
        return refuse("privileged mode is never granted");
    }
    if request.name
        != request
            .labels
            .iter()
            .find(|(key, _)| key == "openbutler.account")
            .map(|(_, account)| container_name(account))
            .unwrap_or_default()
    {
        return refuse("name does not match the account label");
    }
    for (key, _) in &request.labels {
        if !key.starts_with("openbutler.") {
            return refuse("only openbutler.* labels are accepted");
        }
    }
    if request.mounts.is_empty() {
        return refuse("a container without its workspace is refused");
    }
    let account = request
        .labels
        .iter()
        .find(|(key, _)| key == "openbutler.account")
        .map(|(_, value)| value.as_str())
        .unwrap_or_default();
    let sandbox_root = request
        .mounts
        .first()
        .map(|mount| {
            mount
                .source
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        })
        .unwrap_or_default();
    if !is_account_id(account) {
        return refuse("the account label is outside the sandbox alphabet");
    }
    for mount in &request.mounts {
        if mount.target != WORKSPACE_TARGET {
            return refuse("only the workspace target may be mounted");
        }
        if !lexical_inside(&mount.source, &sandbox_root) {
            return refuse("a mount source lies outside the sandbox prefix");
        }
        if lexical_inside(&mount.source, state_dir) {
            return refuse("the state directory never mounts");
        }
        let expected = sandbox_root.join(account);
        if mount.source != expected {
            return refuse("a mount source is not this account's sandbox tree");
        }
    }
    match &request.network {
        NetworkPolicy::Disabled => {}
        NetworkPolicy::Allowlist(domains) if domains.is_empty() => {
            return refuse("an enabled network needs at least one domain");
        }
        NetworkPolicy::Allowlist(domains) => {
            for domain in domains {
                if domain.is_empty() || domain.contains(char::is_whitespace) {
                    return refuse("allowlist domains must be non-empty names");
                }
            }
        }
    }
    Ok(())
}
