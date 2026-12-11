//! The shared tool pipeline: the one path every native tool call takes —
//! gate, denial contract, ledger write-ahead, execution, and result
//! bounding. One definition per tool (`ToolDefinition`), one sequence for
//! all of them (`run_tool_call`); adding a tool never edits this file.
//!
//! Sources: legacy `src/tools/registry.ts` — `stopped` (L237),
//! `failClosed` (L286), `proposed` (L303), scope (L310), `autoApproved`
//! (L336), `gateReason` (L349), denials (L366-381), `approved`/`started`
//! (L417), catch (L461-497), `toolOutcome` (L650), `truncatedResult`
//! (L676); `src/tools/timeout.ts` (field, limits, schema injection).
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use openbutler_protocol::session::ExecutionHost;
use serde_json::{Value, json};

use crate::ledger::{LedgerWriter, ToolActionState, ToolActionUpdate};
use crate::settings::ApprovalMode;
use crate::state::slice_utf16;
use crate::tool_runtime::tool_output::{ToolOutputWriter, tool_output_notice, tool_output_root_in};
use crate::tool_runtime::workspace_scope::WorkspaceScope;

/// Host control metadata: stripped before execution — a host option is never
/// a tool or server argument (timeout.ts L1).
pub const TOOL_TIMEOUT_FIELD: &str = "_timeoutSeconds";
/// The default tool timeout when settings carries none (source: 60 s).
pub const DEFAULT_TOOL_TIMEOUT_SECONDS: u64 = 60;
/// The hard ceiling every tool timeout is clamped to (source: 500 s).
pub const MAX_TOOL_TIMEOUT_SECONDS: u64 = 500;
/// The model-facing inline budget for one tool result (registry L454).
pub const MAX_TOOL_RESULT_CHARS: usize = 16_000;

/// One tool execution, as a future: a tool may await (the `question`
/// tool queues and waits for the owner), so `execute` is a boxed future
/// rather than a plain call.
pub type ToolFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>;

/// The call's host: the workspace host by default; the input may
/// override only toward `container`, never back out of one. The key is
/// host-owned and is stripped from the input like the timeout field.
fn resolve_host(input: &Value, workspace_host: ExecutionHost) -> Result<ExecutionHost, String> {
    match input.get("host") {
        None => Ok(workspace_host),
        Some(value) => {
            let requested = match value.as_str() {
                Some("client") => ExecutionHost::Client,
                Some("container") => ExecutionHost::Container,
                _ => return Err(r#"host must be "client" or "container"."#.to_owned()),
            };
            if workspace_host == ExecutionHost::Container && requested == ExecutionHost::Client {
                return Err("A container workspace cannot run on the client host.".to_owned());
            }
            Ok(requested)
        }
    }
}

/// The answer a queued question resolves to: `None` when dismissed
/// (the owner's stop). The tool shapes its own result from it; the
/// channel only transports the answer.
pub type AskFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>;

/// The question channel a tool may hold (the `question` tool's ask).
/// The host wires the runner in; a context without it answers with the
/// source's `unavailable` shape.
pub trait AskPort: Send + Sync + std::fmt::Debug {
    /// Queues the question and waits for the answer — `None` when the
    /// question was dismissed (the owner's stop).
    fn ask(&self, text: String, options: Option<Vec<String>>) -> AskFuture;
}

/// Everything a tool needs, owned by the host: the validated input (the
/// timeout field already removed), the policy in force, and the paths.
#[derive(Debug, Clone)]
/// What one tool call runs with: ids, arguments, timeout and the
/// approval decision — assembled before the gate, never after.
pub struct ToolCallContext {
    pub input: Value,
    pub timeout_seconds: u64,
    pub approval_mode: ApprovalMode,
    pub workspace_root: PathBuf,
    /// Where this call executes: the session workspace's host by
    /// default, overridable only toward `container` (validated when the
    /// context is built from model input).
    pub host: ExecutionHost,
    pub scratch_root: PathBuf,
    pub data_dir: PathBuf,
    pub session_id: String,
    /// The account this call runs for: the container backend resolves
    /// the account's own sandbox from it. Empty for local calls with no
    /// signed-in owner (the machine's own sessions).
    pub account_id: String,
    /// Whether the account is unrestricted for session visibility
    /// (the machine identity or a `sessions.any` holder), resolved
    /// once by the turn loop from the account store — the tool layer
    /// reads this snapshot instead of re-looking the account up per
    /// call. Empty account stays unrestricted regardless.
    pub sessions_unrestricted: bool,
    /// The machine this workspace's files live on — the record's
    /// origin, empty when the session has no record. The router reads
    /// it together with `local_ok` to pick the backend.
    pub origin: String,
    /// Whether the workspace record may execute on this daemon machine
    /// (its creation provenance): stamped only by a machine-local
    /// connection, or grandfathered for pre-existing same-machine
    /// records. The router takes the local branch only on this fact —
    /// never on the origin string alone.
    pub local_ok: bool,
    /// The outside whitelist (settings `trustedPaths`): paths an
    /// outside command may touch without asking. The exception list
    /// only - it never turns a refusal into a run.
    pub trusted_paths: Vec<String>,
    /// Whether this machine probes a real OS-native boundary (bwrap /
    /// Seatbelt / MXC): resolved once from the spawner's own probe at
    /// construction (`new`/`with_ask`), never a recorded install fact.
    /// The gate reads this snapshot; tests override it explicitly.
    pub native_boundary: bool,
    pub command_shell: Option<String>,
    /// The question channel when a runner drives this call; `None` for
    /// callers with no interactive owner (the source's `ask ===
    /// undefined` path, question.ts L56).
    pub ask: Option<Arc<dyn AskPort>>,
    /// The turn's stop flag when a runner drives this call: a tool that
    /// blocks (a command) reads it and unwinds instead of waiting out its
    /// own timeout. `None` for callers with no owner who could stop it.
    pub stop: Option<Arc<AtomicBool>>,
}

impl ToolCallContext {
    #[allow(clippy::too_many_arguments)]
    /// Builds a context from model arguments, extracting the host's timeout
    /// field. An invalid value fails closed with the source sentence
    /// (timeout.ts L13-18); a valid one never reaches the tool.
    pub fn new(
        input: Value,
        approval_mode: ApprovalMode,
        workspace_root: PathBuf,
        workspace_host: ExecutionHost,
        scratch_root: PathBuf,
        data_dir: PathBuf,
        session_id: String,
        command_shell: Option<String>,
    ) -> Result<Self, String> {
        Self::with_ask(
            input,
            approval_mode,
            workspace_root,
            workspace_host,
            scratch_root,
            data_dir,
            session_id,
            command_shell,
            None,
        )
    }

    /// The same construction with a question channel (the batch loop
    /// wires the runner in; `new` stays the no-channel shape tests use).
    #[allow(clippy::too_many_arguments)]
    /// Derives a context carrying the question port (the ask tool awaits
    /// through it).
    pub fn with_ask(
        input: Value,
        approval_mode: ApprovalMode,
        workspace_root: PathBuf,
        workspace_host: ExecutionHost,
        scratch_root: PathBuf,
        data_dir: PathBuf,
        session_id: String,
        command_shell: Option<String>,
        ask: Option<Arc<dyn AskPort>>,
    ) -> Result<Self, String> {
        let timeout_seconds = tool_timeout_seconds(input.get(TOOL_TIMEOUT_FIELD))?;
        let host = resolve_host(&input, workspace_host)?;
        let mut input = input;
        if let Some(object) = input.as_object_mut() {
            object.remove(TOOL_TIMEOUT_FIELD);
            object.remove("host");
        }
        Ok(Self {
            input,
            timeout_seconds,
            approval_mode,
            workspace_root,
            host,
            scratch_root,
            data_dir,
            session_id,
            account_id: String::new(),
            sessions_unrestricted: false,
            origin: String::new(),
            local_ok: false,
            trusted_paths: Vec::new(),
            native_boundary: crate::sandbox::native::NativeSandbox::detect().has_boundary(),
            command_shell,
            ask,
            stop: None,
        })
    }

    /// The outside whitelist for this call (the turn's settings copy).
    pub fn with_trusted_paths(mut self, trusted_paths: Vec<String>) -> Self {
        self.trusted_paths = trusted_paths;
        self
    }

    /// Overrides the probed native-boundary snapshot (tests pin the
    /// gate's bounded/unbounded arms without depending on the machine
    /// they run on).
    pub fn with_native_boundary(mut self, native_boundary: bool) -> Self {
        self.native_boundary = native_boundary;
        self
    }

    /// The signed-in owner's account for this call: the container
    /// backend resolves that account's own sandbox from it. Local calls
    /// without an owner keep the empty default from `new`.
    pub fn with_account(mut self, account_id: impl Into<String>) -> Self {
        self.account_id = account_id.into();
        self
    }

    /// Whether the signed-in owner is unrestricted for session
    /// visibility (see the field): set by the turn loop alongside
    /// `with_account`, resolved there once per turn.
    pub fn with_sessions_unrestricted(mut self, unrestricted: bool) -> Self {
        self.sessions_unrestricted = unrestricted;
        self
    }

    /// The workspace record's origin machine for this call: the router
    /// reads it to pick the backend (a subscribed remote pump versus
    /// the local one). No record keeps the empty default from `new`.
    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = origin.into();
        self
    }

    /// The workspace record's local-execution provenance for this
    /// call: only a record stamped by a machine-local connection (or
    /// grandfathered same-machine rows) carries true.
    pub fn with_local_ok(mut self, local_ok: bool) -> Self {
        self.local_ok = local_ok;
        self
    }

    /// Carries the turn's stop flag (the batch loop's runner wires it in):
    /// a blocking tool reads it and unwinds instead of waiting out its own
    /// timeout. The flag is left set for the runner to consume.
    pub fn with_stop(mut self, stop: Option<Arc<AtomicBool>>) -> Self {
        self.stop = stop;
        self
    }
}

/// `toolTimeoutSeconds`: absent means the default; anything that is not a
/// safe integer inside 1-500 is refused (timeout.ts L13-18). `null` is
/// refused too — JS `Number.isSafeInteger(null)` is false, no coercion.
pub fn tool_timeout_seconds(value: Option<&Value>) -> Result<u64, String> {
    let Some(value) = value else {
        return Ok(DEFAULT_TOOL_TIMEOUT_SECONDS);
    };
    let seconds = value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|number| u64::try_from(number).ok()))
        .or_else(|| {
            value
                .as_f64()
                .filter(|number| {
                    number.fract() == 0.0
                        && (1.0..=MAX_TOOL_TIMEOUT_SECONDS as f64).contains(number)
                })
                .map(|number| number as u64)
        });
    match seconds {
        Some(seconds) if (1..=MAX_TOOL_TIMEOUT_SECONDS).contains(&seconds) => Ok(seconds),
        _ => Err(format!(
            "{TOOL_TIMEOUT_FIELD} must be an integer from 1 to {MAX_TOOL_TIMEOUT_SECONDS} seconds."
        )),
    }
}

/// One native tool. `scope` and `execute` are plain functions — the
/// definition carries no state, so tools are values, not closures.
#[derive(Clone)]
/// One registered tool: identity, input schema, effect declaration,
/// and the executor. Values, not services — the registry holds these.
pub struct ToolDefinition {
    pub provider_id: &'static str,
    pub name: &'static str,
    pub description: String,
    pub parameters: Value,
    /// The effect declaration as its exact wire string (the registry's
    /// `JSON.stringify(effect)` is order-sensitive byte-for-byte), with
    /// `effect()` for the ledger's structured copy.
    pub effect_json: &'static str,
    /// The inline result budget for this tool: the pipeline default, or a
    /// larger one when the tool pages its own output (`file_read`).
    pub max_result_chars: usize,
    pub scope: fn(&ToolCallContext) -> WorkspaceScope,
    /// Runs the tool: a future, because a tool may await (the `question`
    /// tool queues for the owner). The context is cloned into the box —
    /// the future is `'static` and the caller never holds a borrow.
    pub execute: fn(&ToolCallContext) -> ToolFuture,
}

impl ToolDefinition {
    /// The tool's effect as the sidecar sees it (denotation JSON).
    pub fn effect(&self) -> Value {
        serde_json::from_str(self.effect_json).unwrap_or_else(|error| {
            panic!("catalog effect declarations must be valid JSON: {error}")
        })
    }

    /// The registry's model-tool identity: `providerId/name` (registry L546).
    pub fn identity(&self) -> String {
        format!("{}/{}", self.provider_id, self.name)
    }
}

/// Why the gate is asking the owner. A typed value, not a string: the review
/// path keys off `ManualReview`, and a typo in a literal would silently skip
/// the reviewer instead of failing to compile. The spelling is the source's
/// (registry L349).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateReason {
    OutsideWorkspace,
    UnknownScope,
    ManualReview,
}

impl GateReason {
    /// The source's spelling, for the approval request the owner reads.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OutsideWorkspace => "outside-workspace",
            Self::UnknownScope => "unknown-scope",
            Self::ManualReview => "manual-review",
        }
    }
}

/// The gate's verdict before anything runs: allow, or the reason it asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    AutoApproved,
    NeedsApproval {
        gate_reason: GateReason,
    },
    /// The call is refused outright — no prompt, no policy, no run.
    /// The state set answers this way: it is not approvable.
    Refused {
        message: String,
    },
}

/// What the approval channel answered. Auto-approval passes `Approved`
/// without consulting any channel.
#[derive(Debug, Clone, PartialEq, Eq)]
/// What an approval resolves to: approved, denied, or timed out.
pub enum ApprovalOutcome {
    Approved,
    Declined,
    AutoReviewDenied { reason: String },
    TimedOut { seconds: u64 },
}

/// The gate. `full-access` runs everything without consulting scope at all
/// (the source computed scope only for workspace/auto-review, L312);
/// `workspace` auto-approves exactly the in-workspace calls (L341) and asks for
/// the rest — with one bound exception: `execute_command` auto-approves only
/// where a real boundary confines the spawn (see `assess_scoped`);
/// `auto-review` adds the prover in `crate::auto_review` on top of the
/// same scope answer, so it can only ever be stricter than `workspace`.
pub fn assess(definition: &ToolDefinition, context: &ToolCallContext) -> GateDecision {
    // Full-access never consults scope — the hook must not run for it
    // (the source computes scope only for workspace/auto-review), so
    // the scope answer is built lazily, on the paths that need it.
    if context.approval_mode == ApprovalMode::FullAccess {
        return GateDecision::AutoApproved;
    }
    assess_scoped(definition, context, (definition.scope)(context))
}

/// The gate over an already-known scope: the origin's classify answer
/// for a remote call, or the definition's own hook through [`assess`]
/// (spec: remote client executor, faz8a task 5).
pub fn assess_scoped(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
) -> GateDecision {
    assess_scoped_inner(definition, context, scope, true)
}

fn assess_scoped_inner(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
    local_execution: bool,
) -> GateDecision {
    // `execute_command` is the one tool whose effect text alone cannot
    // prove: shell grammar and interpreter code can reach past any
    // literal path the classifier saw. Its in-workspace auto-approval
    // therefore stands only where a real boundary confines the spawn
    // (a native layer on this host, or the container backend); without
    // one the owner decides, in either scoped mode. Full-access is the
    // owner's explicit opt-out and keeps its meaning. A routed call
    // spawns on its origin machine, whose boundary is the origin's own
    // fact — the daemon's marker describes this host only, so the
    // requirement applies to local execution (`local_execution`).
    if local_execution
        && scope == WorkspaceScope::Workspace
        && definition.name == "execute_command"
        && context.approval_mode != ApprovalMode::FullAccess
        && !execution_is_bounded(context)
    {
        return GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview,
        };
    }
    match context.approval_mode {
        ApprovalMode::FullAccess => GateDecision::AutoApproved,
        ApprovalMode::Workspace => scope_gate_scoped(definition, context, scope, local_execution),
        ApprovalMode::AutoReview => crate::auto_review::gate_scoped(definition, context, scope),
    }
}

/// The gate with the origin's classify folded in: a remote workspace
/// classifies through its subscribed origin before the gate sees it,
/// and an origin that never answers fails the job here — before the
/// proposal — with the pinned sentence. `daemon_origin` is this
/// install's machine id (same-machine workspaces stay local).
pub async fn assess_routed(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    daemon_origin: &str,
) -> Result<GateDecision, crate::tool_runtime::execution::BackendFailure> {
    use crate::executor::{RouteDecision, registry, route_origin};
    use crate::tool_runtime::execution::{BackendFailure, RemoteExecutorBackend, ToolBackend};
    // Full-access never consults scope, so it never pays for a probe;
    // a container runs on this daemon's machine whatever the record
    // says, so only client-hosted calls route.
    if context.approval_mode == ApprovalMode::FullAccess || context.host != ExecutionHost::Client {
        return Ok(assess(definition, context));
    }
    match route_origin(&context.origin, daemon_origin, registry()) {
        // The origin string alone never earns local execution: only a
        // record stamped machine-locally (or grandfathered) may run
        // here; anything else is unreachable, fail-closed.
        RouteDecision::Local if context.local_ok => Ok(assess(definition, context)),
        RouteDecision::Local => Err(BackendFailure::OriginUnreachable),
        RouteDecision::Offline => Err(BackendFailure::OriginUnreachable),
        RouteDecision::Remote(handle) => {
            if !crate::executor::binding_allows(&context.origin, &context.account_id, registry()) {
                return Err(BackendFailure::OriginUnreachable);
            }
            let backend = RemoteExecutorBackend::new(handle);
            match backend.classify(definition, context).await {
                // The spawn runs on the origin, so the local boundary
                // requirement does not apply (see `assess_scoped_inner`).
                Some(scope) => Ok(assess_scoped_inner(definition, context, scope, false)),
                None => Err(BackendFailure::OriginUnreachable),
            }
        }
    }
}

/// Whether this call executes inside a real boundary: the container
/// backend confines by construction, and the OS-native layer wraps
/// the spawn wherever this machine probes one (the spawner's own
/// capability, cached per process — never a recorded install fact).
/// No backend on this machine: no boundary stands, and the gate is
/// the only layer.
fn execution_is_bounded(context: &ToolCallContext) -> bool {
    context.host == ExecutionHost::Container || context.native_boundary
}

/// The scope-only answer both non-full modes share, over the scope
/// the caller already knows (the origin's classify answer or the
/// definition's own hook).
fn scope_gate_scoped(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
    local_execution: bool,
) -> GateDecision {
    match scope {
        WorkspaceScope::Workspace => GateDecision::AutoApproved,
        WorkspaceScope::Outside => {
            // The outside whitelist skips only this prompt, and only
            // when every path the call would touch sits on it (spec:
            // the exception list never carries the boundary - State
            // and Unknown never reach this arm), and only inside a
            // real boundary: an unbounded shell could reach past the
            // listed paths through code the token walk cannot see.
            // Candidates: the shell's outside path tokens, or a file
            // tool's one `path` argument resolved the way the tool
            // resolves it - any other shape yields no candidates and
            // the prompt stands (fail closed, never a guess).
            if !context.trusted_paths.is_empty()
                && (!local_execution || execution_is_bounded(context))
            {
                let candidates: Vec<std::path::PathBuf> = if definition.name == "execute_command" {
                    let command = context
                        .input
                        .get("command")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let env = crate::tools::execute_command::ExecuteEnvironment {
                        workspace_root: context.workspace_root.clone(),
                        scratch_root: context.scratch_root.clone(),
                        command_shell: context.command_shell.clone(),
                        session_id: Some(context.session_id.clone()),
                        data_dir: context.data_dir.clone(),
                        stop: context.stop.clone(),
                    };
                    let cwd = crate::tools::execute_command::resolve_command_directory(
                        context.input.get("cwd"),
                        &context.workspace_root,
                    );
                    crate::tools::execute_command::outside_candidates(command, &cwd, &env)
                } else {
                    match context.input.get("path").and_then(|value| value.as_str()) {
                        Some(source) if !source.trim().is_empty() => {
                            vec![crate::tools::file_text::resolve_file_path(
                                source,
                                &context.workspace_root,
                            )]
                        }
                        _ => Vec::new(),
                    }
                };
                if !candidates.is_empty()
                    && candidates.iter().all(|path| {
                        crate::outside_whitelist::is_whitelisted(path, &context.trusted_paths)
                    })
                {
                    return GateDecision::AutoApproved;
                }
            }
            GateDecision::NeedsApproval {
                gate_reason: GateReason::OutsideWorkspace,
            }
        }
        WorkspaceScope::Unknown => GateDecision::NeedsApproval {
            gate_reason: GateReason::UnknownScope,
        },
        WorkspaceScope::State => GateDecision::Refused {
            message: crate::self_protected::REFUSAL.to_owned(),
        },
    }
}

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
    if context.host == ExecutionHost::Client {
        match crate::executor::route_origin(
            &context.origin,
            &crate::config::machine_id(&context.data_dir),
            crate::executor::registry(),
        ) {
            // As at the gate: the local branch needs the record's
            // provenance, not just the origin string.
            RouteDecision::Local if context.local_ok => {
                resolve_for(context.host, &context.account_id).map_err(BackendFailure::Unavailable)
            }
            RouteDecision::Local => Err(BackendFailure::OriginUnreachable),
            RouteDecision::Remote(handle) => {
                if !crate::executor::binding_allows(
                    &context.origin,
                    &context.account_id,
                    crate::executor::registry(),
                ) {
                    Err(BackendFailure::OriginUnreachable)
                } else {
                    Ok(Box::new(RemoteExecutorBackend::new(handle)))
                }
            }
            RouteDecision::Offline => Err(BackendFailure::OriginUnreachable),
        }
    } else {
        resolve_for(context.host, &context.account_id).map_err(BackendFailure::Unavailable)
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
        provider_id: definition.provider_id.to_owned(),
        name: definition.name.to_owned(),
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
            eprintln!("openbutlerd: ledger action write: {error}");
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
                eprintln!("openbutlerd: ledger action write: {error}");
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
            eprintln!("openbutlerd: ledger action write: {error}");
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
                eprintln!("openbutlerd: ledger action write: {error}");
            }
            CallOutcome {
                result,
                run_stopped: false,
            }
        }
    }
}
