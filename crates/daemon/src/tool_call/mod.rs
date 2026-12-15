//! The tool-call contract: the context, definition and gate types
//! every tool call is built from.
//!
//! This module is a leaf: the pipeline execution (`tool_runtime::pipeline`)
//! and the tool implementations (`tools`) both depend on it, and it
//! depends on neither — a tool's context, definition and gate verdict
//! are stated once here so the two layers cannot drift into importing
//! each other for a type.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use openbutler_protocol::session::ExecutionHost;
use serde_json::Value;

use crate::settings::ApprovalMode;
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

/// Live output forwarding for one call: chunk text as a backend
/// produces it (merged stdout/stderr in arrival order). The
/// kernel attaches one for `execute_command` so attached clients
/// see the run grow; the agent still receives only the final
/// result. Backends that cannot stream (one-shot captures, MCP
/// request/response) simply never call it.
pub trait OutputSink: Send + Sync + std::fmt::Debug {
    fn on_output(&self, text: &str);
}

/// Everything a tool needs, owned by the host: the validated input (the
/// timeout field already removed), the policy in force, and the paths.
/// One MCP tool's call state: the door, the account's resolved
/// definitions and which server tool this call targets. Definitions
/// carry resolved env/header values, so the Debug impl never prints
/// them.
pub struct McpCallContext {
    pub door: crate::sidecar::SidecarDoor,
    pub account_key: String,
    pub servers: Arc<Vec<openbutler_protocol::sidecar::McpServerDef>>,
    pub server_id: String,
    pub tool_name: String,
}

impl std::fmt::Debug for McpCallContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpCallContext")
            .field("account_key", &self.account_key)
            .field("server_id", &self.server_id)
            .field("tool_name", &self.tool_name)
            .finish_non_exhaustive()
    }
}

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
    /// The MCP call state when this call named a registered MCP
    /// tool; `None` for every workspace tool.
    pub mcp: Option<Arc<McpCallContext>>,
    /// Live output forwarding for this call (see `OutputSink`);
    /// `None` outside a driven turn or for tools with no stream.
    pub output_sink: Option<Arc<dyn OutputSink>>,
    /// The executor-origin registry the routed gate and backend
    /// resolve origins against: the host's registry on a driven
    /// turn (wired by the kernel), a fresh empty one otherwise —
    /// an absent subscription then reads offline, never a stranger
    /// host's pump.
    pub origin_registry: Arc<crate::executor::OriginRegistry>,
    /// The host's structured logger for backend diagnostics raised
    /// while this call runs (ledger failures, MCP skips). Discarded
    /// outside a driven turn.
    pub logger: crate::logging::Logger,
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
            mcp: None,
            output_sink: None,
            stop: None,
            origin_registry: Arc::new(crate::executor::OriginRegistry::default()),
            logger: crate::logging::Logger::discarded(),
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
    /// Attaches the live output sink for a streaming call (the
    /// batch loop wires its publish path in for `execute_command`).
    pub fn with_output_sink(mut self, sink: Option<Arc<dyn OutputSink>>) -> Self {
        self.output_sink = sink;
        self
    }

    /// Attaches the host's structured logger (the batch loop wires
    /// its own in for driven turns).
    pub fn with_logger(mut self, logger: crate::logging::Logger) -> Self {
        self.logger = logger;
        self
    }

    /// Attaches the MCP call state for a registered MCP tool call.
    pub fn with_mcp(mut self, mcp: Arc<McpCallContext>) -> Self {
        self.mcp = Some(mcp);
        self
    }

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

    /// The host's executor-origin registry for routed calls (the
    /// batch loop wires the host's in; the default empty registry
    /// from `new`/`with_ask` answers every origin offline).
    pub fn with_origin_registry(
        mut self,
        origin_registry: Arc<crate::executor::OriginRegistry>,
    ) -> Self {
        self.origin_registry = origin_registry;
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
    pub provider_id: Cow<'static, str>,
    pub name: Cow<'static, str>,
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
