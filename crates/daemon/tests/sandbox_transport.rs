//! The docker transport: the fixed unavailable sentence without an
//! engine, and (behind the opt-in flag) a real round trip against the
//! machine's docker - create, inspect, stop, remove.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::sandbox::{
    CreateNetwork, CreateRequest, DockerTransport, Mount, SandboxTransport, UNAVAILABLE,
    container_name, labels,
};

fn request(account: &str, root: &std::path::Path) -> CreateRequest {
    CreateRequest {
        name: container_name(account),
        labels: labels(account),
        mounts: vec![Mount {
            source: root.join(account).join("root"),
            target: "/home/openbutler".to_owned(),
            readonly: false,
        }],
        privileged: false,
        network: CreateNetwork::Disabled,
        image: None,
        proxy: false,
    }
}

/// A refused endpoint answers the fixed sentence, never a panic and
/// never a raw connection error: `DOCKER_HOST` points at a dead port
/// so the lazy client fails on its first call.
#[tokio::test]
async fn a_dead_endpoint_answers_the_fixed_sentence() {
    // The child leg: spawned with a dead DOCKER_HOST, the lazy client
    // must fail into the fixed sentence (env is process-wide, so the
    // mutation lives in a child - the same shape as the keys hatch).
    if std::env::var_os("OB_DEAD_ENDPOINT_CHILD").is_some() {
        let transport = DockerTransport::connect().expect("the client builds lazily");
        let root = std::path::PathBuf::from("/var/lib/openbutler-sandbox");
        let error = transport
            .create(&request("alice", &root))
            .await
            .expect_err("a dead endpoint refuses");
        assert_eq!(error, UNAVAILABLE, "the fixed sentence, verbatim");
        return;
    }

    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .arg("a_dead_endpoint_answers_the_fixed_sentence")
        .arg("--exact")
        .arg("--nocapture")
        // The dead endpoint per platform: tcp on Windows (the pipe
        // hosts fall through to the dead DOCKER_HOST pipe), a socket
        // path that does not exist on unix ( bollard's unix defaults
        // resolve DOCKER_HOST only when it names a unix socket).
        .env(
            "DOCKER_HOST",
            if cfg!(windows) {
                "tcp://127.0.0.1:1"
            } else {
                "unix:///nonexistent/openbutler-dead.sock"
            },
        )
        .env("OB_DEAD_ENDPOINT_CHILD", "1")
        .status()
        .expect("spawn the child");
    assert!(status.success(), "the child must prove the sentence");
}

/// The opt-in integration round trip: this machine runs Docker, the
/// flag says the caller means it, and the container is removed again.
#[tokio::test]
async fn the_real_round_trip_when_docker_is_asked_for() {
    if std::env::var_os("OPENBUTLER_DOCKER_IT").is_none() {
        eprintln!("skipped: set OPENBUTLER_DOCKER_IT=1 to run the docker round trip");
        return;
    }
    let transport = match DockerTransport::connect() {
        Ok(transport) => transport,
        Err(error) => {
            eprintln!("skipped: no docker endpoint: {error}");
            return;
        }
    };
    let account = "it-run";
    let root = std::env::temp_dir().join("openbutler-sandbox-it");
    std::fs::create_dir_all(root.join(account).join("root")).expect("sandbox tree");
    let create = request(account, &root);

    if let Err(error) = transport.create(&create).await {
        // The engine may be installed but stopped (Desktop not running):
        // the fixed sentence is the honest answer, so the round trip
        // records the skip instead of failing.
        assert_eq!(error, UNAVAILABLE, "a live engine must create");
        eprintln!("skipped: docker engine not running: {error}");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    // The account's box exists and runs from this moment (the owner's
    // cold-start rule): start it, then the round trip inspects it.
    transport.start(&create.name, &[]).await.expect("start");

    let info = transport.inspect(&create.name).await.expect("inspect");
    assert!(info.contains(&create.name), "inspect names the container");

    transport.stop(&create.name).await.expect("stop");
    // The trait has no remove op (the spec's op list); the test talks
    // to the engine directly for cleanup.
    remove_by_name(&create.name).await;
    let _ = std::fs::remove_dir_all(&root);
}

async fn remove_by_name(name: &str) {
    #[cfg(unix)]
    let docker = bollard::Docker::connect_with_unix_defaults().expect("engine");
    #[cfg(windows)]
    let docker = bollard::Docker::connect_with_named_pipe_defaults().expect("engine");
    let _ = docker
        .remove_container(
            name,
            Some(
                bollard::query_parameters::RemoveContainerOptionsBuilder::default()
                    .force(true)
                    .build(),
            ),
        )
        .await;
}
