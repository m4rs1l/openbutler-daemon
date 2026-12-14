//! The `SandboxTransport` trait implementation over docker calls.

use super::super::{CreateRequest, ExecOutput, SandboxTransport};
use super::DockerTransport;
use super::docker::unavailable;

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

            let image = config
                .image
                .clone()
                .unwrap_or_else(|| Self::IMAGE.to_owned());
            self.first_answer(|docker| {
                let options = options.clone();
                let config = config.clone();
                let image = image.clone();
                async move {
                    // A fresh install has no images: the create carries
                    // its own pull (the engine caches it afterwards).
                    Self::pull_image(docker, &image).await?;
                    // Image drift: a box built from an older image is
                    // recreated from this same request (the account
                    // mount survives; only its running processes end),
                    // instead of being reused forever. Unknown ids on
                    // either side keep the reuse path below.
                    let existing = docker
                        .inspect_container(
                            request.name.as_str(),
                            None::<bollard::query_parameters::InspectContainerOptions>,
                        )
                        .await
                        .ok();
                    if let Some(existing) = existing {
                        let desired = docker
                            .inspect_image(
                                &image,
                                None::<bollard::query_parameters::InspectImageOptions>,
                            )
                            .await
                            .ok()
                            .and_then(|image| image.id);
                        if Self::image_drift(existing.image.as_deref(), desired.as_deref()) {
                            docker
                                .remove_container(
                                    request.name.as_str(),
                                    Some(
                                        bollard::query_parameters::RemoveContainerOptionsBuilder::default()
                                            .force(true)
                                            .build(),
                                    ),
                                )
                                .await?;
                        } else {
                            return Ok(());
                        }
                    }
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
        env: &'a [String],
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
            // The proxy container runs its image's own entrypoint;
            // the agent identity setup belongs to agent boxes only.
            let inspected = self
                .first_answer(|docker| async move {
                    docker
                        .inspect_container(
                            name,
                            None::<bollard::query_parameters::InspectContainerOptions>,
                        )
                        .await
                })
                .await?;
            let is_proxy = inspected
                .config
                .and_then(|config| config.labels)
                .is_some_and(|labels| labels.contains_key("openbutler.proxy"));
            if is_proxy {
                return Ok(());
            }
            // The identity setup rides every start (idempotent): the
            // `openbutler` user must exist before the first agent exec,
            // and the mounted home must be theirs to write. It runs as
            // root - only the container's own setup may create a user.
            let body = bollard::models::ExecConfig {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                env: if env.is_empty() {
                    None
                } else {
                    Some(env.to_vec())
                },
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
        env: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecOutput, String>> + Send + 'a>>
    {
        self.exec_stream(name, command, working_dir, env, None)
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
            let config = Self::exec_body(command, working_dir, env);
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
                            let text = String::from_utf8_lossy(&message);
                            if let Some(sink) = &sink {
                                sink.on_output(&text);
                            }
                            stdout.push_str(&text);
                        }
                        bollard::container::LogOutput::StdErr { message } => {
                            let text = String::from_utf8_lossy(&message);
                            if let Some(sink) = &sink {
                                sink.on_output(&text);
                            }
                            stderr.push_str(&text);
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

    fn connect_network<'a>(
        &'a self,
        name: &'a str,
        network: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let connected = self
                .first_answer(|docker| async move {
                    docker
                        .connect_network(
                            network,
                            bollard::models::NetworkConnectRequest {
                                container: name.to_owned(),
                                endpoint_config: None,
                            },
                        )
                        .await
                })
                .await;
            match connected {
                // Already attached is the goal state.
                Ok(()) => Ok(()),
                Err(error)
                    if error.contains("already is connected")
                        || error.contains("already exists") =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })
    }

    fn disconnect_network<'a>(
        &'a self,
        name: &'a str,
        network: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let disconnected = self
                .first_answer(|docker| async move {
                    docker
                        .disconnect_network(
                            network,
                            bollard::models::NetworkDisconnectRequest {
                                container: name.to_owned(),
                                force: Some(true),
                            },
                        )
                        .await
                })
                .await;
            match disconnected {
                Ok(()) => Ok(()),
                // Not attached (or the network is gone) is the goal state.
                Err(error) if error.contains("not connected") || error.contains("not found") => {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })
    }

    fn ensure_network<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let existing = self
                .first_answer(|docker| async move {
                    docker
                        .inspect_network(
                            name,
                            None::<bollard::query_parameters::InspectNetworkOptions>,
                        )
                        .await
                })
                .await;
            if existing.is_ok() {
                return Ok(());
            }
            self.first_answer(|docker| async move {
                docker
                    .create_network(bollard::models::NetworkCreateRequest {
                        name: name.to_owned(),
                        driver: Some("bridge".to_owned()),
                        internal: Some(true),
                        ..Default::default()
                    })
                    .await
            })
            .await
            .map(|_| ())
            .or_else(|error| {
                // A concurrent ensure won the create race.
                if error.contains("already exists") {
                    Ok(())
                } else {
                    Err(error)
                }
            })
        })
    }

    fn remove_network<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let removed = self
                .first_answer(|docker| async move { docker.remove_network(name).await })
                .await;
            match removed {
                Ok(()) => Ok(()),
                Err(error) if error.contains("not found") => Ok(()),
                Err(error) => Err(error),
            }
        })
    }
}
