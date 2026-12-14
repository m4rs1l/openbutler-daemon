//! The sandbox spec: container naming, labels, mounts, and the fail-closed
//! validation every create payload passes before it may reach the Docker
//! socket (spec: "Docker isolation rules", "Docker socket — the control
//! plane holds it").
//!
//! Everything here is pure. The control plane calls [`validate_create`]
//! and refuses on the first violated rule; the daemon never imports a
//! socket path, it only builds requests from these constructors.

pub mod client;
pub mod lifecycle;
pub mod native;
pub mod transport;
pub use transport::{DockerTransport, UNAVAILABLE};

use std::path::{Path, PathBuf};

/// The container path every account's workspace is mounted at.
/// Where the account's root appears inside the container: the
/// `openbutler` user's own home, so the agent's workspace is its home
/// directory (a bare `cd` lands on the root) and the user owns the
/// path without any permission carve-outs.
pub const WORKSPACE_TARGET: &str = "/home/openbutler";

/// Lexically collapses a container path: `.` segments drop, `..`
/// pops (refusing to pop past the container root). The exec doors
/// normalize every caller-supplied cwd through this before the
/// under-workspace check, so `/home/openbutler/../../etc` lands
/// outside the prefix check instead of slipping the string test.
pub(crate) fn normalize_container_cwd(cwd: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for segment in cwd.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// Whether a normalized container path sits at or under the
/// workspace mount (segment-aware: a sibling sharing the string
/// prefix is outside).
pub(crate) fn under_workdir(normalized: &str) -> bool {
    normalized == WORKSPACE_TARGET
        || normalized
            .strip_prefix(WORKSPACE_TARGET)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A mount: where the host tree appears inside the container.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub source: PathBuf,
    pub target: String,
    pub readonly: bool,
}

/// Network attachment for one create. `Disabled` is today's
/// default (no interfaces at all); `Bridge` is the default Docker
/// bridge (unrestricted egress); `Internal` attaches only to the
/// account's internal network, whose sole egress is its proxy
/// container — the restricted mode's boundary is that topology,
/// not proxy cooperation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CreateNetwork {
    Disabled,
    Bridge,
    Internal(String),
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
    pub network: CreateNetwork,
    /// The image to run; `None` is the agent image. A proxy
    /// container names the pinned proxy image and nothing else
    /// (validated in [`validate_create`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// True for the account's egress proxy container: its name,
    /// mount, image and network are pinned by validation.
    #[serde(default)]
    pub proxy: bool,
}

/// The pinned egress-proxy image (3proxy, multi-arch): the only
/// image a proxy container may run. Digest-pinned so an update is
/// a deliberate change here, never a floating tag drift.
pub const PROXY_IMAGE: &str =
    "3proxy/3proxy@sha256:25e5f85dc5b5bb8ad2dea1d657ff8310071fec46e47dc43a59b60f3b1ca2143b";

/// Where the proxy configuration appears inside the proxy
/// container (the one mount a proxy container may carry).
pub const PROXY_CONFIG_TARGET: &str = "/etc/3proxy/3proxy.cfg";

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

/// The proxy container name for one account (same alphabet rule
/// and panic contract as [`container_name`]).
pub fn proxy_name(account_id: &str) -> String {
    assert!(
        is_account_id(account_id),
        "account id `{account_id}` is outside the sandbox alphabet"
    );
    format!("openbutler-proxy-{account_id}")
}

/// The internal network one account's box and proxy share: no
/// egress of its own, the proxy container bridges it out.
pub fn internal_network_name(account_id: &str) -> String {
    assert!(
        is_account_id(account_id),
        "account id `{account_id}` is outside the sandbox alphabet"
    );
    format!("openbutler-net-{account_id}")
}

/// True when `name` is an internal network name for some account.
pub fn is_internal_network_name(name: &str) -> bool {
    name.strip_prefix("openbutler-net-")
        .is_some_and(is_account_id)
}

/// The account a container or network name belongs to: the suffix
/// after either owned prefix, alphabet-checked.
pub fn account_from_name(name: &str) -> Option<&str> {
    for prefix in [
        "openbutler-sandbox-",
        "openbutler-proxy-",
        "openbutler-net-",
    ] {
        if let Some(account) = name.strip_prefix(prefix) {
            return is_account_id(account).then_some(account);
        }
    }
    None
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
    // The account's root, not the account directory: the tree holds
    // exactly `root/`, and below it only the agent's own folders live
    // (`root/proje1/...`) - the mount shows the root itself.
    (
        sandbox_root.join(account_id).join("root"),
        WORKSPACE_TARGET.to_owned(),
    )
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

/// The transport the control plane drives after validation. Task 3 ships
/// the docker implementation; the seam exists so validation and the
/// action's framing are testable without a socket. Futures are boxed so
/// the trait stays object-safe behind `&dyn`.
pub trait SandboxTransport: Send + Sync {
    fn create<'a>(
        &'a self,
        request: &'a CreateRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;
    /// Starts a container. `env` additions (KEY=value strings)
    /// apply to the agent box's setup exec — the restricted
    /// mode's proxy variables, so tool installation at start
    /// rides the same egress policy as agent work.
    fn start<'a>(
        &'a self,
        name: &'a str,
        env: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;
    fn stop<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;
    fn inspect<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>;
    /// Removes the container (the account was removed: its container
    /// dies with it). A missing container is success - removal is
    /// idempotent.
    fn remove<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;
    /// Runs one argv inside the running container and answers with its
    /// stdout, stderr and exit code (the shell path of `host=container`).
    fn exec<'a>(
        &'a self,
        name: &'a str,
        command: &'a [String],
        working_dir: Option<&'a str>,
        env: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecOutput, String>> + Send + 'a>>;
    /// Runs one argv like `exec`, forwarding each output chunk to
    /// the sink as it arrives so attached clients watch long runs
    /// live. The default collects through `exec` and replays the
    /// collected text at the end — the honest fallback for a
    /// transport with no streaming seam; streaming transports
    /// override it.
    /// Connects a running container to a named network.
    /// Already-attached is success (idempotent).
    fn connect_network<'a>(
        &'a self,
        _name: &'a str,
        _network: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    /// Disconnects a running container from a named network.
    /// Not-attached is success (idempotent).
    fn disconnect_network<'a>(
        &'a self,
        _name: &'a str,
        _network: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    /// Creates the named internal network when absent (no egress:
    /// only containers attached to it can reach each other; the
    /// proxy container bridges out).
    fn ensure_network<'a>(
        &'a self,
        _name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    /// Removes a named network (account removal). A missing
    /// network is success.
    fn remove_network<'a>(
        &'a self,
        _name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    fn exec_stream<'a>(
        &'a self,
        name: &'a str,
        command: &'a [String],
        working_dir: Option<&'a str>,
        env: &'a [String],
        sink: Option<std::sync::Arc<dyn crate::tool_call::OutputSink>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecOutput, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let output = self.exec(name, command, working_dir, env).await?;
            if let Some(sink) = sink {
                if !output.stdout.is_empty() {
                    sink.on_output(&output.stdout);
                }
                if !output.stderr.is_empty() {
                    sink.on_output(&output.stderr);
                }
            }
            Ok(output)
        })
    }
}

/// What one exec answered: the three fields the shell tool reports.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i64,
}

/// A transport that always answers the fixed unavailable sentence: the
/// default until the docker implementation lands (Task 3), so a valid
/// request never half-runs.
pub struct UnavailableTransport;

impl SandboxTransport for UnavailableTransport {
    fn create<'a>(
        &'a self,
        _request: &'a CreateRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    fn start<'a>(
        &'a self,
        _name: &'a str,
        _env: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    fn stop<'a>(
        &'a self,
        _name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    fn inspect<'a>(
        &'a self,
        _name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
    {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    fn remove<'a>(
        &'a self,
        _name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
    fn exec<'a>(
        &'a self,
        _name: &'a str,
        _command: &'a [String],
        _working_dir: Option<&'a str>,
        _env: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecOutput, String>> + Send + 'a>>
    {
        Box::pin(std::future::ready(Err(UNAVAILABLE_TEXT.to_owned())))
    }
}

/// The fixed copy every unavailable answer carries.
const UNAVAILABLE_TEXT: &str = "The container execution backend is not available on this host yet.";

/// The container name a lifecycle op may name: exactly the shape
/// `container_name` produces, so an op can never address a foreign
/// container.
pub fn validate_container_name(name: &str) -> Result<(), String> {
    if account_from_name(name).is_none() {
        return refuse("name is not a sandbox container");
    }
    Ok(())
}

/// The fail-closed validation the control plane runs before any docker
/// call. Every refusal starts with the fixed prefix.
pub fn validate_create(request: &CreateRequest, state_dir: &Path) -> Result<(), String> {
    if request.privileged {
        return refuse("privileged mode is never granted");
    }
    // Duplicate keys refuse before anything reads them: the Docker
    // labels map keeps the last occurrence while a first-match read
    // here would validate against a different value, silently
    // misattributing the container's ownership.
    let mut seen_keys = std::collections::HashSet::new();
    for (key, _) in &request.labels {
        if !seen_keys.insert(key.as_str()) {
            return refuse("duplicate labels are refused");
        }
    }
    // The account label is alphabet-checked BEFORE it shapes any
    // name comparison: `container_name` asserts its input, and a
    // refusal must never become a panic through this door.
    let account = request
        .labels
        .iter()
        .find(|(key, _)| key == "openbutler.account")
        .map(|(_, value)| value.as_str())
        .unwrap_or_default();
    if !is_account_id(account) {
        return refuse("the account label is outside the sandbox alphabet");
    }
    let expected_name = if request.proxy {
        proxy_name(account)
    } else {
        container_name(account)
    };
    if request.name != expected_name {
        return refuse("name does not match the account label");
    }
    match (request.proxy, request.image.as_deref()) {
        (true, Some(PROXY_IMAGE)) => {}
        (true, _) => {
            return refuse("the proxy container runs only the pinned proxy image");
        }
        (false, None) => {}
        (false, Some(_)) => {
            return refuse("an agent container must not name an image");
        }
    }
    for (key, _) in &request.labels {
        if !key.starts_with("openbutler.") {
            return refuse("only openbutler.* labels are accepted");
        }
    }
    if request.mounts.is_empty() {
        return refuse("a container without its workspace is refused");
    }
    // The sandbox root is anchored to this install's sibling tree
    // (`<state>-sandbox`, the one authority `account_tree` derives),
    // never derived from the request's own first mount — a
    // self-derived prefix would bless any `<x>/<account>/root`.
    let sandbox_root = crate::sandbox::lifecycle::account_tree(state_dir);
    let (expected_target, expected_source) = if request.proxy {
        (
            PROXY_CONFIG_TARGET,
            sandbox_root.join(account).join("proxy").join("3proxy.cfg"),
        )
    } else {
        (WORKSPACE_TARGET, sandbox_root.join(account).join("root"))
    };
    if request.proxy && request.mounts.len() != 1 {
        return refuse("the proxy container mounts only its configuration");
    }
    for mount in &request.mounts {
        if mount.target != expected_target {
            return refuse("only the expected target may be mounted");
        }
        if request.proxy && !mount.readonly {
            return refuse("the proxy configuration mounts read-only");
        }
        // The state check reads the resolved path when it exists:
        // a symlink/junction component in the source must not
        // smuggle the mount into the state tree past the lexical
        // comparison (Docker resolves the real path). It runs
        // before the prefix check so its sentence stays the
        // refusal a state-bound source earns.
        let effective =
            std::fs::canonicalize(&mount.source).unwrap_or_else(|_| mount.source.clone());
        let effective_state =
            std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        if lexical_inside(&effective, &effective_state) || lexical_inside(&mount.source, state_dir)
        {
            return refuse("the state directory never mounts");
        }
        if !lexical_inside(&mount.source, &sandbox_root) {
            return refuse("a mount source lies outside the sandbox prefix");
        }
        if mount.source != expected_source {
            return refuse("a mount source is not this account's sandbox tree");
        }
    }
    match &request.network {
        CreateNetwork::Disabled => {
            if request.proxy {
                return refuse("the proxy container needs a network to proxy through");
            }
        }
        CreateNetwork::Bridge => {}
        CreateNetwork::Internal(network) => {
            if *network != internal_network_name(account) {
                return refuse("an internal network must be this account's own");
            }
        }
    }
    Ok(())
}
