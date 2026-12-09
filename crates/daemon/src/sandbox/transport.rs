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
pub struct DockerTransport {
    #[cfg(unix)]
    docker: bollard::Docker,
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
        // itself reports the outage in the fixed words.
        let handle = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("the docker negotiation runtime: {error}"))?;
            runtime.block_on(async move { Ok(transport.negotiate().await) })
        });
        handle.join().map_err(|panic| {
            let text = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
                .unwrap_or_else(|| "unknown panic".to_owned());
            format!("the docker negotiation thread panicked: {text}")
        })?
    }

    /// The body of [`Self::connect`] before the version exchange.
    fn connect_raw() -> Result<Self, String> {
        #[cfg(unix)]
        {
            bollard::Docker::connect_with_unix_defaults()
                .map(|docker| Self { docker })
                .map_err(|error| {
                    let text = error.to_string();
                    if text.contains("No such file") || text.contains("cannot find") {
                        UNAVAILABLE_TEXT.to_owned()
                    } else {
                        format!("Sandbox transport refused: {text}")
                    }
                })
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
        Self {
            docker: self
                .docker
                .clone()
                .negotiate_version()
                .await
                .unwrap_or(self.docker),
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
        call(&self.docker).await.map_err(unavailable)
    }
}

impl SandboxTransport for DockerTransport {
    fn create<'a>(
        &'a self,
        request: &'a CreateRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let host_config = bollard::models::HostConfig {
                binds: Some(Self::binds(request)),
                privileged: Some(false),
                ..Default::default()
            };

            let config = bollard::models::ContainerCreateBody {
                image: Some(Self::IMAGE.to_owned()),
                // The box exists to be exec'd into: PID1 must simply
                // stay (the image's own shell would exit at once with
                // no terminal, and the container with it).
                cmd: Some(vec!["sleep".to_owned(), "infinity".to_owned()]),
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
            };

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
            .await
            .map(|_| ())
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
            let config = bollard::models::ExecConfig {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                cmd: Some(command.to_vec()),
                working_dir: working_dir.map(str::to_owned),
                ..Default::default()
            };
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
