//! The docker transport: the control plane's only door to the socket.
//!
//! Every request that reaches here has already passed
//! [`super::validate_create`] (or the container-name check) in the
//! action handler; this module translates an accepted request into the
//! docker API call and maps a missing engine onto the fixed
//! unavailable sentence, never a panic.

pub mod docker;
pub mod fallback;

use super::UNAVAILABLE_TEXT;

/// The transport over the platform's docker endpoint: the unix socket
/// on Linux/macOS; on Windows the engine's own pipe and Docker
/// Desktop's pipe (the active context differs per install), with
/// `DOCKER_HOST` overriding both. The client is lazy, so each call
/// walks the endpoints until one answers.
#[derive(Clone)]
pub struct DockerTransport {
    #[cfg(unix)]
    docker: Option<bollard::Docker>,
    /// The refusal a missing engine already knows (unix, docker-less
    /// hosts): construction stays lazy, so the fixed sentence is
    /// carried here and surfaced on first use instead of at connect.
    #[cfg(unix)]
    deferred: Option<String>,
    #[cfg(windows)]
    candidates: Vec<bollard::Docker>,
}

/// The sentence a host without docker (or without access to its
/// endpoint) answers with — the same fixed copy the seam ships.
pub const UNAVAILABLE: &str = UNAVAILABLE_TEXT;

#[cfg(test)]
mod identity_tests {
    // Test fixtures speak with expect, the convention this crate carries.
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::sandbox::{CreateNetwork, CreateRequest, Mount, container_name, labels};

    fn request() -> CreateRequest {
        CreateRequest {
            name: container_name("alice"),
            labels: labels("alice"),
            mounts: vec![Mount {
                source: std::path::PathBuf::from("/var/lib/openbutler-sandbox/alice/root"),
                target: crate::sandbox::WORKSPACE_TARGET.to_owned(),
                readonly: false,
            }],
            privileged: false,
            network: CreateNetwork::Disabled,
            image: None,
            proxy: false,
        }
    }

    /// The agent's identity is built into the box: hostname `sandbox`
    /// (the agent reports `openbutler@sandbox`), PID1 that stays, no
    /// network, the account's tree mounted at the user's home.
    #[test]
    fn the_container_body_carries_the_sandbox_identity() {
        let body = DockerTransport::container_body(&request());
        assert_eq!(body.hostname.as_deref(), Some("sandbox"));
        assert_eq!(
            body.cmd,
            Some(vec!["sleep".to_owned(), "infinity".to_owned()]),
            "PID1 stays"
        );
        assert_eq!(body.network_disabled, Some(true));
        let binds = body.host_config.expect("host config").binds.expect("binds");
        assert_eq!(binds.len(), 1);
        assert!(binds[0].ends_with(":/home/openbutler"), "{binds:?}");
    }

    /// Every agent command runs as the account's user, never root.
    #[test]
    fn every_agent_exec_runs_as_the_openbutler_user() {
        let config = DockerTransport::exec_body(
            &["echo".to_owned(), "hi".to_owned()],
            Some("/home/openbutler"),
            &[],
        );
        assert_eq!(config.user.as_deref(), Some("openbutler"));
        assert_eq!(config.working_dir.as_deref(), Some("/home/openbutler"));
    }

    /// The one-time setup creates the user and hands it the mounted
    /// home; both steps idempotent so every start can run it.
    #[test]
    fn the_setup_script_is_idempotent_and_targets_the_home() {
        let script = DockerTransport::setup_script();
        assert!(script.contains("useradd -m openbutler"), "{script}");
        assert!(
            script.contains("chown openbutler:openbutler /home/openbutler"),
            "{script}"
        );
        assert!(
            script.contains("apt-get install"),
            "basic tools install at sandbox start: {script}"
        );
        assert!(
            script.contains("astral.sh/uv/install.sh"),
            "uv installs into the persistent home: {script}"
        );
        assert!(script.contains(".openbutler-tools.log"), "{script}");
        assert!(
            script.ends_with("true"),
            "setup never fails the start: {script}"
        );
    }
}
