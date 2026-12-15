//! The remote backend: tool semantics live here, on the daemon.
//!
//! Since the bridge redesign (2026-12-12) the origin executor is a
//! tool-independent runner: it runs one command under its
//! OS-native sandbox and streams the output back. This backend is
//! the translation layer — each tool call becomes one or more
//! `job.run` commands in the shell dialect the origin declared at
//! hello, and each command's output is shaped back into the exact
//! result value the local tool implementation answers with. Tools
//! that land on the daemon's own data (sessions, the question
//! channel) never decompose; they keep their local implementation.

use std::time::Duration;

use base64::Engine;
use openbutler_protocol::envelope::DaemonRequest;
use openbutler_protocol::job::{
    EXECUTOR_PROTOCOL_VERSION, JOB_CANCEL, JOB_RUN, JobCancel, JobRun, JobSandbox,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{ExecutionHost, ToolBackend};
use crate::executor::OriginHandle;
use crate::tool_runtime::execution::BackendFailure;
use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tools::file_text::{
    MAX_OTHER_MEDIA_BYTES, MAX_TEXT_FILE_BYTES, MAX_WRITE_BYTES, clip_path, diff_stat,
    has_binary_controls, inspect_integrity, integer_value_opt, split_lines, validate_read_paging,
    validate_text_write,
};
mod dialect;
mod glob;
mod grep;
mod read;
mod scope;
mod shell;
mod write;

#[cfg(test)]
mod tests;

pub use scope::remote_scope;

use dialect::Dialect;

/// Tools whose workspace effects decompose into origin commands.
/// Everything else in the catalog is daemon-world (sessions, the
/// question channel) and keeps its local implementation.
pub const DECOMPOSABLE_TOOLS: [&str; 6] = ["shell", "read", "write", "edit", "glob", "grep"];

/// Whether `tool` runs on the origin through the bridge.
pub fn is_decomposable(tool: &str) -> bool {
    DECOMPOSABLE_TOOLS.contains(&tool)
}

/// The one rendering of an unreachable origin (the pinned sentence
/// lives in `BackendFailure`).
fn origin_unreachable() -> Value {
    json!({
        "status": "error",
        "error": BackendFailure::OriginUnreachable.to_string(),
        "remediation": { "installCommand": super::install_command_for(None) }
    })
}

/// Appends `chunk` to `buf` within the shared byte budget, cutting
/// at a char boundary. Returns true when anything was dropped.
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

/// One `job.run`'s collected outcome.
struct Collected {
    stdout: String,
    stderr: String,
    state: String,
    exit_code: Option<i32>,
    error: Option<String>,
    truncated: bool,
}

impl Collected {
    fn ok(&self) -> bool {
        self.state == "finished" && self.exit_code == Some(0)
    }
    fn failure_text(&self) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.lines().next().unwrap_or(stderr).to_owned();
        }
        match self.exit_code {
            Some(code) => format!("exit {code}"),
            None => self.state.clone(),
        }
    }
}

/// sha256 hex of `bytes` (the `TextFile` fingerprint).
fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The per-job wrap instruction for one effective sandbox axis:
/// workspace-write wraps under the origin's probed backend,
/// danger-full-access runs plain, read-only asks for read-only
/// bindings. The one mapping every remote call sets its `JobRun`
/// from.
pub fn job_sandbox_for(mode: crate::settings::SandboxMode) -> JobSandbox {
    match mode {
        crate::settings::SandboxMode::ReadOnly => JobSandbox::ReadOnly,
        crate::settings::SandboxMode::DangerFullAccess => JobSandbox::Plain,
        crate::settings::SandboxMode::WorkspaceWrite => JobSandbox::Wrap,
    }
}

/// The backend behind `RouteDecision::Remote`: decomposable tools
/// travel as commands on the origin's pump; daemon-world tools
/// keep their local implementation.
pub struct RemoteExecutorBackend {
    handle: OriginHandle,
    dialect: Dialect,
    /// The per-job wrap instruction from the call's effective
    /// sandbox axis (`wrap` probed / `plain` / `read-only`).
    sandbox: JobSandbox,
}

impl RemoteExecutorBackend {
    pub fn new(handle: OriginHandle) -> Self {
        let dialect = Dialect::from_handle(&handle);
        Self {
            handle,
            dialect,
            sandbox: JobSandbox::Wrap,
        }
    }

    /// The backend for one call under its effective sandbox axis:
    /// workspace-write wraps (the probed pair), danger-full-access
    /// runs plain, read-only asks for read-only bindings.
    pub fn with_sandbox(mut self, sandbox: JobSandbox) -> Self {
        self.sandbox = sandbox;
        self
    }

    fn forget(&self, job_id: &str) {
        self.handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(job_id);
        self.handle
            .outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(job_id);
    }

    /// Runs one command on the origin and collects its output
    /// under the shared spill budget.
    async fn run_cmd(
        &self,
        command: String,
        cwd: String,
        workspace_root: String,
        timeout_seconds: u64,
    ) -> Result<Collected, Value> {
        self.run_cmd_sink(command, cwd, workspace_root, timeout_seconds, None)
            .await
    }

    /// The same run with live output forwarding: chunks reach the
    /// sink as they arrive (the `shell` path only —
    /// internal decomposed runs pass no sink and stay invisible).
    async fn run_cmd_sink(
        &self,
        command: String,
        cwd: String,
        workspace_root: String,
        timeout_seconds: u64,
        sink: Option<&dyn crate::tool_call::OutputSink>,
    ) -> Result<Collected, Value> {
        let job_id = format!("job-{}", uuid::Uuid::new_v4().simple());
        let run = JobRun {
            job_id: job_id.clone(),
            command,
            cwd: Some(cwd),
            workspace_root,
            timeout_seconds: timeout_seconds.max(1),
            sandbox: self.sandbox,
        };
        let (result_tx, mut result_rx) = tokio::sync::oneshot::channel();
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
        self.handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(job_id.clone(), result_tx);
        self.handle
            .outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(job_id.clone(), output_tx);

        let Some(payload) = serde_json::to_value(&run)
            .ok()
            .and_then(|value| value.as_object().cloned())
        else {
            self.forget(&job_id);
            return Err(json!({ "status": "error", "error": "The job could not be encoded." }));
        };
        let mut frame = DaemonRequest::new(&job_id, JOB_RUN);
        frame.version = EXECUTOR_PROTOCOL_VERSION;
        frame.payload = payload;
        let Ok(mut bytes) = serde_json::to_vec(&frame) else {
            self.forget(&job_id);
            return Err(json!({ "status": "error", "error": "The job could not be encoded." }));
        };
        bytes.push(b'\n');
        if self.handle.to_origin.send(bytes).is_err() {
            self.forget(&job_id);
            return Err(origin_unreachable());
        }

        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut budget = crate::tool_runtime::tool_output::TOOL_OUTPUT_MAX_FILE_BYTES as usize;
        let mut truncated = false;
        let deadline = tokio::time::sleep(Duration::from_secs(timeout_seconds.max(1)));
        tokio::pin!(deadline);
        let outcome: Option<openbutler_protocol::job::JobResult> = loop {
            tokio::select! {
                result = &mut result_rx => break result.ok(),
                chunk = output_rx.recv() => match chunk {
                    Some(output) => {
                        if let Some(sink) = sink {
                            sink.on_output(&output.chunk);
                        }
                        let dropped = if output.stream == "stderr" {
                            push_capped(&mut stderr, &output.chunk, &mut budget)
                        } else {
                            push_capped(&mut stdout, &output.chunk, &mut budget)
                        };
                        truncated |= dropped;
                    }
                    None => break None,
                },
                () = &mut deadline => {
                    let mut cancel = DaemonRequest::new(&job_id, JOB_CANCEL);
                    cancel.version = EXECUTOR_PROTOCOL_VERSION;
                    cancel.payload = serde_json::to_value(JobCancel {
                        job_id: job_id.clone(),
                    })
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .unwrap_or_default();
                    if let Ok(mut bytes) = serde_json::to_vec(&cancel) {
                        bytes.push(b'\n');
                        let _ = self.handle.to_origin.send(bytes);
                    }
                    self.forget(&job_id);
                    return Ok(Collected {
                        stdout,
                        stderr,
                        state: "timed_out".to_owned(),
                        exit_code: None,
                        error: Some(format!(
                            "Command exceeded {timeout_seconds} seconds. Cancellation was requested; inspect the target before retrying because external effects may be incomplete."
                        )),
                        truncated,
                    });
                }
            }
        };
        self.forget(&job_id);
        while let Ok(output) = output_rx.try_recv() {
            if let Some(sink) = sink {
                sink.on_output(&output.chunk);
            }
            let dropped = if output.stream == "stderr" {
                push_capped(&mut stderr, &output.chunk, &mut budget)
            } else {
                push_capped(&mut stdout, &output.chunk, &mut budget)
            };
            truncated |= dropped;
        }
        match outcome {
            Some(result) => Ok(Collected {
                stdout,
                stderr,
                state: result.state,
                exit_code: result.exit_code,
                error: result.error,
                truncated,
            }),
            None => Err(origin_unreachable()),
        }
    }

    fn root_of(&self, definition_workspace: &std::path::Path) -> String {
        definition_workspace
            .display()
            .to_string()
            .replace('\\', "/")
    }

    /// Probe result: `dir`, `file <size>`, `missing`, else `None`.
    async fn probe(&self, abs: &str, root: &str) -> Result<Option<Probe>, Value> {
        let collected = self
            .run_cmd(
                self.dialect.probe_cmd(abs),
                root.to_owned(),
                root.to_owned(),
                30,
            )
            .await?;
        if !collected.ok() {
            return Ok(None);
        }
        let text = collected.stdout.trim();
        if text == "dir" {
            Ok(Some(Probe::Dir))
        } else if text == "missing" {
            Ok(Some(Probe::Missing))
        } else if let Some(size) = text.strip_prefix("file ") {
            Ok(Some(Probe::File(size.trim().parse::<u64>().unwrap_or(0))))
        } else {
            Ok(None)
        }
    }

    /// Reads a whole file from the origin as bytes (base64 on the
    /// wire). Transport failure rides back as the caller's shape via
    /// the returned error value.
    async fn read_bytes(&self, abs: &str, root: &str) -> Result<Vec<u8>, Value> {
        let collected = self
            .run_cmd(
                self.dialect.read_b64_cmd(abs),
                root.to_owned(),
                root.to_owned(),
                120,
            )
            .await?;
        if !collected.ok() {
            return Err(json!({
                "status": "failed",
                "path": clip_path(std::path::Path::new(abs)),
                "error": format!("The file could not be read: {}", collected.failure_text()),
            }));
        }
        // certutil output (cmd dialect) carries BEGIN/END header
        // lines; drop dash-led lines before the whitespace strip.
        let compact: String = collected
            .stdout
            .lines()
            .filter(|line| !line.trim_start().starts_with('-'))
            .collect::<String>()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .map_err(|error| {
                json!({
                    "status": "error",
                    "path": clip_path(std::path::Path::new(abs)),
                    "error": format!("The file reader stopped unexpectedly ({error})."),
                })
            })
    }

    /// Writes content to the origin atomically: truncate a sibling
    /// temp, append base64 chunks, rename over the target. Chunk
    /// size keeps every command line far under argv limits on all
    /// platforms, MXC included (no stdin channel exists there).
    async fn write_bytes(&self, abs: &str, bytes: &[u8], root: &str) -> Result<(), String> {
        let tmp = format!("{abs}.ob-tmp");
        let dir = abs
            .rsplit_once('/')
            .map(|(d, _)| d.to_owned())
            .unwrap_or_else(|| root.to_owned());
        let steps = self.dialect.trunc_cmd(&tmp, &dir);
        let collected = self
            .run_cmd(steps, root.to_owned(), root.to_owned(), 60)
            .await
            .map_err(|value| value.to_string())?;
        if !collected.ok() {
            return Err(collected.failure_text());
        }
        for chunk in bytes.chunks(72 * 1024) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
            let collected = self
                .run_cmd(
                    self.dialect.append_cmd(&tmp, &b64),
                    root.to_owned(),
                    root.to_owned(),
                    60,
                )
                .await
                .map_err(|value| value.to_string())?;
            if !collected.ok() {
                let cleanup = if self.dialect.is_cmd() {
                    format!("del \"{tmp}\"")
                } else {
                    format!("rm -f {}", self.dialect.q(&tmp))
                };
                let _ = self
                    .run_cmd(cleanup, root.to_owned(), root.to_owned(), 30)
                    .await;
                return Err(collected.failure_text());
            }
        }
        // The cmd dialect travels as a certutil envelope: close
        // it and decode to the real temp before the move.
        let move_src = if self.dialect.is_cmd() {
            let footer = self.dialect.append_cmd(&tmp, "-----END CERTIFICATE-----");
            let collected = self
                .run_cmd(footer, root.to_owned(), root.to_owned(), 60)
                .await
                .map_err(|value| value.to_string())?;
            if !collected.ok() {
                return Err(collected.failure_text());
            }
            let decoded = format!("{abs}.ob-dec");
            let collected = self
                .run_cmd(
                    self.dialect.decode_cmd(&tmp, &decoded),
                    root.to_owned(),
                    root.to_owned(),
                    60,
                )
                .await
                .map_err(|value| value.to_string())?;
            if !collected.ok() {
                return Err(collected.failure_text());
            }
            decoded
        } else {
            tmp.clone()
        };
        let collected = self
            .run_cmd(
                self.dialect.move_cmd(&move_src, abs),
                root.to_owned(),
                root.to_owned(),
                60,
            )
            .await
            .map_err(|value| value.to_string())?;
        if !collected.ok() {
            return Err(collected.failure_text());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum Probe {
    Dir,
    File(u64),
    Missing,
}

impl ToolBackend for RemoteExecutorBackend {
    fn host(&self) -> ExecutionHost {
        ExecutionHost::Client
    }

    fn execute(&self, definition: &ToolDefinition, ctx: ToolCallContext) -> ToolFuture {
        // Daemon-world tools keep their local implementation; the
        // bridge decomposes only the six workspace tools.
        if !is_decomposable(&definition.name) {
            return super::local::LocalBackend.execute(definition, ctx);
        }
        let backend = self.clone_handle();
        let tool_name = definition.name.to_string();
        Box::pin(async move {
            match tool_name.as_str() {
                "shell" => backend.exec_shell(&ctx).await,
                "read" => backend.exec_read(&ctx).await,
                "write" => backend.exec_write(&ctx).await,
                "edit" => backend.exec_edit(&ctx).await,
                "glob" => backend.exec_glob(&ctx).await,
                "grep" => backend.exec_grep(&ctx).await,
                _ => unreachable!("decomposable set checked above"),
            }
        })
    }
}

impl RemoteExecutorBackend {
    fn clone_handle(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            dialect: self.dialect.clone(),
            sandbox: self.sandbox,
        }
    }
}
