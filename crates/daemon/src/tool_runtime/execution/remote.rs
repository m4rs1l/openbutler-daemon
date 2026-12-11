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

/// Appends `chunk` to `buf` within the shared byte budget, cutting
/// at a char boundary. Returns true when anything was dropped —
/// the remote collector's twin of the local spawn's 64 MiB spill
/// cap: a flooding origin cannot grow the daemon's memory
/// without bound inside the job timeout.
fn push_capped(buf: &mut String, chunk: &str, budget: &mut usize) -> bool {
    if *budget == 0 {
        return !chunk.is_empty();
    }
    let take = chunk.len().min(*budget);
    let mut end = take;
    while end > 0 && !chunk.is_char_boundary(end) {
        end -= 1;
    }
    buf.push_str(&chunk[..end]);
    *budget -= end;
    end < chunk.len()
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
            // One shared budget across both streams, the local
            // spawn's spill cap: a flooding origin drops output
            // past it instead of growing daemon memory.
            let mut budget = crate::tool_runtime::tool_output::TOOL_OUTPUT_MAX_FILE_BYTES as usize;
            let mut truncated = false;
            let deadline = tokio::time::sleep(Duration::from_secs(timeout_seconds.max(1)));
            tokio::pin!(deadline);
            let outcome: Option<openbutler_protocol::job::JobResult> = loop {
                tokio::select! {
                    result = &mut result_rx => break result.ok(),
                    chunk = output_rx.recv() => match chunk {
                        Some(output) => {
                            let dropped = if output.stream == "stderr" {
                                push_capped(&mut stderr, &output.chunk, &mut budget)
                            } else {
                                push_capped(&mut stdout, &output.chunk, &mut budget)
                            };
                            truncated |= dropped;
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
                            "truncated": truncated,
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
                let dropped = if output.stream == "stderr" {
                    push_capped(&mut stderr, &output.chunk, &mut budget)
                } else {
                    push_capped(&mut stdout, &output.chunk, &mut budget)
                };
                truncated |= dropped;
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
                        "truncated": truncated,
                    })
                }
                None => origin_unreachable(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use crate::settings::ApprovalMode;
    use crate::tool_runtime::catalog::native_definition;
    use openbutler_protocol::job::{JobOutput, JobResult};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    /// Regression (security hunt): a flooding origin must not grow
    /// the daemon's accumulated output without bound — the local
    /// spawn spills past 64 MiB, the remote collector now caps at
    /// the same budget shared across both streams.
    #[tokio::test]
    async fn a_flooding_origin_cannot_grow_output_past_the_cap() {
        let (to_origin_tx, mut to_origin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let handle = OriginHandle {
            to_origin: to_origin_tx,
            pending: Arc::new(Mutex::new(std::collections::HashMap::new())),
            outputs: Arc::new(Mutex::new(std::collections::HashMap::new())),
            probes: Arc::new(Mutex::new(std::collections::HashMap::new())),
        };
        let backend = RemoteExecutorBackend::new(handle.clone());
        // The fake pump: read the offer, flood output chunks, finish.
        let pump_handle = handle.clone();
        let pump = tokio::spawn(async move {
            let bytes = to_origin_rx.recv().await.expect("offer frame");
            let frame: DaemonRequest =
                serde_json::from_slice(bytes.strip_suffix(b"\n").unwrap_or(&bytes))
                    .expect("offer parses");
            let job_id = frame.id.clone();
            let sender = pump_handle
                .outputs
                .lock()
                .unwrap()
                .get(&job_id)
                .cloned()
                .expect("output lane registered");
            let chunk = "A".repeat(1024 * 1024);
            for seq in 0..80u64 {
                let _ = sender.send(JobOutput {
                    job_id: job_id.clone(),
                    seq,
                    stream: "stdout".to_owned(),
                    chunk: chunk.clone(),
                });
            }
            let waiter = pump_handle
                .pending
                .lock()
                .unwrap()
                .remove(&job_id)
                .expect("result waiter registered");
            let _ = waiter.send(JobResult {
                job_id,
                state: "finished".to_owned(),
                exit_code: Some(0),
                error: None,
                result: None,
            });
        });

        let dir = std::env::temp_dir().join(format!("ob-poc-remote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let definition = native_definition("execute_command", &dir, None).expect("definition");
        let context = ToolCallContext::new(
            json!({ "command": "flood" }),
            ApprovalMode::Workspace,
            dir.clone(),
            ExecutionHost::Client,
            dir.clone(),
            dir.clone(),
            "ses-AAAAAAAAA".to_owned(),
            None,
        )
        .expect("context");
        let result = backend.execute(&definition, context).await;
        pump.await.expect("pump finished");
        let _ = std::fs::remove_dir_all(&dir);
        let stdout_len = result["stdout"].as_str().expect("stdout").len();
        assert!(
            stdout_len <= crate::tool_runtime::tool_output::TOOL_OUTPUT_MAX_FILE_BYTES as usize,
            "accumulated stdout is capped: {stdout_len} bytes"
        );
    }
}
