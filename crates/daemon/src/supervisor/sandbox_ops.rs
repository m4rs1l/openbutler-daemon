//! The container lifecycle op on the control plane.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use crate::dispatch::DispatchState;

/// The container lifecycle op: decode, validate by the pure spec, then
/// hand the validated request to the transport. Nothing reaches the
/// transport before `validate_create` (or the name check) accepts it.
pub(super) async fn handle_sandbox(
    state: &DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
    transport: &dyn crate::sandbox::SandboxTransport,
) -> Result<Value, String> {
    // Every refusal on this door lands in the audit chain too: a
    // validated-away create or a dead engine must never be invisible
    // just because the op never reached the transport.
    match handle_sandbox_inner(state, data_dir, request, transport).await {
        Ok(value) => Ok(value),
        Err(error) => {
            let op = request
                .payload
                .get("op")
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = request
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("-");
            sandbox_audit(data_dir, state, op, name, "failed", &error);
            Err(error)
        }
    }
}

async fn handle_sandbox_inner(
    state: &DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
    transport: &dyn crate::sandbox::SandboxTransport,
) -> Result<Value, String> {
    use crate::sandbox::{
        CreateRequest, WORKSPACE_TARGET, validate_container_name, validate_create,
    };

    let mut payload = request.payload.clone();
    let op = payload
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    payload.remove("op");

    let (value, name) = match op.as_str() {
        "create" => {
            let create: CreateRequest = serde_json::from_value(Value::Object(payload))
                .map_err(|error| format!("Sandbox create refused: {error}"))?;
            validate_create(&create, data_dir)?;
            let name = create.name.clone();
            transport.create(&create).await?;
            (json!({ "op": "create", "name": name.clone() }), name)
        }
        "exec" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            validate_container_name(&name)?;
            // Fail-closed argv rule: a non-empty list of non-empty
            // strings under a bounded size, so a payload can never
            // smuggle a giant or structured command past this door.
            let command: Vec<String> = payload
                .get("command")
                .and_then(Value::as_array)
                .filter(|items| (1..=128).contains(&items.len()))
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.as_str().unwrap_or("").to_owned())
                        .collect::<Vec<_>>()
                })
                .filter(|items: &Vec<String>| {
                    !items.is_empty()
                        && items.iter().all(|item| !item.is_empty())
                        && items.iter().map(String::len).sum::<usize>() <= 32 * 1024
                })
                .ok_or(
                    "Sandbox exec refused: command must be 1-128 non-empty arguments under 32KB.",
                )?;
            // Optional working directory: a container path under the
            // workspace mount, so an exec can never cd into the state
            // set or a foreign tree through this door. The path is
            // normalized first, so `..` segments cannot smuggle the
            // effective directory past the prefix check.
            let working_dir = match payload.get("cwd") {
                None | Some(Value::Null) => None,
                Some(Value::String(cwd)) => {
                    let normalized = crate::sandbox::normalize_container_cwd(cwd);
                    match normalized {
                        Some(normalized) if crate::sandbox::under_workdir(&normalized) => {
                            Some(normalized)
                        }
                        _ => {
                            return Err(format!(
                                "Sandbox exec refused: cwd must stay under {WORKSPACE_TARGET}."
                            ));
                        }
                    }
                }
                Some(_) => {
                    return Err("Sandbox exec refused: cwd must be a string.".to_owned());
                }
            };
            // Optional environment additions (KEY=value strings,
            // bounded): the restricted-mode proxy variables an
            // agent command inherits. Names stay caller-chosen;
            // values are the caller's own, never credentials.
            let env: Vec<String> = match payload.get("env") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) if items.len() <= 16 => {
                    let mut out = Vec::new();
                    for item in items {
                        let Some(text) = item
                            .as_str()
                            .filter(|text| text.contains('=') && text.len() <= 512)
                        else {
                            return Err(
                                "Sandbox exec refused: env entries must be KEY=value strings under 512 bytes."
                                    .to_owned(),
                            );
                        };
                        out.push(text.to_owned());
                    }
                    out
                }
                Some(_) => {
                    return Err(
                        "Sandbox exec refused: env must be at most 16 KEY=value strings."
                            .to_owned(),
                    );
                }
            };
            let output = transport
                .exec(&name, &command, working_dir.as_deref(), &env)
                .await?;
            let value = json!({
                "op": "exec",
                "name": name.clone(),
                "stdout": output.stdout,
                "stderr": output.stderr,
                "exitCode": output.exit_code,
            });
            // Exec successes are not audited (failures are, by the
            // wrapper above): per-command lines would bury the
            // lifecycle mutations this chain exists to record.
            return Ok(value);
        }
        "connect-network" | "disconnect-network" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            validate_container_name(&name)?;
            let network = payload
                .get("network")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let account = crate::sandbox::account_from_name(&name)
                .ok_or("Sandbox request refused: name is not a sandbox container.")?;
            if network != "bridge" && network != crate::sandbox::internal_network_name(account) {
                return Err(
                    "Sandbox request refused: network must be bridge or this account's internal network."
                        .to_owned(),
                );
            }
            if op == "connect-network" {
                transport.connect_network(&name, &network).await?;
            } else {
                transport.disconnect_network(&name, &network).await?;
            }
            (json!({ "op": op.clone(), "name": name.clone() }), name)
        }
        "ensure-network" | "remove-network" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !crate::sandbox::is_internal_network_name(&name) {
                return Err(
                    "Sandbox request refused: name is not an internal sandbox network.".to_owned(),
                );
            }
            if op == "ensure-network" {
                transport.ensure_network(&name).await?;
            } else {
                transport.remove_network(&name).await?;
            }
            (json!({ "op": op.clone(), "name": name.clone() }), name)
        }
        "start" | "stop" | "remove" | "inspect" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            validate_container_name(&name)?;
            match op.as_str() {
                "start" => {
                    let env: Vec<String> = match payload.get("env") {
                        None | Some(Value::Null) => Vec::new(),
                        Some(Value::Array(items)) if items.len() <= 16 => {
                            let mut out = Vec::new();
                            for item in items {
                                let Some(text) = item
                                    .as_str()
                                    .filter(|text| text.contains('=') && text.len() <= 512)
                                else {
                                    return Err(
                                        "Sandbox start refused: env entries must be KEY=value strings under 512 bytes."
                                            .to_owned(),
                                    );
                                };
                                out.push(text.to_owned());
                            }
                            out
                        }
                        Some(_) => {
                            return Err(
                                "Sandbox start refused: env must be at most 16 KEY=value strings."
                                    .to_owned(),
                            );
                        }
                    };
                    transport.start(&name, &env).await?
                }
                "stop" => transport.stop(&name).await?,
                "remove" => {
                    // Removal is idempotent (the transport treats a
                    // missing container as the goal state).
                    transport.remove(&name).await?;
                    let value = json!({ "op": "remove", "name": name.clone() });
                    sandbox_audit(data_dir, state, &op, &name, "ok", "");
                    return Ok(value);
                }
                _ => {
                    let info = transport.inspect(&name).await?;
                    let value = json!({ "op": "inspect", "name": name.clone(), "info": info });
                    // Read-only: not audited (failures still are).
                    return Ok(value);
                }
            }
            (json!({ "op": op.clone(), "name": name.clone() }), name)
        }
        _ => return Err(format!("Sandbox request refused: unknown op `{op}`.")),
    };
    sandbox_audit(data_dir, state, &op, &name, "ok", "");
    Ok(value)
}

/// One audit line per lifecycle op: actor, op and container name -
/// never a payload, never a value. Failures carry the refusal
/// sentence as the code so a rejected op is as visible as a done one.
fn sandbox_audit(
    data_dir: &Path,
    state: &DispatchState,
    op: &str,
    name: &str,
    result: &str,
    code: &str,
) {
    crate::audit::note(
        data_dir,
        crate::audit::Evidence {
            event: "audit.sandbox_lifecycle",
            actor: state.actor(),
            user: state.user(),
            target: &format!("{op} {name}"),
            result,
            code,
            source: "tcp",
        },
    );
}
