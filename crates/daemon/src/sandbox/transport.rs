//! The docker transport: the control plane's only door to the socket.
//!
//! Every request that reaches here has already passed
//! [`super::validate_create`] (or the container-name check) in the
//! action handler; this module translates an accepted request into the
//! docker API call and maps a missing engine onto the fixed
//! unavailable sentence, never a panic.

use super::{CreateRequest, ExecOutput, SandboxTransport, UNAVAILABLE_TEXT};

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

/// A refused connection (endpoint missing, access denied, dead port)
/// is the honest unavailable sentence; anything else keeps its text.
fn unavailable(error: bollard::errors::Error) -> String {
    let text = error.to_string();
    if text.contains("No such file")
        || text.contains("not found")
        || text.contains("Cannot connect")
        || text.contains("Access is denied")
        || text.contains("The system cannot find the file")
        || text.contains("client error (Connect)")
        || text.contains("Connection refused")
    {
        UNAVAILABLE_TEXT.to_owned()
    } else {
        format!("Sandbox transport refused: {text}")
    }
}

#[cfg(windows)]
fn is_unavailable(message: &str) -> bool {
    message == UNAVAILABLE_TEXT
}

#[cfg(windows)]
fn pipe_hosts() -> Vec<String> {
    if let Some(host) = std::env::var("DOCKER_HOST")
        .ok()
        .filter(|value| !value.is_empty())
    {
        return vec![host];
    }
    vec![
        "npipe:////./pipe/docker_engine".to_owned(),
        "npipe:////./pipe/dockerDesktopLinuxEngine".to_owned(),
    ]
}

impl DockerTransport {
    /// Connects to the platform's docker endpoint(s). The client is
    /// lazy: the socket is dialled on the first call, so a missing
    /// engine surfaces there and maps to [`UNAVAILABLE`]. Before it
    /// returns, the engine's own API version is learned - the docker
    /// CLI's negotiation - because bollard's default tracks the newest
    /// release and outruns older engines ("client version1.57 is too
    /// new" against a1.56 engine).
    pub fn connect() -> Result<Self, String> {
        let transport = Self::connect_raw()?;
        // The exchange is async I/O and connect is called from inside
        // the runtime, so it runs on its own thread with its own
        // runtime - the same rule as the plane op. An engine that
        // cannot answer /version keeps the client as built: the op
        // itself reports the outage in the fixed words. A panicked
        // negotiation (a dead unix socket can panic inside the
        // connector) degrades the same way - the unnegotiated client
        // answers unavailable on first use, never here.
        let fallback = transport.clone();
        let handle = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("the docker negotiation runtime: {error}"))?;
            runtime.block_on(async move { Ok(transport.negotiate().await) })
        });
        match handle.join() {
            Ok(Ok(transport)) => Ok(transport),
            Ok(Err(error)) => Err(error),
            Err(_panic) => Ok(fallback),
        }
    }

    /// The body of [`Self::connect`] before the version exchange.
    fn connect_raw() -> Result<Self, String> {
        #[cfg(unix)]
        {
            // Lazy like the Windows pipe constructor: bollard's unix
            // constructors stat the socket eagerly, so a host without
            // docker (CI runners, docker-less installs) would fail at
            // resolve time - but the shape gate already decided, and
            // "no engine" must surface on first use as the fixed
            // sentence. Defer it: no client is built until an engine
            // answers at call time.
            match bollard::Docker::connect_with_unix_defaults() {
                Ok(docker) => Ok(Self {
                    docker: Some(docker),
                    deferred: None,
                }),
                Err(error) => {
                    let text = error.to_string();
                    if text.contains("No such file")
                        || text.contains("cannot find")
                        || text.contains("not found")
                    {
                        Ok(Self {
                            docker: None,
                            deferred: Some(UNAVAILABLE_TEXT.to_owned()),
                        })
                    } else {
                        Err(format!("Sandbox transport refused: {text}"))
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            let mut candidates = Vec::new();
            let mut last = None;
            for host in pipe_hosts() {
                match bollard::Docker::connect_with_named_pipe(
                    host.as_str(),
                    // The engine's own default request timeout (bollard
                    // keeps its constant private).
                    120,
                    bollard::API_DEFAULT_VERSION,
                ) {
                    Ok(docker) => candidates.push(docker),
                    Err(error) => last = Some(error),
                }
            }
            if candidates.is_empty() {
                return Err(match last {
                    Some(error) => {
                        let text = error.to_string();
                        if text.contains("cannot find") || text.contains("No such file") {
                            UNAVAILABLE_TEXT.to_owned()
                        } else {
                            format!("Sandbox transport refused: {text}")
                        }
                    }
                    None => UNAVAILABLE_TEXT.to_owned(),
                });
            }
            Ok(Self { candidates })
        }
    }

    /// Asks every endpoint which API version it speaks and keeps the
    /// answer; a dead endpoint keeps the client as built.
    #[cfg(windows)]
    async fn negotiate(self) -> Self {
        let mut negotiated = Vec::with_capacity(self.candidates.len());
        for docker in self.candidates {
            negotiated.push(docker.clone().negotiate_version().await.unwrap_or(docker));
        }
        Self {
            candidates: negotiated,
        }
    }

    /// The single-endpoint form of [`Self::negotiate`] (unix).
    #[cfg(unix)]
    async fn negotiate(self) -> Self {
        match self.docker {
            Some(docker) => Self {
                docker: Some(docker.clone().negotiate_version().await.unwrap_or(docker)),
                deferred: self.deferred,
            },
            None => self,
        }
    }

    fn binds(request: &CreateRequest) -> Vec<String> {
        request
            .mounts
            .iter()
            .map(|mount| {
                let flag = if mount.readonly { ":ro" } else { "" };
                format!("{}:{}{}", mount.source.display(), mount.target, flag)
            })
            .collect()
    }

    /// The image every account's container runs: pulled on the first
    /// create (a fresh install has no images) and cached by the
    /// engine afterwards.
    const IMAGE: &str = "debian:stable-slim";

    /// The account's identity inside its own computer: the user every
    /// agent command runs as, and the hostname the agent reports
    /// (`openbutler@sandbox` is user@hostname).
    const AGENT_USER: &str = "openbutler";
    const SANDBOX_HOSTNAME: &str = "sandbox";

    /// The one-time identity setup the first start runs as root: the
    /// `openbutler` user (idempotent) and the ownership of the mounted
    /// home. Script-shaped so one exec carries both steps.
    fn setup_script() -> String {
        format!(
            "id {user} >/dev/null 2>&1 || useradd -m {user}; \
             chown {user}:{user} {target} 2>/dev/null || true",
            user = Self::AGENT_USER,
            target = super::WORKSPACE_TARGET,
        )
    }

    /// The container body every account's box is built from: the
    /// account's image, a PID1 that simply stays, and the identity the
    /// agent reports.
    fn container_body(request: &CreateRequest) -> bollard::models::ContainerCreateBody {
        let host_config = bollard::models::HostConfig {
            binds: Some(Self::binds(request)),
            privileged: Some(false),
            ..Default::default()
        };
        bollard::models::ContainerCreateBody {
            image: Some(Self::IMAGE.to_owned()),
            // The box exists to be exec'd into: PID1 must simply
            // stay (the image's own shell would exit at once with
            // no terminal, and the container with it).
            cmd: Some(vec!["sleep".to_owned(), "infinity".to_owned()]),
            hostname: Some(Self::SANDBOX_HOSTNAME.to_owned()),
            labels: Some(
                request
                    .labels
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
            network_disabled: Some(matches!(request.network, super::NetworkPolicy::Disabled)),
            host_config: Some(host_config),
            tty: Some(false),
            ..Default::default()
        }
    }

    /// The exec body every agent command runs under: attached streams,
    /// the requested working directory, and the account's user - never
    /// root inside the agent's own computer.
    fn exec_body(command: &[String], working_dir: Option<&str>) -> bollard::models::ExecConfig {
        bollard::models::ExecConfig {
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            cmd: Some(command.to_vec()),
            working_dir: working_dir.map(str::to_owned),
            user: Some(Self::AGENT_USER.to_owned()),
            ..Default::default()
        }
    }

    /// Asks the engine for [`Self::IMAGE`] and waits out the pull.
    async fn pull_image(docker: &bollard::Docker) -> Result<(), bollard::errors::Error> {
        let options = bollard::query_parameters::CreateImageOptionsBuilder::new()
            .from_image(Self::IMAGE)
            .build();
        let mut stream = docker.create_image(Some(options), None, None);
        while let Some(progress) = futures_util::StreamExt::next(&mut stream).await {
            progress?;
        }
        Ok(())
    }

    /// Runs one docker operation across the endpoints until one of
    /// them answers with something other than "unavailable". A real
    /// refusal (validation passed, engine said no) stops the walk.
    #[cfg(windows)]
    async fn first_answer<'a, F, Fut, T>(&'a self, mut call: F) -> Result<T, String>
    where
        F: FnMut(&'a bollard::Docker) -> Fut,
        Fut: std::future::Future<Output = Result<T, bollard::errors::Error>> + 'a,
    {
        let mut last = None;
        for docker in &self.candidates {
            match call(docker).await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let message = unavailable(error);
                    if !is_unavailable(&message) {
                        return Err(message);
                    }
                    last = Some(message);
                }
            }
        }
        Err(last.unwrap_or_else(|| UNAVAILABLE_TEXT.to_owned()))
    }

    /// The single-endpoint walk (unix): identity, kept so both
    /// platforms share one call shape in the trait impl.
    #[cfg(unix)]
    async fn first_answer<'a, F, Fut, T>(&'a self, mut call: F) -> Result<T, String>
    where
        F: FnMut(&'a bollard::Docker) -> Fut,
        Fut: std::future::Future<Output = Result<T, bollard::errors::Error>> + 'a,
    {
        match &self.docker {
            Some(docker) => call(docker).await.map_err(unavailable),
            None => Err(self
                .deferred
                .clone()
                .unwrap_or_else(|| UNAVAILABLE_TEXT.to_owned())),
        }
    }
}

impl SandboxTransport for DockerTransport {
    fn create<'a>(
        &'a self,
        request: &'a CreateRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let config = Self::container_body(request);

            let options = bollard::query_parameters::CreateContainerOptionsBuilder::new()
                .name(request.name.as_str())
                .build();

            self.first_answer(|docker| {
                let options = options.clone();
                let config = config.clone();
                async move {
                    // A fresh install has no images: the create carries
                    // its own pull (the engine caches it afterwards).
                    Self::pull_image(docker).await?;
                    match docker.create_container(Some(options), config).await {
                        Ok(_) => Ok(()),
                        // Idempotent create: the account's container
                        // already exists - the reuse path, not a
                        // failure (the plan's daemon-side decision).
                        Err(bollard::errors::Error::DockerResponseServerError {
                            status_code: 409,
                            ..
                        }) => Ok(()),
                        Err(error) => Err(error),
                    }
                }
            })
            .await
            .map(|_| ())
        })
    }

    fn start<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.first_answer(|docker| async move {
                docker
                    .start_container(
                        name,
                        None::<bollard::query_parameters::StartContainerOptions>,
                    )
                    .await
            })
            .await?;
            // The identity setup rides every start (idempotent): the
            // `openbutler` user must exist before the first agent exec,
            // and the mounted home must be theirs to write. It runs as
            // root - only the container's own setup may create a user.
            let body = bollard::models::ExecConfig {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                cmd: Some(vec!["sh".to_owned(), "-c".to_owned(), Self::setup_script()]),
                ..Default::default()
            };
            let created = self
                .first_answer(|docker| {
                    let body = body.clone();
                    async move { docker.create_exec(name, body).await }
                })
                .await?;
            let exec_id = created.id;
            let results = self
                .first_answer(|docker| {
                    let exec_id = exec_id.clone();
                    async move {
                        docker
                            .start_exec(&exec_id, None::<bollard::exec::StartExecOptions>)
                            .await
                    }
                })
                .await?;
            let mut stderr = String::new();
            if let bollard::exec::StartExecResults::Attached { mut output, .. } = results {
                use futures_util::StreamExt;
                while let Some(chunk) = output.next().await {
                    if let Ok(bollard::container::LogOutput::StdErr { message }) = chunk {
                        stderr.push_str(&String::from_utf8_lossy(&message));
                    }
                }
            }
            let inspected = self
                .first_answer(|docker| {
                    let exec_id = exec_id.clone();
                    async move { docker.inspect_exec(&exec_id).await }
                })
                .await?;
            match inspected.exit_code {
                Some(0) | None => Ok(()),
                Some(code) => Err(format!(
                    "The sandbox identity setup failed (exit {code}): {stderr}"
                )),
            }
        })
    }

    fn stop<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.first_answer(|docker| async move {
                docker
                    .stop_container(
                        name,
                        None::<bollard::query_parameters::StopContainerOptions>,
                    )
                    .await
            })
            .await
            .map(|_| ())
        })
    }

    fn inspect<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let value = self
                .first_answer(|docker| async move {
                    docker
                        .inspect_container(
                            name,
                            None::<bollard::query_parameters::InspectContainerOptions>,
                        )
                        .await
                })
                .await?;
            serde_json::to_string(&value)
                .map_err(|error| format!("Sandbox inspect refused: {error}"))
        })
    }

    fn remove<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let removed = self
                .first_answer(|docker| async move {
                    docker
                        .remove_container(
                            name,
                            Some(
                                bollard::query_parameters::RemoveContainerOptionsBuilder::default()
                                    .force(true)
                                    .build(),
                            ),
                        )
                        .await
                        .map(|_| ())
                })
                .await;
            match removed {
                Ok(()) => Ok(()),
                // A container that is already gone is the goal state:
                // removal is idempotent by contract.
                Err(error)
                    if error.contains("No such container") || error.contains("not found") =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })
    }

    fn exec<'a>(
        &'a self,
        name: &'a str,
        command: &'a [String],
        working_dir: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecOutput, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let config = Self::exec_body(command, working_dir);
            let created = self
                .first_answer(|docker| {
                    let config = config.clone();
                    async move { docker.create_exec(name, config).await }
                })
                .await?;
            let exec_id = created.id;

            let results = self
                .first_answer(|docker| {
                    let exec_id = exec_id.clone();
                    async move {
                        docker
                            .start_exec(&exec_id, None::<bollard::exec::StartExecOptions>)
                            .await
                    }
                })
                .await?;

            let mut stdout = String::new();
            let mut stderr = String::new();
            if let bollard::exec::StartExecResults::Attached { mut output, .. } = results {
                use futures_util::StreamExt;
                while let Some(chunk) = output.next().await {
                    let chunk = chunk.map_err(unavailable)?;
                    match chunk {
                        bollard::container::LogOutput::StdOut { message }
                        | bollard::container::LogOutput::Console { message } => {
                            stdout.push_str(&String::from_utf8_lossy(&message));
                        }
                        bollard::container::LogOutput::StdErr { message } => {
                            stderr.push_str(&String::from_utf8_lossy(&message));
                        }
                        _ => {}
                    }
                }
            }

            let inspected = self
                .first_answer(|docker| {
                    let exec_id = exec_id.clone();
                    async move { docker.inspect_exec(&exec_id).await }
                })
                .await?;
            let exit_code = inspected.exit_code.unwrap_or(-1);
            Ok(ExecOutput {
                stdout,
                stderr,
                exit_code,
            })
        })
    }
}

#[cfg(test)]
mod identity_tests {
    // Test fixtures speak with expect, the convention this crate carries.
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::sandbox::{CreateRequest, Mount, NetworkPolicy, container_name, labels};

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
            network: NetworkPolicy::Disabled,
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
    }
}
