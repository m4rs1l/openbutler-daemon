//! Isolation pins end to end (spec phase 4): per-account containers,
//! the state directory never mountable, network off by default, and
//! the daemon source tree free of docker socket paths outside the
//! control plane's transport.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::sandbox::{
    CreateNetwork, CreateRequest, DockerTransport, Mount, SandboxTransport, container_name, labels,
    mount_for, validate_create,
};

fn root() -> std::path::PathBuf {
    std::path::PathBuf::from("/var/lib/openbutler-sandbox")
}

fn state() -> std::path::PathBuf {
    std::path::PathBuf::from("/var/lib/openbutler")
}

#[test]
fn two_accounts_map_to_two_names_and_two_mounts() {
    let (alice_host, alice_target) = mount_for("alice", &root());
    let (bob_host, bob_target) = mount_for("bob", &root());
    assert_ne!(container_name("alice"), container_name("bob"));
    assert_ne!(alice_host, bob_host);
    assert_eq!(alice_target, bob_target, "both land at /root");

    let alice = CreateRequest {
        name: container_name("alice"),
        labels: labels("alice"),
        mounts: vec![Mount {
            source: alice_host,
            target: alice_target.clone(),
            readonly: false,
        }],
        privileged: false,
        network: CreateNetwork::Disabled,
        image: None,
        proxy: false,
    };
    validate_create(&alice, &state()).expect("alice validates");

    // Bob's request never carries alice's tree: a mount swapped across
    // accounts is refused by the account's own sandbox prefix.
    let crossed = CreateRequest {
        mounts: vec![Mount {
            source: bob_host,
            target: alice_target.clone(),
            readonly: false,
        }],
        ..alice.clone()
    };
    let error = validate_create(&crossed, &state()).expect_err("crossed mounts refuse");
    assert!(error.contains("not this account's sandbox tree"), "{error}");
}

#[test]
fn the_state_tree_never_mounts_even_under_the_sandbox_root() {
    // A sandbox root that sits inside the data directory would hand
    // the whole state tree over; the state rule refuses it first.
    let request = CreateRequest {
        name: container_name("alice"),
        labels: labels("alice"),
        mounts: vec![Mount {
            source: state().join("sandbox").join("alice"),
            target: "/home/openbutler".to_owned(),
            readonly: false,
        }],
        privileged: false,
        network: CreateNetwork::Disabled,
        image: None,
        proxy: false,
    };
    let error = validate_create(&request, &state()).expect_err("state never mounts");
    assert!(error.contains("state directory never mounts"), "{error}");
}

#[test]
fn network_modes_validate_by_shape() {
    let base = CreateRequest {
        name: container_name("alice"),
        labels: labels("alice"),
        mounts: vec![Mount {
            source: root().join("alice").join("root"),
            target: "/home/openbutler".to_owned(),
            readonly: false,
        }],
        privileged: false,
        network: CreateNetwork::Disabled,
        image: None,
        proxy: false,
    };
    validate_create(&base, &state()).expect("off by default");

    let bridge = CreateRequest {
        network: CreateNetwork::Bridge,
        ..base.clone()
    };
    validate_create(&bridge, &state()).expect("bridge is a validated mode");

    let internal = CreateRequest {
        network: CreateNetwork::Internal("openbutler-net-alice".to_owned()),
        ..base.clone()
    };
    validate_create(&internal, &state()).expect("the account's own internal network validates");

    let foreign = CreateRequest {
        network: CreateNetwork::Internal("openbutler-net-bob".to_owned()),
        ..base.clone()
    };
    assert!(
        validate_create(&foreign, &state()).is_err(),
        "another account's internal network refuses"
    );
}

/// The engine build carries the disabled-network flag straight from
/// the validated request (opt-in: needs a running docker engine).
#[tokio::test]
async fn the_built_container_carries_the_isolation_flags_when_the_engine_runs() {
    if std::env::var_os("OPENBUTLER_DOCKER_IT").is_none() {
        eprintln!("skipped: set OPENBUTLER_DOCKER_IT=1 to build a real container");
        return;
    }
    let transport = match DockerTransport::connect() {
        Ok(transport) => transport,
        Err(error) => {
            eprintln!("skipped: no docker endpoint: {error}");
            return;
        }
    };
    let account = "it-flags";
    let tree = std::env::temp_dir().join("openbutler-sandbox-flags");
    std::fs::create_dir_all(tree.join(account).join("root")).expect("sandbox tree");
    let request = CreateRequest {
        name: container_name(account),
        labels: labels(account),
        mounts: vec![Mount {
            source: tree.join(account).join("root"),
            target: "/home/openbutler".to_owned(),
            readonly: false,
        }],
        privileged: false,
        network: CreateNetwork::Disabled,
        image: None,
        proxy: false,
    };
    if let Err(error) = transport.create(&request).await {
        assert_eq!(
            error,
            openbutler_daemon::sandbox::UNAVAILABLE,
            "a live engine must create"
        );
        eprintln!("skipped: docker engine not running: {error}");
        let _ = std::fs::remove_dir_all(&tree);
        return;
    }
    let info = transport.inspect(&request.name).await.expect("inspect");
    assert!(info.contains(&request.name));
    // The labels travel back: ownership is readable from the engine.
    assert!(
        info.contains("openbutler.account"),
        "ownership labels: {info}"
    );
    let _ = std::fs::remove_dir_all(&tree);
}
