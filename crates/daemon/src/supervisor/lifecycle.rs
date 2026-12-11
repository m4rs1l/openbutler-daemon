//! The plane's actions, gated by the host's own capability key.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use super::host::{restart_host, stop_host};
use super::sandbox_ops::handle_sandbox;
use super::{ACTIONS, AGENT_PORT, LIFECYCLE_CAPABILITY};
use crate::dispatch::DispatchState;

/// The plane's actions, gated by the host's own capability key.
pub(super) async fn lifecycle(
    state: &mut DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
) -> Result<Value, String> {
    // The docker client is lazy: a host without an engine falls back
    // to the unavailable placeholder, and every answer stays the fixed
    // sentence instead of a half-run.
    match crate::sandbox::DockerTransport::connect() {
        Ok(transport) => lifecycle_with(state, data_dir, request, &transport).await,
        Err(_) => {
            lifecycle_with(
                state,
                data_dir,
                request,
                &crate::sandbox::UnavailableTransport,
            )
            .await
        }
    }
}

/// The action body with the sandbox transport injected: production
/// passes the unavailable placeholder until Task 3 ships docker, tests
/// pass a fake that records what reached it.
pub(super) async fn lifecycle_with(
    state: &mut DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
    transport: &dyn crate::sandbox::SandboxTransport,
) -> Result<Value, String> {
    if !ACTIONS.contains(&request.action.as_str()) {
        return Err(format!(
            "The control plane answers status, stop, daemon.disable and sandbox - not {}.",
            request.action
        ));
    }
    if !state.is_machine_identity() && !state.allows(LIFECYCLE_CAPABILITY) {
        crate::audit::note(
            data_dir,
            crate::audit::Evidence {
                event: "audit.refused",
                actor: state.actor(),
                user: state.user(),
                target: &request.action,
                result: "denied",
                code: "capability",
                source: "tcp",
            },
        );
        return Err("Permission denied.".to_owned());
    }
    match request.action.as_str() {
        "status" => {
            let pid = crate::start_lock::host_pid(data_dir).await;
            Ok(json!({
                "supervisorPid": std::process::id(),
                "daemonPid": pid,
                "running": pid.is_some(),
                "port": AGENT_PORT,
            }))
        }
        "stop" => {
            if request.payload.get("restart") == Some(&Value::Bool(true)) {
                restart_host(data_dir).await
            } else {
                stop_host(data_dir).await
            }
        }
        "daemon.disable" => {
            // The plane owns the machine change: remove the login entry,
            // answer, then take the supervision down with it - the removal
            // never lives in the host's dispatch.
            let program = std::env::current_exe().map_err(|error| error.to_string())?;
            match crate::autostart::uninstall(&program) {
                Ok(sentence) => {
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.autostart_changed",
                            actor: state.actor(),
                            user: state.user(),
                            target: "disable",
                            result: "ok",
                            code: "",
                            source: "tcp",
                        },
                    );
                    // The response travels first; the plane exits after it.
                    // The exit belongs to production: a unit test that
                    // reached this arm would otherwise kill its own runner.
                    #[cfg(not(test))]
                    tokio::spawn(async {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        std::process::exit(0);
                    });
                    Ok(json!({
                        "sentence": sentence,
                        "supervisorPid": std::process::id(),
                    }))
                }
                Err(error) => {
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.autostart_changed",
                            actor: state.actor(),
                            user: state.user(),
                            target: "disable",
                            result: "failed",
                            code: &error,
                            source: "tcp",
                        },
                    );
                    Err(error)
                }
            }
        }
        "sandbox" => handle_sandbox(state, data_dir, request, transport).await,
        _ => unreachable!("the action set is closed"),
    }
}
