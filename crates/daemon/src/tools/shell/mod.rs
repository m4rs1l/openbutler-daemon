//! `shell`: validation, workspace scope, and the shell run.
//!
//! Sources: legacy `src/tools/execute-command.ts` (read 2026-11-17),
//! `src/workspace-scope.ts`, `src/tool-output.ts`, `src/tools/shell.ts`.
//!
//! The pipeline stages around this function (approval, ledger, redaction)
//! are the registry's job and land with the batch loop; this module is
//! the tool itself: what may run, where, and what comes back.

mod child_output;
pub mod classify;
pub mod patterns;
pub mod resolve;
mod spawn;
pub(crate) mod tokens;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;

use crate::tool_call::{DEFAULT_TOOL_TIMEOUT_SECONDS, MAX_TOOL_TIMEOUT_SECONDS};
use crate::tool_runtime::workspace_scope::WorkspaceScope;

use spawn::run_shell;

const MAX_COMMAND_CHARS: usize = 10_000;

/// Everything the tool reads from its caller: the turn's scope and the
/// configured shell, injected so tests never touch the host settings.
#[derive(Debug, Clone)]
/// Everything the tool reads from its caller (scope, shell, paths).
pub struct ShellEnvironment {
    pub workspace_root: PathBuf,
    pub scratch_root: PathBuf,
    pub command_shell: Option<String>,
    pub session_id: Option<String>,
    pub data_dir: PathBuf,
    /// The turn's stop flag: a running command polls it and is killed the
    /// moment the owner stops the turn, instead of waiting out the timeout.
    pub stop: Option<Arc<AtomicBool>>,
    /// Live output forwarding (the kernel's publish sink for this
    /// call); `None` for scope-only probes and direct callers.
    pub output_sink: Option<Arc<dyn crate::tool_call::OutputSink>>,
    /// The effective sandbox axis for this call (the session's
    /// resolved `sandboxMode`): spawn picks the wrap from it —
    /// workspace-write wraps as probed, danger-full-access spawns
    /// plain, read-only binds the workspace read-only where the
    /// backend supports it.
    pub sandbox_mode: crate::settings::SandboxMode,
}

/// Whether the owner has asked the running turn to stop.
fn stop_requested(stop: Option<&Arc<AtomicBool>>) -> bool {
    stop.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// `execute` for `shell`: never throws — every refusal is a
/// status object the model reads, exactly like the source.
pub fn run(
    input: &Value,
    env: &ShellEnvironment,
    target: Option<&Path>,
    timeout_seconds: Option<u64>,
) -> Value {
    let Some(raw) = input.get("command") else {
        return invalid("command must be a string.");
    };
    let Some(raw) = raw.as_str() else {
        return invalid("command must be a string.");
    };
    let command = raw.trim().replace("\r\n", "\n");
    if command.is_empty()
        || command.encode_utf16().count() > MAX_COMMAND_CHARS
        || command.chars().any(is_control_rejected)
    {
        return invalid("command must be 1-10000 characters and contain no control characters.");
    }
    let target = match target {
        Some(target) => target.to_path_buf(),
        None => resolve_command_directory(input.get("cwd"), &env.workspace_root),
    };
    // Execution-time refusals (spec: self-protected enforcement point 4):
    // full access never reaches a state path. The guard runs the full
    // command scope — cd chains (canonicalized per step), path patterns
    // and token classification against the effective directory — so a
    // `cd` through a junction and a bare read there refuse exactly like
    // the gate would classify them. Outside stays runnable: full access
    // is the owner's standing answer for everything but the state set.
    if let Err(message) = crate::self_protected::refuse_state_path_in(&env.data_dir, &target) {
        return json!({ "status": "error", "error": message });
    }
    if command_scope(&command, &target, env) == WorkspaceScope::State {
        return json!({ "status": "error", "error": crate::self_protected::REFUSAL });
    }
    let timeout = timeout_seconds
        .filter(|seconds| (1..=MAX_TOOL_TIMEOUT_SECONDS).contains(seconds))
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECONDS);
    run_shell(&command, &target, env, Duration::from_secs(timeout))
}

/// Legacy control-character class: tab, newline and CR survive, the rest
/// of C0 plus DEL never reaches a shell.
fn is_control_rejected(ch: char) -> bool {
    let code = ch as u32;
    code <= 0x08 || (0x0B..=0x1F).contains(&code) || code == 0x7F
}

fn invalid(message: &str) -> Value {
    json!({ "status": "invalid", "error": message })
}

/// `resolveCommandDirectory`: relative paths resolve from the session
/// workspace, then canonicalised through existing parents. The catalog's
/// scope and execute hooks both resolve their target through it.
pub fn resolve_command_directory(value: Option<&Value>, workspace_root: &Path) -> PathBuf {
    let requested = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.to_path_buf());
    let absolute = if requested.is_absolute() {
        requested
    } else {
        workspace_root.join(requested)
    };
    std::fs::canonicalize(&absolute).unwrap_or(absolute)
}

// --- the shell run ----------------------------------------------------------

/// Removes terminal escape sequences and control bytes — the one rule
/// for what the model may see. Kept public as a pure function so the
/// cleaning is tested without a shell.
pub fn clean_output(raw: &str) -> String {
    static OSC: OnceLock<Regex> = OnceLock::new();
    static CSI: OnceLock<Regex> = OnceLock::new();
    static FE: OnceLock<Regex> = OnceLock::new();
    let osc = OSC.get_or_init(|| patterns::regex(r"\x1b\][^\x07]*(?:\x07|\x1b\\)"));
    let csi = CSI.get_or_init(|| patterns::regex(r"\x1b\[[0-?]*[ -/]*[@-~]"));
    let fe = FE.get_or_init(|| patterns::regex(r"\x1b[@-_]"));
    let cleaned = osc.replace_all(raw, "");
    let cleaned = csi.replace_all(&cleaned, "");
    let cleaned = fe.replace_all(&cleaned, "");
    cleaned
        .chars()
        .filter(|ch| {
            let code = *ch as u32;
            !(code <= 0x08
                || (0x0B..=0x0C).contains(&code)
                || (0x0E..=0x1F).contains(&code)
                || code == 0x7F)
        })
        .collect()
}

pub use classify::{command_scope, outside_candidates};

#[cfg(test)]
mod spawn_guard_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn the_spawn_refuses_a_state_cwd_even_if_the_resolver_lagged() {
        let dir = std::env::temp_dir().join(format!(
            "ob-test-spawn-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let env = ShellEnvironment {
            workspace_root: dir.clone(),
            scratch_root: dir.join("scratch"),
            command_shell: None,
            session_id: None,
            data_dir: dir.clone(),
            stop: None,
            output_sink: None,
            sandbox_mode: crate::settings::SandboxMode::WorkspaceWrite,
        };
        // Bypass every resolver: the spawn gets the state directory
        // itself as its cwd (defence in depth, enforcement point 6).
        let value = run_shell("echo should-not-run", &dir, &env, Duration::from_secs(5));
        assert_eq!(value["status"], "error", "{value}");
        assert_eq!(value["error"], crate::self_protected::REFUSAL, "{value}");
        assert!(
            !value["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("should-not-run"),
            "no process ever started"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sink temporal pin for the plain spawn: the first line
    /// reaches the sink while the command still sleeps between
    /// its writes — streaming proven by arrival order, not by
    /// post-hoc draining.
    #[test]
    fn output_chunks_reach_the_sink_while_the_command_runs() {
        use std::sync::Mutex;
        use std::time::Instant;

        #[derive(Debug, Default)]
        struct RecordingSink {
            seen: Arc<Mutex<Vec<(Instant, String)>>>,
        }
        impl crate::tool_call::OutputSink for RecordingSink {
            fn on_output(&self, text: &str) {
                self.seen
                    .lock()
                    .unwrap()
                    .push((Instant::now(), text.to_owned()));
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "ob-test-spawn-sink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let sink = Arc::new(RecordingSink::default());
        // The data directory sits beside the workspace, never inside
        // it: a root may never overlap the state set.
        let data_dir = dir.parent().expect("parent").join(format!(
            "{}-data",
            dir.file_name().expect("name").to_string_lossy()
        ));
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let env = ShellEnvironment {
            workspace_root: dir.clone(),
            scratch_root: dir.join("scratch"),
            command_shell: None,
            session_id: None,
            data_dir: data_dir.clone(),
            stop: None,
            output_sink: Some(sink.clone()),
            sandbox_mode: crate::settings::SandboxMode::WorkspaceWrite,
        };
        let started = Instant::now();
        let value = run_shell(
            "node -e \"process.stdout.write('first-line\\n'); setTimeout(()=>process.stdout.write('second-line\\n'), 3000)\"",
            &dir,
            &env,
            Duration::from_secs(30),
        );
        assert_eq!(value["status"], "completed", "{value}");
        let seen = sink.seen.lock().unwrap();
        let first = seen
            .iter()
            .find(|(_, text)| text.contains("first-line"))
            .expect("first chunk streamed");
        let second = seen
            .iter()
            .find(|(_, text)| text.contains("second-line"))
            .expect("second chunk streamed");
        assert!(
            first.0 < started + Duration::from_millis(2500),
            "first chunk arrived during the run, not after it: {:?}",
            first.0 - started
        );
        assert!(
            second.0 > first.0 + Duration::from_secs(2),
            "chunks keep arrival order across the sleep"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
