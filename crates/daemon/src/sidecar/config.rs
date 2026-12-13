//! Door configuration: lanes, spawn config and refusal wording.

use std::path::PathBuf;
use std::time::Duration;

/// Which lane a call belongs to: interactive work jumps queued
/// background work, and background work can never hold every slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
/// Which lane a command belongs to (call vs control).
pub enum Lane {
    Background,
    Interactive,
}

/// Everything the door needs to exist. Testable timings; production
/// values come from the daemon's configuration when that lands.
#[derive(Debug, Clone)]
/// How to spawn the Node sidecar (binary, args, env, node options).
pub struct DoorConfig {
    /// The Node executable (`node` next to the packaged runtime in
    /// production).
    pub node_program: PathBuf,
    /// Extra node flags before the script path — the production heap
    /// belt (`--max-old-space-size=64`) lives here so every measurement
    /// runs the spawn profile production will use.
    pub node_args: Vec<String>,
    /// The sidecar entry script.
    pub script: PathBuf,
    /// The fake-sidecar behavior selector (test only; empty in
    /// production).
    pub mode: String,
    /// Providers the fake sidecar reports (test only; empty in
    /// production).
    pub providers: Option<Vec<String>>,
    /// Receipt log for the fake sidecar (test only).
    pub log_file: Option<PathBuf>,
    /// Extra environment for the child, on top of the minimal base.
    pub env: Vec<(String, String)>,
    pub spawn_timeout: Duration,
    pub idle_kill: Duration,
    pub queue_max_wait: Duration,
    /// Silence before the first routed event counts against the
    /// call. Any event (text, reasoning, tool, usage) resets it
    /// via `note_event`; long provider-side thinking that emits
    /// nothing is bounded only by this window.
    pub first_event_timeout: Duration,
    /// Silence between routed events counts against the call; any
    /// single event resets the window. A call streaming steadily
    /// never trips it, however long it runs in total.
    pub inter_event_timeout: Duration,
    pub concurrency: usize,
    pub line_cap: usize,
}

impl DoorConfig {
    pub(super) fn child_env(&self) -> Vec<(String, String)> {
        let mut env = self.env.clone();
        if !self.mode.is_empty() {
            env.push(("FAKE_MODE".to_owned(), self.mode.clone()));
        }
        if let Some(providers) = &self.providers {
            env.push((
                "FAKE_PROVIDERS".to_owned(),
                serde_json::to_string(providers).unwrap_or_else(|_| "[]".to_owned()),
            ));
        }
        if let Some(log) = &self.log_file {
            env.push(("FAKE_LOG".to_owned(), log.display().to_string()));
        }
        env
    }
}

/// The stderr tail as a suffix, when the child left one.
pub(super) fn stderr_suffix(detail: &Option<String>) -> String {
    match detail {
        Some(text) => format!(" (stderr: {text})"),
        None => String::new(),
    }
}

/// The refusal a caller reads for a provider the door will not run: an
/// empty name means nothing was chosen yet, a named one that this host
/// cannot serve it. The door's own contract is
/// the rule: name what happened, never the internal mechanism.
pub(super) fn provider_error(provider: &str) -> String {
    if provider.is_empty() {
        "No model is configured for this session yet - add a provider and choose a model for this session."
            .to_owned()
    } else {
        format!(
            "This host cannot serve the `{provider}` provider - check the provider configuration."
        )
    }
}
