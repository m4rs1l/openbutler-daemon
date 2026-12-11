//! One offered job on the origin: catalog dispatch, bounded output,
//! one terminal result.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use openbutler_protocol::job::{JOB_OUTPUT, JOB_RESULT, JobOffer, JobOutput, JobResult};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use super::OUTPUT_CHUNK_CHARS;
use crate::settings::ApprovalMode;
use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::pipeline::ToolCallContext;
use openbutler_protocol::session::ExecutionHost;

/// One offered job on the origin: the catalog tool path runs the
/// call (its shell wrap, process group and self-protected refusals
/// for `execute_command`; the tool's own local implementation for
/// the rest), shell output travels as bounded chunks, the tool's
/// result value rides the terminal frame, and this task alone
/// sends that one terminal result — then deregisters, so a late
/// cancel finds nothing to flip.
pub(super) async fn run_offered_job(
    offer: JobOffer,
    data_dir: &Path,
    out_tx: &mpsc::Sender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    registry: &Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>,
) {
    // The offered root is a declaration from the daemon side; this
    // machine validates it where the files are. A root that does not
    // exist here never reaches a process. The approved call's
    // fingerprint is recomputed before spawning: drift between what
    // was approved and what arrived fails the job untouched.
    let drifted = !offer.fingerprint.is_empty()
        && crate::auto_review::approvals::fingerprint(
            &offer.tool,
            &offer.input,
            &offer.workspace_root,
        ) != offer.fingerprint;
    let value = if drifted {
        serde_json::json!({
            "status": "failed",
            "error": "The offered call drifted from its approved form.",
        })
    } else {
        match std::fs::canonicalize(&offer.workspace_root) {
            Ok(root) if root.is_dir() => match native_definition(&offer.tool, &root, None) {
                Some(definition) => {
                    let scratch =
                        crate::config::session_scratch_root(&offer.account, &offer.session_id);
                    // The offer's cwd rides inside the tool input (the
                    // catalog resolves its target from there).
                    let mut input = offer.input.clone();
                    if let Some(cwd) = &offer.cwd
                        && input.get("cwd").is_none()
                        && let Some(object) = input.as_object_mut()
                    {
                        object.insert("cwd".to_owned(), Value::String(cwd.clone()));
                    }
                    match ToolCallContext::new(
                        input,
                        ApprovalMode::Workspace,
                        root,
                        ExecutionHost::Client,
                        scratch,
                        data_dir.to_path_buf(),
                        offer.session_id.clone(),
                        None,
                    ) {
                        Ok(mut context) => {
                            context.timeout_seconds = offer.timeout_seconds;
                            let context = context
                                .with_account(offer.account.clone())
                                .with_stop(Some(stop));
                            (definition.execute)(&context).await
                        }
                        Err(message) => serde_json::json!({
                            "status": "failed",
                            "error": message,
                        }),
                    }
                }
                None => serde_json::json!({
                    "status": "failed",
                    "error": format!("unknown tool `{}`", offer.tool),
                }),
            },
            _ => serde_json::json!({
                "status": "failed",
                "error": "The offered workspace does not exist on this machine.",
            }),
        }
    };

    let mut seq: u64 = 0;
    for stream in ["stdout", "stderr"] {
        let text = value.get(stream).and_then(Value::as_str).unwrap_or("");
        for chunk in bounded_chunks(text, OUTPUT_CHUNK_CHARS) {
            let output = JobOutput {
                job_id: offer.job_id.clone(),
                seq,
                stream: stream.to_owned(),
                chunk,
            };
            let Some(frame) = job_frame(JOB_OUTPUT, &output) else {
                break;
            };
            if out_tx.send(frame).await.is_err() {
                registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&offer.job_id);
                return;
            }
            seq += 1;
        }
    }
    let state = match value.get("status").and_then(Value::as_str).unwrap_or("") {
        "completed" => "finished",
        "stopped" => "cancelled",
        "timed_out" => "timed_out",
        _ => "failed",
    };
    let result = JobResult {
        job_id: offer.job_id.clone(),
        state: state.to_owned(),
        exit_code: value
            .get("exitCode")
            .and_then(Value::as_i64)
            .map(|code| code as i32),
        error: value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned),
        result: Some(Box::new(value)),
    };
    if let Some(frame) = job_frame(JOB_RESULT, &result) {
        let _ = out_tx.send(frame).await;
    }
    let remaining = {
        let mut jobs = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        jobs.remove(&offer.job_id);
        jobs.keys().cloned().collect::<Vec<String>>()
    };
    if let Err(error) = super::lifecycle::write_jobs_state(data_dir, &remaining) {
        eprintln!("openbutler-executor: jobs state not written: {error}");
    }
}

/// One job frame as the wire spells it: camelCase payload flattened
/// into the envelope, newline-delimited - byte-matching how the
/// daemon's pump parses `job.output` and `job.result`.
fn job_frame<T: Serialize>(action: &str, payload: &T) -> Option<Vec<u8>> {
    let value = serde_json::to_value(payload).ok()?;
    let object = value.as_object()?.clone();
    let mut frame = openbutler_protocol::envelope::DaemonRequest::new(
        uuid::Uuid::new_v4().simple().to_string(),
        action,
    );
    frame.payload = object;
    let mut bytes = serde_json::to_vec(&frame).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

/// Output split into wire-sized pieces on char boundaries: a frame
/// never cuts a multi-byte character, and no frame grows past the cap.
fn bounded_chunks(text: &str, max_bytes: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(max_bytes);
        while end > 0 && !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (head, tail) = rest.split_at(end);
        chunks.push(head.to_owned());
        rest = tail;
    }
    chunks
}
