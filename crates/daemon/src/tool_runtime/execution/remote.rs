//! The backend that runs tool calls on a subscribed origin's pump —
//! the remote half of the execution seam (spec: remote client
//! executor, faz8a task 5). The daemon offers the job, streams the
//! output chunks back into the transcript, and maps the origin's
//! terminal result onto the same shape the local tools answer with.

use std::pin::Pin;
use std::time::Duration;

use openbutler_protocol::envelope::DaemonRequest;
use openbutler_protocol::job::{ClassifyRequest, JOB_CANCEL, JOB_CLASSIFY, JOB_OFFER, JobOffer};
use serde_json::{Value, json};

use super::{ExecutionHost, ToolBackend};
use crate::executor::OriginHandle;
use crate::tool_runtime::execution::BackendFailure;
use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tool_runtime::workspace_scope::WorkspaceScope;

/// An unanswered classify probe fails the job with the pinned sentence
/// after this long — never hangs the turn (faz8a global constraint).
pub const CLASSIFY_TIMEOUT_SECONDS: u64 = 10;

/// The backend's one rendering of an unreachable origin: the cause
/// renders in `BackendFailure`'s Display, so the sentence exists in
/// exactly one place no matter which layer noticed the loss.
fn origin_unreachable() -> Value {
    json!({
        "status": "error",
        "error": BackendFailure::OriginUnreachable.to_string(),
        "remediation": { "installCommand": super::install_command_for(None) }
    })
}

/// The wire answer as the gate's own vocabulary: the two enums spell
/// the same four scopes, and only the daemon's type may reach it.
fn workspace_scope(answer: openbutler_protocol::job::ScopeAnswer) -> WorkspaceScope {
    use openbutler_protocol::job::ScopeAnswer;
    match answer {
        ScopeAnswer::Workspace => WorkspaceScope::Workspace,
        ScopeAnswer::Outside => WorkspaceScope::Outside,
        ScopeAnswer::State => WorkspaceScope::State,
        ScopeAnswer::Unknown => WorkspaceScope::Unknown,
    }
}

/// The backend behind `RouteDecision::Remote`: every call travels the
/// origin's pump as a `job.*` frame set.
pub struct RemoteExecutorBackend {
    handle: OriginHandle,
}

impl RemoteExecutorBackend {
    /// Wraps the live pump handle the router handed out.
    pub fn new(handle: OriginHandle) -> Self {
        Self { handle }
    }

    /// Removes one job's waiters from the maps (completion or failure).
    fn forget(handle: &OriginHandle, job_id: &str) {
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(job_id);
        handle
            .outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(job_id);
    }
}

impl ToolBackend for RemoteExecutorBackend {
    fn host(&self) -> ExecutionHost {
        ExecutionHost::Client
    }

    fn requires_origin(&self) -> bool {
        true
    }

    fn classify(
        &self,
        definition: &ToolDefinition,
        context: &ToolCallContext,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<WorkspaceScope>> + Send + '_>> {
        let handle = self.handle.clone();
        let probe_id = uuid::Uuid::new_v4().simple().to_string();
        let request = ClassifyRequest {
            tool: definition.name.to_owned(),
            input: context.input.clone(),
            cwd: None,
            workspace_root: context.workspace_root.display().to_string(),
            account: context.account_id.clone(),
            session_id: context.session_id.clone(),
        };
        Box::pin(async move {
            let value = serde_json::to_value(&request).ok()?;
            let payload = value.as_object()?.clone();
            let mut frame = DaemonRequest::new(&probe_id, JOB_CLASSIFY);
            frame.payload = payload;
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle
                .probes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(probe_id.clone(), tx);
            let mut bytes = serde_json::to_vec(&frame).ok()?;
            bytes.push(b'\n');
            if handle.to_origin.send(bytes).is_err() {
                handle
                    .probes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&probe_id);
                return None;
            }
            match tokio::time::timeout(Duration::from_secs(CLASSIFY_TIMEOUT_SECONDS), rx).await {
                Ok(Ok(answer)) => Some(workspace_scope(answer.scope)),
                _ => {
                    handle
                        .probes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&probe_id);
                    None
                }
            }
        })
    }

    fn execute(&self, definition: &ToolDefinition, ctx: ToolCallContext) -> ToolFuture {
        let handle = self.handle.clone();
        let job_id = format!("job-{}", uuid::Uuid::new_v4().simple());
        let offer = JobOffer {
            job_id: job_id.clone(),
            session_id: ctx.session_id.clone(),
            seq: 0,
            tool: definition.name.to_owned(),
            input: ctx.input.clone(),
            cwd: None,
            workspace_root: ctx.workspace_root.display().to_string(),
            timeout_seconds: ctx.timeout_seconds,
            account: ctx.account_id.clone(),
            // The exact approved call's fingerprint: the origin
            // recomputes it before spawning and fails drifted offers.
            fingerprint: crate::auto_review::approvals::fingerprint(
                definition.name,
                &ctx.input,
                &ctx.workspace_root.display().to_string(),
            ),
        };
        let timeout_seconds = ctx.timeout_seconds;
        Box::pin(async move {
            let (result_tx, mut result_rx) = tokio::sync::oneshot::channel();
            let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
            handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(job_id.clone(), result_tx);
            handle
                .outputs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(job_id.clone(), output_tx);

            // The offer travels as one newline frame, the door's own
            // framing; a pump that died before this send fails with the
            // pinned sentence, exactly like a lost classify.
            let encoded = serde_json::to_value(&offer)
                .ok()
                .and_then(|value| value.as_object().cloned());
            let Some(payload) = encoded else {
                Self::forget(&handle, &job_id);
                return json!({ "status": "error", "error": "The job offer could not be encoded." });
            };
            let mut frame = DaemonRequest::new(&job_id, JOB_OFFER);
            frame.payload = payload;
            let Ok(mut bytes) = serde_json::to_vec(&frame) else {
                Self::forget(&handle, &job_id);
                return json!({ "status": "error", "error": "The job offer could not be encoded." });
            };
            bytes.push(b'\n');
            if handle.to_origin.send(bytes).is_err() {
                Self::forget(&handle, &job_id);
                return origin_unreachable();
            }

            let mut stdout = String::new();
            let mut stderr = String::new();
            let deadline = tokio::time::sleep(Duration::from_secs(timeout_seconds.max(1)));
            tokio::pin!(deadline);
            let outcome: Option<openbutler_protocol::job::JobResult> = loop {
                tokio::select! {
                    result = &mut result_rx => break result.ok(),
                    chunk = output_rx.recv() => match chunk {
                        Some(output) => {
                            if output.stream == "stderr" {
                                stderr.push_str(&output.chunk);
                            } else {
                                stdout.push_str(&output.chunk);
                            }
                        }
                        // The pump drained the lane: every waiter it
                        // owed is closed, so this job fails now.
                        None => break None,
                    },
                    () = &mut deadline => {
                        let mut cancel = DaemonRequest::new(&job_id, JOB_CANCEL);
                        cancel.payload = serde_json::Map::new();
                        if let Ok(mut bytes) = serde_json::to_vec(&cancel) {
                            bytes.push(b'\n');
                            let _ = handle.to_origin.send(bytes);
                        }
                        Self::forget(&handle, &job_id);
                        return json!({
                            "status": "timed_out",
                            "error": format!(
                                "Tool exceeded {timeout_seconds} seconds. Cancellation was requested; inspect the target before retrying because external effects may be incomplete."
                            ),
                            "exitCode": Value::Null,
                            "stdout": stdout,
                            "stderr": stderr,
                        });
                    }
                }
            };
            Self::forget(&handle, &job_id);
            // The select may take the result arm while output chunks
            // still sit in the channel: the pump delivers them in order
            // on one socket, so everything before the result is already
            // here — drain it before the map below.
            while let Ok(output) = output_rx.try_recv() {
                if output.stream == "stderr" {
                    stderr.push_str(&output.chunk);
                } else {
                    stdout.push_str(&output.chunk);
                }
            }
            match outcome {
                // A non-shell tool's own result value travels home
                // verbatim; the shell reconstruction below is only
                // for origins that streamed chunks without one.
                Some(outcome) if outcome.result.is_some() => {
                    outcome.result.map(|boxed| *boxed).unwrap_or(Value::Null)
                }
                Some(result) => {
                    let status = match result.state.as_str() {
                        "finished" if result.exit_code == Some(0) => "completed",
                        "finished" | "failed" | "cancelled" => "failed",
                        "timed_out" => "timed_out",
                        _ => "failed",
                    };
                    json!({
                        "status": status,
                        "exitCode": result.exit_code,
                        "error": result.error,
                        "stdout": stdout,
                        "stderr": stderr,
                    })
                }
                None => origin_unreachable(),
            }
        })
    }
}
