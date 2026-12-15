//! The run sequence: write-ahead, denial or execution, one ledger
//! record per state, and the bounded result.

use std::path::PathBuf;

use serde_json::{Value, json};

use super::{ApprovalOutcome, ToolCallContext, ToolDefinition};
use crate::ledger::{LedgerWriter, ToolActionState, ToolActionUpdate};
use crate::shape::slice_utf16;
use crate::tool_runtime::tool_output::{ToolOutputWriter, tool_output_notice, tool_output_root_in};

/// The denial message (registry L366-381), shared by the result and the
/// ledger record.
pub fn denial_message(outcome: &ApprovalOutcome) -> String {
    match outcome {
        ApprovalOutcome::Declined => {
            "The approval was declined. The tool call was not run.".to_owned()
        }
        ApprovalOutcome::AutoReviewDenied { reason } => format!(
            "Auto-review denied this exact action: {reason} Do not retry it, change its wording, \
             or switch tools to bypass the decision. Propose a materially safer alternative or drop \
             this line of work and say so in your report."
        ),
        ApprovalOutcome::TimedOut { seconds } => format!(
            "No approval decision within {seconds} seconds: nobody approved or declined, so the \
             action was not run. This is not a refusal on the merits. Work around it: propose a \
             materially safer alternative that needs no approval, defer it, and name the blocked \
             action in your report."
        ),
        // Callers reach this builder only through a denial path (`run_tool_call`
        // gates on `Approved` first); the arm exists for exhaustiveness.
        ApprovalOutcome::Approved => String::new(),
    }
}

/// The denial result shape: `{ status: 'denied', error }` (registry L367).
pub fn denial_result(outcome: &ApprovalOutcome) -> Value {
    json!({ "status": "denied", "error": denial_message(outcome) })
}

/// A prior plain decline stops the run before any ledger write (L237).
pub fn stop_result() -> Value {
    json!({
        "status": "denied",
        "error": "A previous tool call was declined; this agent run has stopped.",
    })
}

/// The owner's stop reached a call that never started: the batch still
/// pairs it, so every tool call keeps a result that names why it did not run.
pub fn stopped_result() -> Value {
    json!({
        "status": "stopped",
        "error": "The run was stopped by the user; this tool call did not run.",
    })
}

/// Fail-closed wrappers (L286/L303/L352): every one is a result, never a
/// panic, so the model gets the sentence and the exchange stays paired.
pub fn policy_failure(message: &str) -> Value {
    json!({
        "status": "error",
        "error": format!("Tool approval policy failed; the tool was not run: {message}"),
    })
}

/// The model-visible refusal when a proposal could not be recorded
/// (write-ahead failure stops the run).
pub fn proposal_failure(message: &str) -> Value {
    json!({
        "status": "error",
        "error": format!("The tool was not run because its proposal could not be recorded: {message}"),
    })
}

/// The model-visible refusal when a denial could not be recorded.
pub fn approval_failure(message: &str) -> Value {
    json!({
        "status": "error",
        "error": format!("Tool approval failed; the tool was not run: {message}"),
    })
}

/// What one call produced, and whether the agent run must stop after it.
/// Only a plain decline or a fail-closed error stops the run (L365).
#[derive(Debug)]
/// One completed call: the model-visible result plus the state the
/// ledger records.
pub struct CallOutcome {
    pub result: Value,
    pub run_stopped: bool,
}

/// `toolOutcome` (registry L650-664): the ledger state for a result.
fn tool_outcome(result: &Value) -> ToolActionState {
    if let Some(record) = result.as_object() {
        match record.get("status").and_then(Value::as_str) {
            // A user stop is a cancellation, not a finished run: the
            // ledger must not read `completed` for a killed command.
            Some("cancelled" | "stopped") => return ToolActionState::Cancelled,
            Some("timed_out" | "failed" | "error") => return ToolActionState::Failed,
            _ => {}
        }
        if record
            .get("exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        {
            return ToolActionState::Failed;
        }
    }
    ToolActionState::Completed
}

/// `truncatedResult` (L676-701): over the inline budget the model gets a
/// preview cut at UTF-16 parity plus the spill path and notice; the rest
/// lives on disk. An unwritable spill degrades to the source's note.
fn bound_result(result: &Value, context: &ToolCallContext, tool: &str, budget: usize) -> Value {
    let Ok(serialized) = serde_json::to_string(result) else {
        return Value::Null;
    };
    let total_units = serialized.encode_utf16().count();
    if total_units <= budget {
        return result.clone();
    }
    let preview = slice_utf16(&serialized, budget);
    let root = tool_output_root_in(&context.data_dir);
    let spilled = (|| -> std::io::Result<(PathBuf, usize)> {
        let mut writer = ToolOutputWriter::open_at(&root, Some(&context.session_id), tool)?;
        writer.write(&serialized);
        let (path, _saved, dropped) = writer.close();
        Ok((path, dropped))
    })();
    match spilled {
        Ok((path, dropped)) => json!({
            "status": "truncated",
            "resultPreview": preview,
            "originalChars": total_units,
            "spilledTo": path.display().to_string(),
            "note": tool_output_notice(&path, total_units, dropped),
        }),
        Err(error) => json!({
            "status": "truncated",
            "resultPreview": preview,
            "originalChars": total_units,
            "note": format!(
                "The rest of this result could not be saved to disk ({error}). \
                 Narrow the request to see it."
            ),
        }),
    }
}

/// The backend this call runs on: a client call routes by its
/// workspace origin — a subscribed origin's pump, or the pinned
/// sentence when the origin never answers — and every other host
/// resolves exactly as before (spec: remote client executor, faz8a
/// task 5).
fn resolve_backend(
    context: &ToolCallContext,
) -> Result<
    Box<dyn crate::tool_runtime::execution::ToolBackend>,
    crate::tool_runtime::execution::BackendFailure,
> {
    use crate::executor::RouteDecision;
    use crate::tool_runtime::execution::{BackendFailure, RemoteExecutorBackend, resolve_for};
    if context.host == openbutler_protocol::session::ExecutionHost::Client {
        match crate::executor::route_origin(
            &context.origin,
            &crate::config::machine_id(&context.data_dir),
            &context.origin_registry,
        ) {
            // As at the gate: the local branch needs the record's
            // provenance, not just the origin string.
            RouteDecision::Local if context.local_ok => {
                resolve_for(context.host, &context.account_id, &context.logger)
                    .map_err(BackendFailure::Unavailable)
            }
            RouteDecision::Local => Err(BackendFailure::OriginUnreachable),
            RouteDecision::Remote(handle) => {
                if !crate::executor::binding_allows(
                    &context.origin,
                    &context.account_id,
                    &context.origin_registry,
                ) {
                    Err(BackendFailure::OriginUnreachable)
                } else {
                    Ok(Box::new(RemoteExecutorBackend::new(handle).with_sandbox(
                        match context.policy.sandbox_mode {
                            crate::settings::SandboxMode::ReadOnly => {
                                openbutler_protocol::job::JobSandbox::ReadOnly
                            }
                            crate::settings::SandboxMode::DangerFullAccess => {
                                openbutler_protocol::job::JobSandbox::Plain
                            }
                            crate::settings::SandboxMode::WorkspaceWrite => {
                                openbutler_protocol::job::JobSandbox::Wrap
                            }
                        },
                    )))
                }
            }
            RouteDecision::Offline => Err(BackendFailure::OriginUnreachable),
        }
    } else {
        resolve_for(context.host, &context.account_id, &context.logger)
            .map_err(BackendFailure::Unavailable)
    }
}

/// The full sequence for one tool call (registry L237-497): write-ahead
/// proposal, denial or execution, and exactly one ledger record per state.
/// Ledger failures land in the source's fail-closed shapes — never a panic.
pub async fn run_tool_call(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    request_id: &str,
    event_id: Option<&str>,
    outcome: ApprovalOutcome,
    ledger: &mut LedgerWriter,
) -> CallOutcome {
    let base = ToolActionUpdate {
        request_id: request_id.to_owned(),
        workspace_root: context.workspace_root.display().to_string(),
        session_id: context.session_id.clone(),
        event_id: event_id.map(str::to_owned),
        provider_id: definition.provider_id.to_string(),
        name: definition.name.to_string(),
        input: context.input.clone(),
        effect: definition.effect(),
        state: ToolActionState::Proposed,
        result: None,
        error: None,
    };
    let mut write = |state: ToolActionState, result: Option<Value>, error: Option<String>| {
        ledger.record_tool_action(&ToolActionUpdate {
            state,
            result,
            error,
            ..base.clone()
        })
    };

    // Write-ahead: the proposal must exist before anything else (L303).
    if let Err(error) = write(ToolActionState::Proposed, None, None) {
        let message = error.to_string();
        let result = proposal_failure(&message);
        // The worst path (the call failed *and* the ledger write):
        // never silent — the run still carries the tool result.
        if let Err(error) = write(ToolActionState::Failed, Some(result.clone()), Some(message)) {
            context.logger.error(
                "ledger.write_failed",
                serde_json::json!({"what": "action-write", "error": error.to_string()})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        return CallOutcome {
            result,
            run_stopped: true,
        };
    }

    // Denial: one record for the verdict, and only a plain decline stops
    // the run. A timeout is its own verdict - nobody refused anything.
    if !matches!(outcome, ApprovalOutcome::Approved) {
        let message = denial_message(&outcome);
        let denial = denial_result(&outcome);
        let run_stopped = matches!(outcome, ApprovalOutcome::Declined);
        let state = match outcome {
            ApprovalOutcome::TimedOut { .. } => ToolActionState::Timeout,
            _ => ToolActionState::Denied,
        };
        return match write(state, Some(denial.clone()), None) {
            Ok(()) => CallOutcome {
                result: denial,
                run_stopped,
            },
            Err(error) => {
                // L383-390: a failed denial record rewords the result and
                // stops the run — the original sentence is never lost.
                CallOutcome {
                    result: json!({
                        "status": "error",
                        "error": format!("{message} The denial could not be recorded: {error}"),
                    }),
                    run_stopped: true,
                }
            }
        };
    }

    // The host seam: an approved call whose backend does not exist yet
    // fails here, before `started` — a Failed record without a Started
    // one is the ledger's own "never ran the tool" shape. A client call
    // routes by its workspace origin (a subscribed pump, or the pinned
    // sentence when the origin never answers).
    let backend = match resolve_backend(context) {
        Ok(backend) => backend,
        Err(failure) => {
            let message = failure.to_string();
            let result = json!({ "status": "failed", "error": message });
            if let Err(error) = write(ToolActionState::Failed, Some(result.clone()), Some(message))
            {
                context.logger.error(
                    "ledger.write_failed",
                    serde_json::json!({"what": "action-write", "error": error.to_string()})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
            }
            return CallOutcome {
                result,
                run_stopped: false,
            };
        }
    };

    // Approved path: approved → started → execute → one outcome record
    // (L417-418). A failed record before execution never ran the tool.
    if let Err(error) = write(ToolActionState::Approved, None, None)
        .and_then(|()| write(ToolActionState::Started, None, None))
    {
        let message = format!("The tool was not run. {error}");
        let result = json!({ "status": "error", "error": message });
        // The worst path (the call failed *and* the ledger write):
        // never silent — the run still carries the tool result.
        if let Err(error) = write(ToolActionState::Failed, Some(result.clone()), Some(message)) {
            context.logger.error(
                "ledger.write_failed",
                serde_json::json!({"what": "action-write", "error": error.to_string()})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        return CallOutcome {
            result,
            run_stopped: false,
        };
    }

    let executed = backend.execute(definition, context.clone()).await;
    let state = tool_outcome(&executed);
    let bounded = bound_result(
        &executed,
        context,
        &format!("{}:{}", definition.provider_id, definition.name),
        definition.max_result_chars,
    );
    match write(state, Some(bounded.clone()), None) {
        Ok(()) => CallOutcome {
            result: bounded,
            run_stopped: false,
        },
        Err(error) => {
            // L463-497 with `executionCompleted`: the tool ran, the record
            // failed — a replacement error result, the run keeps going.
            let message = format!(
                "The tool ran, but its final result could not be recorded. Inspect the target \
                 before retrying. {error}"
            );
            let result = json!({ "status": "error", "error": message });
            // The worst path (the call failed *and* the ledger write):
            // never silent — the run still carries the tool result.
            if let Err(error) = write(ToolActionState::Failed, Some(result.clone()), Some(message))
            {
                context.logger.error(
                    "ledger.write_failed",
                    serde_json::json!({"what": "action-write", "error": error.to_string()})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
            }
            CallOutcome {
                result,
                run_stopped: false,
            }
        }
    }
}
