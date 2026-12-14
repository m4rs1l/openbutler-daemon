//! The inherent connection logic: endpoint walk and negotiation.

use super::super::{CreateNetwork, CreateRequest, UNAVAILABLE_TEXT};
use super::DockerTransport;

/// A refused connection (endpoint missing, access denied, dead port)
/// is the honest unavailable sentence; anything else keeps its text.
pub(super) fn unavailable(error: bollard::errors::Error) -> String {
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

    /// The image every account's container runs: the official Node
    /// slim image pinned by digest (MCP stdio servers run npx/node
    /// inside the box; the digest freezes the exact image until a
    /// deliberate bump). Pulled on the first create (a fresh install
    /// has no images) and cached by the engine afterwards.
    pub(super) const IMAGE: &str = "node:24-bookworm-slim@sha256:115c0283a4266dd3efe6c0cd3841738842d8fd66fb8b4fd2eebbaee2ff7d27b8";

    /// Whether an existing container's image drifted from the wanted
    /// one: both ids known and different means recreate (the account
    /// mount survives; only the running processes end). Unknown on
    /// either side keeps the reuse path — a failed inspect must not
    /// churn a working box.
    pub(super) fn image_drift(existing: Option<&str>, desired: Option<&str>) -> bool {
        matches!((existing, desired), (Some(have), Some(want)) if have != want)
    }

    /// The account's identity inside its own computer: the user every
    /// agent command runs as, and the hostname the agent reports
    /// (`openbutler@sandbox` is user@hostname).
    const AGENT_USER: &str = "openbutler";
    const SANDBOX_HOSTNAME: &str = "sandbox";

    /// The one-time identity setup the first start runs as root: the
    /// `openbutler` user (idempotent) and the ownership of the mounted
    /// home. Script-shaped so one exec carries both steps.
    /// Runs at every agent-box start as root: creates the agent
    /// user, then installs the basic toolset the image does not
    /// carry (python3 + pip, git, curl) when a network route
    /// answers — restricted and open modes install, off mode
    /// skips honestly and says so in the persistent log. uv is a
    /// single binary installed into the account home, so it
    /// survives container recreations; apt packages do not and
    /// are reinstalled on the next start that lacks them. The
    /// script never fails the start: every step is guarded and
    /// the final word is `true`.
    pub(super) fn setup_script() -> String {
        format!(
            "id {user} >/dev/null 2>&1 || useradd -m {user}; \
             chown {user}:{user} {target} 2>/dev/null || true; \
             LOG={target}/.openbutler-tools.log; \
             if ! command -v git >/dev/null 2>&1 || ! command -v python3 >/dev/null 2>&1; then \
               if node -e \"fetch('https://deb.debian.org/',{{signal:AbortSignal.timeout(5000)}}).then(()=>process.exit(0),()=>process.exit(1))\"; then \
                 apt-get update -qq >>\"${{LOG}}\" 2>&1 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends python3 python3-pip git curl ca-certificates >>\"${{LOG}}\" 2>&1 || echo 'apt tool install failed' >>\"${{LOG}}\"; \
               else \
                 echo 'tool install skipped: no network route' >>\"${{LOG}}\"; \
               fi; \
             fi; \
             if [ ! -x {target}/.local/bin/uv ]; then \
               curl -fsSL https://astral.sh/uv/install.sh | UV_INSTALL_DIR={target}/.local/bin sh >>\"${{LOG}}\" 2>&1 || echo 'uv install failed' >>\"${{LOG}}\"; \
               chown {user}:{user} {target}/.local/bin/uv 2>/dev/null || true; \
             fi; \
             true",
            user = Self::AGENT_USER,
            target = super::super::WORKSPACE_TARGET,
        )
    }

    /// The container body every account's box is built from: the
    /// account's image, a PID1 that simply stays, and the identity the
    /// agent reports.
    pub(super) fn container_body(request: &CreateRequest) -> bollard::models::ContainerCreateBody {
        let host_config = bollard::models::HostConfig {
            binds: Some(Self::binds(request)),
            privileged: Some(false),
            ..Default::default()
        };
        let (network_disabled, networking_config) = match &request.network {
            CreateNetwork::Disabled => (Some(true), None),
            CreateNetwork::Bridge => (Some(false), None),
            CreateNetwork::Internal(name) => (
                Some(false),
                Some(bollard::models::NetworkingConfig {
                    endpoints_config: Some(
                        [(name.clone(), bollard::models::EndpointSettings::default())]
                            .into_iter()
                            .collect(),
                    ),
                }),
            ),
        };
        bollard::models::ContainerCreateBody {
            image: Some(
                request
                    .image
                    .clone()
                    .unwrap_or_else(|| Self::IMAGE.to_owned()),
            ),
            // The box exists to be exec'd into: PID1 must simply
            // stay (the image's own shell would exit at once with
            // no terminal, and the container with it). The proxy
            // container instead runs its image's own entrypoint.
            cmd: if request.proxy {
                None
            } else {
                Some(vec!["sleep".to_owned(), "infinity".to_owned()])
            },
            hostname: Some(Self::SANDBOX_HOSTNAME.to_owned()),
            labels: Some(
                request
                    .labels
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
            network_disabled,
            networking_config,
            host_config: Some(host_config),
            tty: Some(false),
            ..Default::default()
        }
    }

    /// The exec body every agent command runs under: attached streams,
    /// the requested working directory, and the account's user - never
    /// root inside the agent's own computer.
    pub(super) fn exec_body(
        command: &[String],
        working_dir: Option<&str>,
        env: &[String],
    ) -> bollard::models::ExecConfig {
        bollard::models::ExecConfig {
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            cmd: Some(command.to_vec()),
            env: if env.is_empty() {
                None
            } else {
                Some(env.to_vec())
            },
            working_dir: working_dir.map(str::to_owned),
            user: Some(Self::AGENT_USER.to_owned()),
            ..Default::default()
        }
    }

    /// Asks the engine for [`Self::IMAGE`] and waits out the pull.
    pub(super) async fn pull_image(
        docker: &bollard::Docker,
        image: &str,
    ) -> Result<(), bollard::errors::Error> {
        let options = bollard::query_parameters::CreateImageOptionsBuilder::new()
            .from_image(image)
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
    pub(super) async fn first_answer<'a, F, Fut, T>(&'a self, mut call: F) -> Result<T, String>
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
    pub(super) async fn first_answer<'a, F, Fut, T>(&'a self, mut call: F) -> Result<T, String>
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

#[cfg(test)]
mod tests {
    use super::DockerTransport;

    #[test]
    fn image_drift_only_when_both_ids_are_known_and_different() {
        assert!(DockerTransport::image_drift(
            Some("sha256:old"),
            Some("sha256:new")
        ));
        assert!(!DockerTransport::image_drift(
            Some("sha256:same"),
            Some("sha256:same")
        ));
        assert!(!DockerTransport::image_drift(None, Some("sha256:new")));
        assert!(!DockerTransport::image_drift(Some("sha256:old"), None));
        assert!(!DockerTransport::image_drift(None, None));
    }
}
