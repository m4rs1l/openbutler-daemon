//! The sandbox spec: container naming, labels, mounts and the fail-closed
//! create validation the control plane runs before anything reaches the
//! Docker socket (spec: "Docker isolation rules" and "Docker socket").
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::sandbox::{
    CreateRequest, Mount, NetworkPolicy, container_name, labels, mount_for, validate_create,
};

fn sandbox_root() -> std::path::PathBuf {
    // The sandbox root lives outside the state directory: a sandbox
    // rooted inside the state tree is a mis-installation and validate
    // refuses every mount from it.
    std::path::PathBuf::from("/var/lib/openbutler-sandbox")
}

fn state_dir() -> std::path::PathBuf {
    std::path::PathBuf::from("/var/lib/openbutler")
}

fn valid_request() -> CreateRequest {
    CreateRequest {
        name: container_name("alice"),
        labels: labels("alice"),
        mounts: vec![Mount {
            source: sandbox_root().join("alice").join("root"),
            target: "/home/openbutler".to_owned(),
            readonly: false,
        }],
        privileged: false,
        network: NetworkPolicy::Disabled,
    }
}

#[test]
fn container_names_are_deterministic_and_prefixed() {
    assert_eq!(container_name("alice"), "openbutler-sandbox-alice");
    assert_eq!(container_name("alice"), container_name("alice"));
    assert!(container_name("alice").starts_with("openbutler-sandbox-"));
}

#[test]
fn an_account_id_outside_the_token_alphabet_is_refused() {
    for bad in [
        "",
        "has space",
        "../escape",
        "a/b",
        "a\\b",
        "a..b",
        &"x".repeat(65),
        "semi;colon",
        "$(subshell)",
    ] {
        let result = std::panic::catch_unwind(|| container_name(bad));
        match result {
            Err(_) => {} // a panic is a refusal too, but the sentence is pinned below
            Ok(name) => panic!("`{bad}` must not become a container name, got {name}"),
        }
    }
}

#[test]
fn labels_carry_the_ownership_marker() {
    let pairs = labels("alice");
    assert!(
        pairs
            .iter()
            .any(|(key, value)| key == "openbutler.account" && value == "alice"),
        "the account label pins ownership: {pairs:?}"
    );
    assert!(
        pairs.iter().all(|(key, _)| key.starts_with("openbutler.")),
        "only openbutler labels: {pairs:?}"
    );
}

#[test]
fn the_mount_maps_the_account_sandbox_tree() {
    let (host, container) = mount_for("alice", &sandbox_root());
    assert_eq!(host, sandbox_root().join("alice").join("root"));
    assert_eq!(container, "/home/openbutler");
    // Two accounts never share a host path.
    let (other, _) = mount_for("bob", &sandbox_root());
    assert_ne!(host, other);
}

#[test]
fn a_valid_create_request_is_accepted() {
    assert_eq!(validate_create(&valid_request(), &state_dir()), Ok(()));
}

#[test]
fn privileged_is_always_refused() {
    let mut request = valid_request();
    request.privileged = true;
    assert!(validate_create(&request, &state_dir()).is_err());
}

#[test]
fn a_mount_outside_the_sandbox_prefix_is_refused() {
    let mut request = valid_request();
    request.mounts[0].source = std::path::PathBuf::from("/etc");
    assert!(validate_create(&request, &state_dir()).is_err());
}

#[test]
fn a_traversal_in_the_mount_source_is_refused() {
    let mut request = valid_request();
    request.mounts[0].source = sandbox_root().join("alice").join("..").join("..");
    assert!(validate_create(&request, &state_dir()).is_err());
}

#[test]
fn the_state_directory_never_mounts() {
    let mut request = valid_request();
    // Even a sandbox root that sits inside the data directory must not
    // hand the state tree to a container.
    request.mounts[0].source = state_dir().join("sandbox").join("alice");
    let sandbox_root = state_dir().join("sandbox");
    assert!(
        validate_create(&request, &state_dir()).is_err(),
        "state mounts refuse"
    );
    // And with the normal sandbox root the same source is refused as
    // outside the prefix, never accepted by accident.
    let mut outside = valid_request();
    outside.mounts[0].source = state_dir().join("sessions");
    let _ = sandbox_root;
    assert!(validate_create(&outside, &state_dir()).is_err());
}

#[test]
fn network_is_off_unless_an_allowlist_is_configured() {
    let mut request = valid_request();
    assert_eq!(validate_create(&request, &state_dir()), Ok(()));
    // Regression (security hunt): an allowlist policy was validated
    // but never enforced — the container got unrestricted network
    // while the spec claimed a domain restriction. Until egress
    // enforcement exists, allowlist creates refuse fail-closed.
    request.network = NetworkPolicy::Allowlist(vec!["example.com".to_owned()]);
    let error = validate_create(&request, &state_dir()).unwrap_err();
    assert!(
        error.contains("allowlist"),
        "the refusal names the unenforceable policy: {error}"
    );
    request.network = NetworkPolicy::Allowlist(Vec::new());
    assert!(
        validate_create(&request, &state_dir()).is_err(),
        "an enabled network needs at least one domain"
    );
}

#[test]
fn an_unknown_field_is_refused_by_the_shape_itself() {
    // The request type carries `deny_unknown_fields`: a payload with an
    // extra key never decodes, so it can never reach validation.
    let json = serde_json::json!({
        "name": "openbutler-sandbox-alice",
        "labels": [["openbutler.account", "alice"]],
        "mounts": [{"source": "/var/lib/openbutler/sandbox/alice", "target": "/workspace", "readonly": false}],
        "privileged": false,
        "network": {"Disabled": null},
        "hostConfig": {"Binds": ["/:/host"]}
    });
    let decoded: Result<CreateRequest, _> = serde_json::from_value(json);
    assert!(
        decoded.is_err(),
        "hostConfig never decodes into the request"
    );
}

#[test]
fn refusals_carry_a_fixed_sentence() {
    let mut request = valid_request();
    request.privileged = true;
    let error = validate_create(&request, &state_dir()).unwrap_err();
    assert!(
        error.contains("privileged"),
        "the refusal names what was refused: {error}"
    );
    assert!(
        error.starts_with("Sandbox create refused"),
        "one fixed prefix for every refusal: {error}"
    );
}

/// Regression (security hunt): a malformed account label must be a
/// refusal, never a panic — the name check used to evaluate
/// `container_name(account)` (which asserts the alphabet) before
/// the alphabet guard ran, unwinding through the supervisor door
/// past its audit wrapper.
#[test]
fn a_malformed_account_label_is_refused_not_panicked() {
    let mut request = valid_request();
    request.labels = vec![("openbutler.account".to_owned(), "a/b".to_owned())];
    let error = validate_create(&request, &state_dir()).unwrap_err();
    assert!(
        error.contains("alphabet"),
        "the refusal names the alphabet guard: {error}"
    );
}

/// Regression (security hunt): duplicate labels are refused —
/// validation reads the first `openbutler.account` while the
/// Docker labels map keeps the last, so a duplicated key
/// silently misattributes the container's ownership.
#[test]
fn duplicate_labels_are_refused() {
    let mut request = valid_request();
    request
        .labels
        .push(("openbutler.account".to_owned(), "bob".to_owned()));
    let error = validate_create(&request, &state_dir()).unwrap_err();
    assert!(
        error.contains("duplicate"),
        "the refusal names the duplication: {error}"
    );
}

/// Regression (security hunt): the sandbox root is anchored to
/// the state directory's sibling tree (`<state>-sandbox`), not
/// derived from the request's own first mount — a self-derived
/// root let any `<x>/<account>/root` outside the state tree
/// validate as "the sandbox prefix".
#[test]
fn a_mount_outside_the_state_sibling_tree_is_refused() {
    let mut request = valid_request();
    request.mounts[0].source = std::path::PathBuf::from("/srv/anything/alice/root");
    let error = validate_create(&request, &state_dir()).unwrap_err();
    assert!(
        error.contains("sandbox"),
        "the refusal names the anchored tree: {error}"
    );
}
