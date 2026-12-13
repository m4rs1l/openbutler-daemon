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
use openbutler_protocol::job::{EXECUTOR_PROTOCOL_VERSION, JOB_CANCEL, JOB_RUN, JobCancel, JobRun};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{ExecutionHost, ToolBackend};
use crate::executor::OriginHandle;
use crate::tool_runtime::execution::BackendFailure;
use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tools::file_text::{
    MAX_OTHER_MEDIA_BYTES, MAX_TEXT_FILE_BYTES, MAX_WRITE_BYTES, clip_path, diff_stat,
    has_binary_controls, inspect_integrity, split_lines, validate_text_write,
};

/// Tools whose workspace effects decompose into origin commands.
/// Everything else in the catalog is daemon-world (sessions, the
/// question channel) and keeps its local implementation.
pub const DECOMPOSABLE_TOOLS: [&str; 6] = [
    "execute_command",
    "file_read",
    "file_write",
    "file_edit",
    "glob",
    "grep",
];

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

/// The origin's declared dialect facts commands are generated
/// against.
#[derive(Debug, Clone)]
struct Dialect {
    shell: String,
    platform: String,
}

impl Dialect {
    fn from_handle(handle: &OriginHandle) -> Self {
        let mut dialect = Self {
            shell: handle.shell.clone(),
            platform: handle.platform.clone(),
        };
        if dialect.shell.is_empty() {
            dialect.shell = if dialect.platform.starts_with("windows") {
                "powershell".to_owned()
            } else {
                "posix".to_owned()
            };
        }
        dialect
    }

    fn is_posix(&self) -> bool {
        self.shell == "posix"
    }
    fn is_powershell(&self) -> bool {
        self.shell == "powershell"
    }
    fn is_cmd(&self) -> bool {
        self.shell == "cmd"
    }
    fn is_macos(&self) -> bool {
        self.platform.starts_with("macos")
    }

    /// One literal argument in this dialect.
    fn q(&self, value: &str) -> String {
        if self.is_posix() {
            format!("'{}'", value.replace('\'', "'\\''"))
        } else if self.is_powershell() {
            format!("'{}'", value.replace('\'', "''"))
        } else {
            format!("\"{}\"", value.replace('"', "\\\""))
        }
    }

    /// Wraps a PowerShell fragment for the cmd fallback shell.
    fn ps(&self, fragment: &str) -> String {
        if self.is_cmd() {
            format!("powershell -NoProfile -Command \"{fragment}\"")
        } else {
            fragment.to_owned()
        }
    }

    /// Probe: prints `dir`, `file <size>` or `missing`.
    fn probe_cmd(&self, abs: &str) -> String {
        if self.is_cmd() {
            let trimmed = abs.trim_end_matches(['/', '\u{5c}']);
            return format!(
                "if exist \"{trimmed}\\\" (echo dir) else if exist \"{trimmed}\" (for %F in (\"{trimmed}\") do @echo file %~zF) else echo missing"
            );
        }
        if self.is_posix() {
            let q = self.q(abs);
            format!(
                "if [ -d {q} ]; then echo dir; elif [ -f {q} ]; then printf 'file %s\n' \"$(stat -c %s {q} 2>/dev/null || stat -f %z {q})\"; else echo missing; fi"
            )
        } else {
            let q = self.q(abs);
            self.ps(&format!(
                "$i=Get-Item -LiteralPath {q} -ErrorAction SilentlyContinue; if($null -eq $i){{'missing'}}elseif($i.PSIsContainer){{'dir'}}else{{\"file $($i.Length)\"}}"
            ))
        }
    }

    /// The file's bytes as base64 on stdout.
    /// The file's bytes as base64 on stdout.
    fn read_b64_cmd(&self, abs: &str) -> String {
        if self.is_cmd() {
            return format!(
                "certutil -encode \"{abs}\" \"{abs}.ob-b64\" >nul && type \"{abs}.ob-b64\" && del \"{abs}.ob-b64\""
            );
        }
        if self.is_posix() {
            format!("base64 < {}", self.q(abs))
        } else {
            self.ps(&format!(
                "[Convert]::ToBase64String([IO.File]::ReadAllBytes({}))",
                self.q(abs)
            ))
        }
    }

    /// Directory entry names, one per line.
    /// Directory entry names, one per line.
    fn list_names_cmd(&self, abs_dir: &str) -> String {
        if self.is_cmd() {
            return format!("dir /b /a {}", self.q(abs_dir));
        }
        if self.is_posix() {
            format!("ls -1A -- {}", self.q(abs_dir))
        } else {
            self.ps(&format!(
                "Get-ChildItem -LiteralPath {} -Force | ForEach-Object {{ $_.Name }}",
                self.q(abs_dir)
            ))
        }
    }

    /// Every file under the root, absolute paths one per line.
    fn list_files_cmd(&self, abs_root: &str) -> String {
        if self.is_cmd() {
            return format!("dir /s /b /a-d {}", self.q(abs_root));
        }
        if self.is_posix() {
            format!("find {} -type f -print", self.q(abs_root))
        } else {
            self.ps(&format!(
                "Get-ChildItem -Recurse -File -Force -LiteralPath {} | ForEach-Object {{ $_.FullName }}",
                self.q(abs_root)
            ))
        }
    }

    /// Search hits as `path:line:text` lines.
    fn search_cmd(&self, abs_root: &str, is_file: bool, pattern: &str, regex: bool) -> String {
        if self.is_cmd() {
            return if is_file {
                format!("findstr /n /c:\"{pattern}\" {}", self.q(abs_root))
            } else {
                format!(
                    "findstr /s /n /c:\"{pattern}\" {}",
                    self.q(&format!("{abs_root}\\*"))
                )
            };
        }
        if self.is_posix() {
            let flag = if regex { "-E" } else { "-F" };
            if is_file {
                format!(
                    "grep -n {flag} -e {} -- {}",
                    self.q(pattern),
                    self.q(abs_root)
                )
            } else {
                format!(
                    "grep -rn {flag} -e {} -- {}",
                    self.q(pattern),
                    self.q(abs_root)
                )
            }
        } else {
            let simple = if regex { "" } else { " -SimpleMatch" };
            if is_file {
                self.ps(&format!(
                    "Select-String{simple} -LiteralPath {} -Pattern {} | ForEach-Object {{ \"$($_.Path):$($_.LineNumber):$($_.Line)\" }}",
                    self.q(abs_root),
                    self.q(pattern)
                ))
            } else {
                self.ps(&format!(
                    "Get-ChildItem -Recurse -File -Force -LiteralPath {} | Select-String{simple} -Pattern {} | ForEach-Object {{ \"$($_.Path):$($_.LineNumber):$($_.Line)\" }}",
                    self.q(abs_root),
                    self.q(pattern)
                ))
            }
        }
    }

    /// Create the parent directory and truncate the temp file.
    fn trunc_cmd(&self, abs_tmp: &str, abs_dir: &str) -> String {
        if self.is_cmd() {
            return format!(
                "if not exist \"{abs_dir}\" mkdir \"{abs_dir}\" && echo -----BEGIN CERTIFICATE-----> \"{abs_tmp}\""
            );
        }
        if self.is_posix() {
            format!("mkdir -p -- {} && : > {}", self.q(abs_dir), self.q(abs_tmp))
        } else {
            self.ps(&format!(
                "[IO.Directory]::CreateDirectory({}) | Out-Null; [IO.File]::WriteAllBytes({},[byte[]]@())",
                self.q(abs_dir),
                self.q(abs_tmp)
            ))
        }
    }

    /// Append one base64 chunk to the temp file.
    fn append_cmd(&self, abs_tmp: &str, chunk_b64: &str) -> String {
        if self.is_cmd() {
            return format!("echo {chunk_b64} >> \"{abs_tmp}\"");
        }
        if self.is_posix() {
            let decoder = if self.is_macos() { "-D" } else { "-d" };
            format!(
                "printf %s {} | base64 {decoder} >> {}",
                self.q(chunk_b64),
                self.q(abs_tmp)
            )
        } else {
            self.ps(&format!(
                "[IO.File]::AppendAllBytes({},[Convert]::FromBase64String({}))",
                self.q(abs_tmp),
                self.q(chunk_b64)
            ))
        }
    }

    /// Decode the certutil envelope (cmd dialect write path).
    fn decode_cmd(&self, abs_tmp: &str, abs_out: &str) -> String {
        format!("certutil -decode \"{abs_tmp}\" \"{abs_out}\" >nul")
    }

    fn move_cmd(&self, abs_tmp: &str, abs_path: &str) -> String {
        if self.is_posix() {
            format!("mv -f {} {}", self.q(abs_tmp), self.q(abs_path))
        } else if self.is_cmd() {
            format!("move /Y \"{abs_tmp}\" \"{abs_path}\"")
        } else {
            self.ps(&format!(
                "Move-Item -Force -LiteralPath {} -Destination {}",
                self.q(abs_tmp),
                self.q(abs_path)
            ))
        }
    }
}

/// Lexically resolves `.`/`..` segments (string math only — the
/// daemon cannot touch the origin filesystem).
fn normalize_lexical(path: &str) -> String {
    let drive =
        path.len() >= 2 && path.as_bytes()[1] == b':' && path.as_bytes()[0].is_ascii_alphabetic();
    let rest = if drive { &path[2..] } else { path };
    let absolute = rest.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in rest.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if segment == ".." {
            if parts.last().is_some_and(|last| *last != "..") {
                parts.pop();
            } else if !absolute && !drive {
                parts.push(segment);
            }
        } else {
            parts.push(segment);
        }
    }
    let joined = parts.join("/");
    if drive {
        format!("{}/{joined}", &path[..2])
    } else if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Resolves a tool input path against the workspace root string:
/// absolute inputs pass through, relative ones join.
fn resolve_abs(workspace_root: &str, source: &str) -> String {
    let source = source.replace('\\', "/");
    let root = workspace_root.replace('\\', "/");
    let is_absolute = source.starts_with('/')
        || (source.len() >= 2
            && source.as_bytes()[1] == b':'
            && source.as_bytes()[0].is_ascii_alphabetic());
    let joined = if is_absolute {
        source
    } else {
        format!("{root}/{source}")
    };
    normalize_lexical(&joined)
}

/// Lexical classification of one already-normalized target string
/// against the trusted roots: `State` (the data directory) ahead of
/// every root, `Workspace` inside any root, else `Outside`.
fn lex_classify(
    target: &str,
    roots: &[String],
    data_dir: &str,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    let target = normalize_lexical(target);
    if target == data_dir || target.starts_with(&format!("{data_dir}/")) {
        return WorkspaceScope::State;
    }
    for root in roots {
        if target == root.as_str() || target.starts_with(&format!("{root}/")) {
            return WorkspaceScope::Workspace;
        }
    }
    WorkspaceScope::Outside
}

/// One command token's lexical claim on the origin, mirroring the
/// local classifier's token layer without touching either
/// filesystem: bare names claim nothing (the lexical limit — a
/// bare symlink name on the origin is invisible from here), `~`
/// claims outside (the origin's home is unknowable; the daemon's
/// home would be the wrong machine's), and the daemon-data
/// variables claim `State` (on the origin they name ITS state set).
fn lex_token_scope(
    token: &str,
    cwd: &str,
    roots: &[String],
    data_dir: &str,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    use crate::tools::execute_command::classify::strip_variable;
    let stripped = token.replace('`', "");
    let token = stripped.as_str();
    if token.is_empty() {
        return WorkspaceScope::Workspace;
    }
    if token.starts_with('~') {
        return WorkspaceScope::Outside;
    }
    if strip_variable(token, "$OPENBUTLER_DATA_DIR").is_some()
        || strip_variable(token, "%OPENBUTLER_DATA_DIR%").is_some()
    {
        return WorkspaceScope::State;
    }
    let joined = if let Some(rest) = strip_variable(token, "$PWD") {
        match rest {
            None => cwd.to_owned(),
            Some(rest) => resolve_abs(cwd, rest),
        }
    } else if let Some(rest) = strip_variable(token, "%CD%") {
        match rest {
            None => cwd.to_owned(),
            Some(rest) => resolve_abs(cwd, rest),
        }
    } else if token.starts_with('$') || token.starts_with('%') {
        return WorkspaceScope::Outside;
    } else if token.contains(['/', '\\']) || token == ".." {
        resolve_abs(cwd, token)
    } else {
        return WorkspaceScope::Workspace;
    };
    lex_classify(&joined, roots, data_dir)
}

/// The lexical twin of the local `command_scope`: cwd first, then
/// the `cd` chain, then the command text's own claims — same
/// regex layers and token walk, resolved against strings instead
/// of either filesystem. `State` propagates from every layer.
fn command_scope_remote(
    command: &str,
    cwd: &str,
    roots: &[String],
    data_dir: &str,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    use crate::tools::execute_command::classify::{quoted_path, segment_split, strip_variable};
    use crate::tools::execute_command::patterns::{
        cd_regex, install_regexes, path_patterns, piped_shell_regex, remote_regex, url_mask_regex,
    };
    use crate::tools::execute_command::tokens::path_tokens;

    let cwd_scope = lex_classify(cwd, roots, data_dir);
    if cwd_scope != WorkspaceScope::Workspace {
        return cwd_scope;
    }
    let mut effective = cwd.to_owned();
    for segment in segment_split(command) {
        let Some(captures) = cd_regex().captures(segment) else {
            continue;
        };
        let operation = captures[1].to_ascii_lowercase();
        if operation == "popd" || operation == "pop-location" {
            return WorkspaceScope::Outside;
        }
        let target = captures[2].trim().replace('`', "");
        let target = {
            let stripped = target
                .strip_prefix("--")
                .or_else(|| {
                    target
                        .strip_prefix("-path")
                        .or_else(|| target.strip_prefix("-literalpath"))
                })
                .map(str::trim_start)
                .unwrap_or(&target);
            stripped.to_owned()
        };
        if strip_variable(&target, "$OPENBUTLER_DATA_DIR").is_some()
            || strip_variable(&target, "%OPENBUTLER_DATA_DIR%").is_some()
        {
            return WorkspaceScope::State;
        }
        if target.is_empty() || target.contains(['$', '%', '~']) {
            return WorkspaceScope::Outside;
        }
        let target = if let Some(quoted) = quoted_path(&target) {
            quoted
        } else if target.contains(' ') {
            return WorkspaceScope::Outside;
        } else {
            target
        };
        effective = resolve_abs(&effective, &target);
        match lex_classify(&effective, roots, data_dir) {
            WorkspaceScope::Workspace => {}
            other => return other,
        }
    }
    for pattern in install_regexes() {
        if pattern.is_match(command) {
            return WorkspaceScope::Outside;
        }
    }
    if remote_regex().is_match(command) || piped_shell_regex().is_match(command) {
        return WorkspaceScope::Outside;
    }
    let stripped = command.replace('`', "");
    let text = url_mask_regex().replace_all(&stripped, " ");
    let mut answer = WorkspaceScope::Workspace;
    for pattern in path_patterns() {
        for captures in pattern.captures_iter(&text) {
            let Some(candidate) = captures.get(1) else {
                continue;
            };
            let candidate = candidate.as_str();
            let scope = if candidate.starts_with('~') {
                WorkspaceScope::Outside
            } else {
                lex_classify(&resolve_abs(cwd, candidate), roots, data_dir)
            };
            match scope {
                WorkspaceScope::Workspace => {}
                WorkspaceScope::State => return WorkspaceScope::State,
                _ => answer = WorkspaceScope::Outside,
            }
        }
    }
    for token in path_tokens(command) {
        let initial = lex_token_scope(&token, cwd, roots, data_dir);
        let scope = if effective != cwd {
            let moved = lex_token_scope(&token, &effective, roots, data_dir);
            if initial == WorkspaceScope::State || moved == WorkspaceScope::State {
                WorkspaceScope::State
            } else if initial != WorkspaceScope::Workspace {
                initial
            } else {
                moved
            }
        } else {
            initial
        };
        match scope {
            WorkspaceScope::Workspace => {}
            WorkspaceScope::State => return WorkspaceScope::State,
            _ => answer = WorkspaceScope::Outside,
        }
    }
    answer
}

/// The origin-side scope of one call, computed lexically: the
/// daemon classifies against the declared workspace root (and the
/// owner's trusted paths) without touching the origin filesystem.
/// `execute_command` runs the full lexical command walk (cwd, cd
/// chain, command-text tokens) so a `cd` out of the workspace or a
/// state path inside the text classifies exactly as it would
/// locally; the file tools classify their one target path.
pub fn remote_scope(
    definition_name: &str,
    context: &ToolCallContext,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    let root = normalize_lexical(
        &context
            .workspace_root
            .display()
            .to_string()
            .replace('\\', "/"),
    );
    let data_dir = normalize_lexical(&context.data_dir.display().to_string().replace('\\', "/"));
    let mut roots: Vec<String> = vec![root.clone()];
    for trusted in &context.trusted_paths {
        roots.push(normalize_lexical(&trusted.replace('\\', "/")));
    }
    if definition_name == "execute_command" {
        let cwd_source = context
            .input
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| root.clone());
        let cwd = resolve_abs(&root, &cwd_source);
        let command = context
            .input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        return command_scope_remote(command, &cwd, &roots, &data_dir);
    }
    let target_source = match definition_name {
        "file_read" | "file_write" | "file_edit" | "glob" | "grep" => context
            .input
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        _ => None,
    };
    let Some(source) = target_source else {
        return WorkspaceScope::Unknown;
    };
    let target = resolve_abs(&root, &source);
    lex_classify(&target, &roots, &data_dir)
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

/// The backend behind `RouteDecision::Remote`: decomposable tools
/// travel as commands on the origin's pump; daemon-world tools
/// keep their local implementation.
pub struct RemoteExecutorBackend {
    handle: OriginHandle,
    dialect: Dialect,
}

impl RemoteExecutorBackend {
    pub fn new(handle: OriginHandle) -> Self {
        let dialect = Dialect::from_handle(&handle);
        Self { handle, dialect }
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
        let job_id = format!("job-{}", uuid::Uuid::new_v4().simple());
        let run = JobRun {
            job_id: job_id.clone(),
            command,
            cwd: Some(cwd),
            workspace_root,
            timeout_seconds: timeout_seconds.max(1),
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

    async fn exec_shell(&self, ctx: &ToolCallContext) -> Value {
        let command = ctx
            .input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let root = self.root_of(&ctx.workspace_root);
        let cwd = match ctx.input.get("cwd").and_then(Value::as_str) {
            Some(cwd) if !cwd.is_empty() => resolve_abs(&root, cwd),
            _ => root.clone(),
        };
        match self.run_cmd(command, cwd, root, ctx.timeout_seconds).await {
            Ok(collected) => {
                let status = match collected.state.as_str() {
                    "finished" if collected.exit_code == Some(0) => "completed",
                    "finished" | "failed" | "cancelled" => "failed",
                    "timed_out" => "timed_out",
                    _ => "failed",
                };
                json!({
                    "status": status,
                    "exitCode": collected.exit_code,
                    "error": collected.error,
                    "stdout": collected.stdout,
                    "stderr": collected.stderr,
                    "truncated": collected.truncated,
                })
            }
            Err(value) => value,
        }
    }

    async fn exec_read(&self, ctx: &ToolCallContext) -> Value {
        let root = self.root_of(&ctx.workspace_root);
        let source = ctx
            .input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if source.is_empty() {
            return json!({ "status": "invalid", "error": "path must be a non-empty string." });
        }
        // The local reader's input validation, replicated.
        let offset = ctx.input.get("offset");
        let positive = |v: &Value| v.as_i64().is_some_and(|n| n >= 1);
        if offset.is_some_and(|value| !positive(value)) {
            return json!({ "status": "invalid", "error": "offset must be a positive 1-based line or entry number." });
        }
        let limit = ctx.input.get("limit");
        if limit.is_some_and(|value| !positive(value) || value.as_i64().unwrap_or(0) > 5000) {
            return json!({ "status": "invalid", "error": "limit must be between 1 and 5000." });
        }
        let character_offset = ctx.input.get("characterOffset");
        if character_offset.is_some_and(|value| value.as_i64().is_none_or(|n| n < 0)) {
            return json!({ "status": "invalid", "error": "characterOffset must be a non-negative Unicode code-point offset." });
        }

        let abs = resolve_abs(&root, &source);
        let path = std::path::PathBuf::from(&abs);
        let probe = match self.probe(&abs, &root).await {
            Ok(probe) => probe,
            Err(value) => return value,
        };
        match probe {
            None | Some(Probe::Missing) => json!({
                "status": "invalid",
                "path": clip_path(&path),
                "error": "path does not exist.",
            }),
            Some(Probe::Dir) => {
                if character_offset.is_some() {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(&path),
                        "error": "characterOffset applies only to text files.",
                    });
                }
                let collected = match self
                    .run_cmd(
                        self.dialect.list_names_cmd(&abs),
                        abs.clone(),
                        root.clone(),
                        60,
                    )
                    .await
                {
                    Ok(c) => c,
                    Err(value) => return value,
                };
                if !collected.ok() {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(&path),
                        "error": format!("The directory could not be read: {}", collected.failure_text()),
                    });
                }
                let mut names: Vec<String> = collected.stdout.lines().map(str::to_owned).collect();
                names.sort();
                let total = names.len();
                let offset_num = offset.and_then(Value::as_i64).unwrap_or(1).max(1) as usize;
                let limit_num = limit
                    .and_then(Value::as_i64)
                    .map(|v| v.clamp(1, 500) as usize)
                    .unwrap_or(500)
                    .min(500);
                if offset_num > total && total > 0 {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(&path),
                        "entryCount": total,
                        "error": "offset is beyond the end of the directory listing.",
                    });
                }
                let start = offset_num.saturating_sub(1).min(total);
                let end = start.saturating_add(limit_num).min(total);
                // Remote entries carry names only: type/size/mtime
                // statting stays a local-read affordance.
                let entries: Vec<Value> = names[start..end]
                    .iter()
                    .map(|name| {
                        json!({ "name": name, "type": "other", "sizeBytes": Value::Null, "mtime": Value::Null })
                    })
                    .collect();
                json!({
                    "status": "completed",
                    "path": clip_path(&path),
                    "offset": offset_num,
                    "limit": limit_num,
                    "entries": entries,
                    "totalEntries": total,
                    "truncated": start + entries.len() < total,
                })
            }
            Some(Probe::File(size)) => {
                if size > MAX_OTHER_MEDIA_BYTES as u64 {
                    return json!({
                        "status": "too_large",
                        "path": clip_path(&path),
                        "sizeBytes": size,
                        "maxBytes": MAX_OTHER_MEDIA_BYTES,
                    });
                }
                let bytes = match self.read_bytes(&abs, &root).await {
                    Ok(bytes) => bytes,
                    Err(value) => return value,
                };
                self.format_read(ctx, &path, bytes)
            }
        }
    }

    /// Shapes fetched bytes into the local reader's results:
    /// size gates, strict UTF-8, control gate, then the shared
    /// paging/search formatters.
    fn format_read(&self, ctx: &ToolCallContext, path: &std::path::Path, bytes: Vec<u8>) -> Value {
        if bytes.len() > MAX_TEXT_FILE_BYTES {
            return json!({
                "status": "too_large",
                "path": clip_path(path),
                "sizeBytes": bytes.len(),
                "maxBytes": MAX_TEXT_FILE_BYTES,
            });
        }
        let content = match String::from_utf8(bytes.clone()) {
            Ok(content) => content,
            Err(_) => {
                return json!({
                    "status": "unsupported",
                    "path": clip_path(path),
                    "error": "Only UTF-8 text files and supported images are supported.",
                });
            }
        };
        if has_binary_controls(&content) {
            return json!({
                "status": "unsupported",
                "path": clip_path(path),
                "error": "Binary or control-character files are not supported.",
            });
        }
        let sha256 = sha256_hex(&bytes);
        let size_bytes = bytes.len();
        match ctx
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            Some(pattern) => {
                if ctx.input.get("offset").is_some() || ctx.input.get("characterOffset").is_some() {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(path),
                        "error": "pattern returns its own window; do not combine it with offset or characterOffset.",
                    });
                }
                let context_lines = ctx
                    .input
                    .get("context")
                    .and_then(Value::as_i64)
                    .unwrap_or(3)
                    .clamp(0, 200);
                let requested_limit = ctx
                    .input
                    .get("limit")
                    .and_then(Value::as_i64)
                    .map(|v| v.clamp(1, 100) as usize)
                    .unwrap_or(100);
                crate::tools::file_read::search_content(
                    &content,
                    path,
                    size_bytes,
                    &sha256,
                    &pattern,
                    context_lines as usize,
                    ctx.input
                        .get("regex")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    ctx.input
                        .get("ignoreCase")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    requested_limit,
                )
            }
            None => crate::tools::file_read::read_lines(
                ctx,
                &content,
                path,
                size_bytes,
                &sha256,
                ctx.input.get("offset"),
                ctx.input.get("limit"),
            ),
        }
    }

    async fn exec_write(&self, ctx: &ToolCallContext) -> Value {
        let root = self.root_of(&ctx.workspace_root);
        let source = ctx
            .input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if source.is_empty() {
            return json!({ "status": "invalid", "error": "path must be a non-empty string." });
        }
        let Some(content) = ctx.input.get("content").and_then(Value::as_str) else {
            return json!({ "status": "invalid", "error": "content must be a string." });
        };
        let content = content.to_owned();
        let (size_bytes, sha256) = match validate_text_write(&content) {
            Ok(validated) => validated,
            Err(failure) => return failure,
        };
        let abs = resolve_abs(&root, &source);
        let path = std::path::PathBuf::from(&abs);
        // Previous content for integrity/diff, when the file is there.
        let probe = match self.probe(&abs, &root).await {
            Ok(probe) => probe,
            Err(value) => return value,
        };
        let existed = matches!(probe, Some(Probe::File(_)));
        let previous: Option<String> = if existed {
            match self.read_bytes(&abs, &root).await {
                Ok(bytes) if bytes.len() <= MAX_WRITE_BYTES => String::from_utf8(bytes).ok(),
                _ => None,
            }
        } else {
            None
        };
        let (errors, warnings) = inspect_integrity(previous.as_deref(), &content);
        if !errors.is_empty() {
            return json!({
                "status": "integrity",
                "path": clip_path(&path),
                "errors": errors,
                "error": "The write would damage the file; nothing was written.",
            });
        }
        if let Err(error) = self.write_bytes(&abs, content.as_bytes(), &root).await {
            return json!({
                "status": "failed",
                "path": clip_path(&path),
                "error": format!("The file could not be written: {error}"),
            });
        }
        let line_count = split_lines(&content).len();
        let mut result = json!({
            "status": "completed",
            "path": clip_path(&path),
            "sizeBytes": size_bytes,
            "sha256": sha256,
            "created": !existed,
            "lineCount": line_count,
        });
        match (&previous, existed) {
            (Some(previous), _) => {
                result["oldLineCount"] = json!(split_lines(previous).len());
                if let Some((added, removed)) = diff_stat(previous, &content) {
                    result["addedLines"] = json!(added);
                    result["removedLines"] = json!(removed);
                }
            }
            (None, false) => {
                result["addedLines"] = json!(line_count);
                result["removedLines"] = json!(0);
            }
            (None, true) => {}
        }
        if !warnings.is_empty() {
            result["integrityWarnings"] = json!(warnings);
        }
        result
    }

    async fn exec_edit(&self, ctx: &ToolCallContext) -> Value {
        let root = self.root_of(&ctx.workspace_root);
        let source = ctx
            .input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if source.is_empty() {
            return json!({ "status": "invalid", "error": "path must be a non-empty string." });
        }
        let abs = resolve_abs(&root, &source);
        let path = std::path::PathBuf::from(&abs);
        let probe = match self.probe(&abs, &root).await {
            Ok(probe) => probe,
            Err(value) => return value,
        };
        let size = match probe {
            Some(Probe::File(size)) => size,
            Some(Probe::Dir) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&path),
                    "error": "path must refer to a regular file.",
                });
            }
            _ => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&path),
                    "error": "file_edit needs an existing file; use file_write to create it.",
                });
            }
        };
        if size > MAX_WRITE_BYTES as u64 {
            return json!({
                "status": "too_large",
                "path": clip_path(&path),
                "sizeBytes": size,
                "maxBytes": MAX_WRITE_BYTES,
            });
        }
        let bytes = match self.read_bytes(&abs, &root).await {
            Ok(bytes) => bytes,
            Err(value) => return value,
        };
        let content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(_) => {
                return json!({
                    "status": "unsupported",
                    "path": clip_path(&path),
                    "error": "Only UTF-8 text files can be edited.",
                });
            }
        };
        if has_binary_controls(&content) {
            return json!({
                "status": "unsupported",
                "path": clip_path(&path),
                "error": "Only UTF-8 text files can be edited.",
            });
        }
        let (next, mode, details) =
            match crate::tools::file_edit::apply_edit_modes(&content, &ctx.input) {
                Ok(applied) => applied,
                Err(mut failure) => {
                    if failure.get("path").is_none() {
                        failure["path"] = json!(clip_path(&path));
                    }
                    return failure;
                }
            };
        let (size_bytes, sha256) = match validate_text_write(&next) {
            Ok(validated) => validated,
            Err(mut failure) => {
                if failure.get("path").is_none() {
                    failure["path"] = json!(clip_path(&path));
                }
                return failure;
            }
        };
        let (errors, warnings) = inspect_integrity(Some(&content), &next);
        if !errors.is_empty() {
            return json!({
                "status": "integrity",
                "path": clip_path(&path),
                "errors": errors,
                "error": "The edit would damage the file; nothing was written.",
            });
        }
        if let Err(error) = self.write_bytes(&abs, next.as_bytes(), &root).await {
            return json!({
                "status": "failed",
                "path": clip_path(&path),
                "error": format!("The file could not be written: {error}"),
            });
        }
        let mut result = json!({
            "status": "completed",
            "path": clip_path(&path),
            "mode": mode,
            "sizeBytes": size_bytes,
            "sha256": sha256,
            "oldLineCount": split_lines(&content).len(),
            "lineCount": split_lines(&next).len(),
        });
        if let Some(details) = details.as_object() {
            for (key, value) in details {
                result[key] = value.clone();
            }
        }
        if !warnings.is_empty() {
            result["integrityWarnings"] = json!(warnings);
        }
        if let Some((added, removed)) = diff_stat(&content, &next) {
            result["addedLines"] = json!(added);
            result["removedLines"] = json!(removed);
        }
        result
    }

    async fn exec_glob(&self, ctx: &ToolCallContext) -> Value {
        use crate::tools::file_search::{
            GLOB_DEFAULT_RESULTS, GLOB_MAX_RESULTS, GlobMatcher, MAX_FILES_SCANNED,
            SKIPPED_DIRECTORY_NAMES,
        };
        let root = self.root_of(&ctx.workspace_root);
        let pattern = ctx
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if pattern.is_empty() {
            return json!({ "status": "invalid", "error": "pattern must be a non-empty glob string." });
        }
        let limit = match ctx.input.get("max_results") {
            None => GLOB_DEFAULT_RESULTS,
            Some(raw) => match raw.as_i64() {
                Some(v) if v >= 1 && v <= GLOB_MAX_RESULTS as i64 => v as usize,
                _ => {
                    return json!({
                        "status": "invalid",
                        "error": format!("max_results must be between 1 and {GLOB_MAX_RESULTS}."),
                    });
                }
            },
        };
        let abs_root = match ctx.input.get("path").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => resolve_abs(&root, p),
            _ => root.clone(),
        };
        let root_path = std::path::PathBuf::from(&abs_root);
        match self.probe(&abs_root, &root).await {
            Ok(Some(Probe::Dir)) => {}
            Ok(Some(Probe::File(_))) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&root_path),
                    "error": "glob needs a directory to search.",
                });
            }
            Ok(_) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&root_path),
                    "error": "path does not exist.",
                });
            }
            Err(value) => return value,
        }
        let Some(matcher) = GlobMatcher::new(&pattern) else {
            return json!({ "status": "invalid", "error": "pattern must be a non-empty glob string." });
        };
        let collected = match self
            .run_cmd(
                self.dialect.list_files_cmd(&abs_root),
                abs_root.clone(),
                root.clone(),
                120,
            )
            .await
        {
            Ok(c) => c,
            Err(value) => return value,
        };
        if !collected.ok() {
            return json!({
                "status": "failed",
                "path": clip_path(&root_path),
                "error": format!("The file search stopped unexpectedly ({}).", collected.failure_text()),
            });
        }
        let mut files: Vec<String> = Vec::new();
        let mut scanned = 0usize;
        let mut truncated = false;
        for line in collected.stdout.lines() {
            scanned += 1;
            if scanned > MAX_FILES_SCANNED {
                truncated = true;
                break;
            }
            let abs = line.to_owned();
            let relative = abs
                .strip_prefix(&abs_root)
                .map(|rest| rest.trim_start_matches('/').to_owned())
                .unwrap_or_else(|| abs.clone());
            if relative
                .split('/')
                .any(|segment| SKIPPED_DIRECTORY_NAMES.contains(&segment))
            {
                continue;
            }
            if !matcher.matches(&relative) {
                continue;
            }
            files.push(clip_path(std::path::Path::new(&abs)));
            if files.len() >= limit {
                truncated = true;
                break;
            }
        }
        files.sort();
        json!({
            "status": "completed",
            "path": clip_path(&root_path),
            "pattern": pattern,
            "files": files,
            "count": files.len(),
            "scanned": scanned,
            "truncated": truncated,
        })
    }

    async fn exec_grep(&self, ctx: &ToolCallContext) -> Value {
        use crate::tools::file_search::{
            GREP_DEFAULT_RESULTS, GREP_MAX_RESULTS, MAX_MATCH_LINE_CHARS,
        };
        let root = self.root_of(&ctx.workspace_root);
        let pattern = ctx
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if pattern.is_empty() {
            return json!({ "status": "invalid", "error": "pattern must be a non-empty string." });
        }
        let limit = match ctx.input.get("max_results") {
            None => GREP_DEFAULT_RESULTS,
            Some(raw) => match raw.as_i64() {
                Some(v) if v >= 1 && v <= GREP_MAX_RESULTS as i64 => v as usize,
                _ => {
                    return json!({
                        "status": "invalid",
                        "error": format!("max_results must be between 1 and {GREP_MAX_RESULTS}."),
                    });
                }
            },
        };
        let use_regex = ctx
            .input
            .get("regex")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if use_regex && let Err(error) = regex::Regex::new(&pattern) {
            // The local tool answers its own invalid-regex sentence;
            // validate daemon-side so the shape matches exactly.
            return json!({ "status": "invalid", "error": format!("Invalid regular expression: {error}") });
        }
        let abs_root = match ctx.input.get("path").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => resolve_abs(&root, p),
            _ => root.clone(),
        };
        let root_path = std::path::PathBuf::from(&abs_root);
        let is_file = match self.probe(&abs_root, &root).await {
            Ok(Some(Probe::File(_))) => true,
            Ok(Some(Probe::Dir)) => false,
            Ok(_) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&root_path),
                    "error": "path does not exist.",
                });
            }
            Err(value) => return value,
        };
        let collected = match self
            .run_cmd(
                self.dialect
                    .search_cmd(&abs_root, is_file, &pattern, use_regex),
                abs_root.clone(),
                root.clone(),
                120,
            )
            .await
        {
            Ok(c) => c,
            Err(value) => return value,
        };
        // grep exits 1 when nothing matched — that is a completed
        // empty search, not a failure.
        if !collected.ok() && collected.exit_code != Some(1) {
            return json!({
                "status": "failed",
                "path": clip_path(&root_path),
                "error": format!("The file search stopped unexpectedly ({}).", collected.failure_text()),
            });
        }
        let mut matches: Vec<Value> = Vec::new();
        let mut seen_files: Vec<String> = Vec::new();
        let mut truncated = false;
        for line in collected.stdout.lines() {
            if line.starts_with("Binary file") {
                continue;
            }
            let Some((path, lineno, text)) = parse_grep_line(line) else {
                continue;
            };
            let text = if text.chars().count() > MAX_MATCH_LINE_CHARS {
                format!(
                    "{}…",
                    text.chars().take(MAX_MATCH_LINE_CHARS).collect::<String>()
                )
            } else {
                text.to_owned()
            };
            if !seen_files.contains(&path) {
                seen_files.push(path.clone());
            }
            matches.push(json!({
                "path": clip_path(std::path::Path::new(&path)),
                "line": lineno,
                "text": text,
            }));
            if matches.len() >= limit {
                truncated = true;
                break;
            }
        }
        let mut result = json!({
            "status": "completed",
            "path": clip_path(&root_path),
            "pattern": pattern,
            "matches": matches,
            "matchCount": matches.len(),
            "regex": use_regex,
            "filesSearched": seen_files.len(),
            "truncated": truncated,
        });
        if let Some(glob) = ctx
            .input
            .get("glob")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            result["glob"] = json!(glob);
        }
        result
    }
}

/// Parses one `path:line:text` search line (the line number is the
/// last numeric colon segment; Windows drives keep their colon).
fn parse_grep_line(line: &str) -> Option<(String, u64, &str)> {
    let mut idx = line.rfind(':')?;
    loop {
        let (head, tail) = line.split_at(idx);
        let after = &tail[1..];
        if let Some((path, lineno)) = head.rsplit_once(':')
            && let Ok(number) = lineno.parse::<u64>()
        {
            return Some((path.to_owned(), number, after));
        }
        idx = head.rfind(':')?;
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
                "execute_command" => backend.exec_shell(&ctx).await,
                "file_read" => backend.exec_read(&ctx).await,
                "file_write" => backend.exec_write(&ctx).await,
                "file_edit" => backend.exec_edit(&ctx).await,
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
        }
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

    fn fake_handle() -> (OriginHandle, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            OriginHandle {
                to_origin: tx,
                pending: Arc::new(Mutex::new(std::collections::HashMap::new())),
                outputs: Arc::new(Mutex::new(std::collections::HashMap::new())),
                shell: "posix".to_owned(),
                platform: "linux-x86_64".to_owned(),
                sandbox: "bwrap".to_owned(),
            },
            rx,
        )
    }

    /// Regression (security hunt): a flooding origin must not grow
    /// the daemon's accumulated output without bound.
    #[tokio::test]
    async fn a_flooding_origin_cannot_grow_output_past_the_cap() {
        let (handle, mut to_origin_rx) = fake_handle();
        let backend = RemoteExecutorBackend::new(handle.clone());
        let pump_handle = handle.clone();
        let pump = tokio::spawn(async move {
            let bytes = to_origin_rx.recv().await.expect("run frame");
            let frame: DaemonRequest =
                serde_json::from_slice(bytes.strip_suffix(b"\n").unwrap_or(&bytes))
                    .expect("run parses");
            assert_eq!(frame.action, JOB_RUN);
            let job_id = frame.payload["jobId"].as_str().expect("job id").to_owned();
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
                boundary: None,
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

    #[test]
    fn quoting_is_dialect_exact() {
        let posix = Dialect {
            shell: "posix".to_owned(),
            platform: "linux-x86_64".to_owned(),
        };
        assert_eq!(posix.q("a'b"), "'a'\\''b'");
        let ps = Dialect {
            shell: "powershell".to_owned(),
            platform: "windows-x86_64".to_owned(),
        };
        assert_eq!(ps.q("a'b"), "'a''b'");
    }

    #[test]
    fn lexical_resolution_normalizes_dots() {
        assert_eq!(resolve_abs("/ws", "a/../b.txt"), "/ws/b.txt");
        assert_eq!(resolve_abs("/ws", "/etc/passwd"), "/etc/passwd");
        assert_eq!(resolve_abs("C:/ws", "x.txt"), "C:/ws/x.txt");
    }

    #[test]
    fn cmd_dialect_generates_pure_cmd_commands() {
        let dialect = Dialect {
            shell: "cmd".to_owned(),
            platform: "windows-x86_64".to_owned(),
        };
        let probe = dialect.probe_cmd("C:/ws/file.txt");
        assert!(probe.contains("if exist"), "{probe}");
        assert!(probe.contains("%~zF"), "{probe}");
        assert!(!probe.contains("powershell"), "{probe}");
        let read = dialect.read_b64_cmd("C:/ws/file.txt");
        assert!(read.contains("certutil -encode"), "{read}");
        let trunc = dialect.trunc_cmd("C:/ws/f.ob-tmp", "C:/ws");
        assert!(trunc.contains("BEGIN CERTIFICATE"), "{trunc}");
        assert!(!trunc.to_lowercase().contains("powershell"), "{trunc}");
        let append = dialect.append_cmd("C:/ws/f.ob-tmp", "aGk=");
        assert!(append.starts_with("echo aGk= >>"), "{append}");
        let decode = dialect.decode_cmd("C:/ws/f.ob-tmp", "C:/ws/f.ob-dec");
        assert!(decode.contains("certutil -decode"), "{decode}");
        assert!(
            dialect
                .list_files_cmd("C:/ws")
                .starts_with("dir /s /b /a-d")
        );
        assert!(dialect.list_names_cmd("C:/ws").starts_with("dir /b /a"));
        let search = dialect.search_cmd("C:/ws", false, "needle", true);
        assert!(search.starts_with("findstr /s /n"), "{search}");
    }

    #[test]
    fn grep_lines_parse_windows_drives() {
        let (path, line, text) = parse_grep_line(r"C:\ws\a.txt:12:hello: world").expect("parses");
        assert_eq!(path, r"C:\ws\a.txt");
        assert_eq!(line, 12);
        assert_eq!(text, "hello: world");
    }
}
