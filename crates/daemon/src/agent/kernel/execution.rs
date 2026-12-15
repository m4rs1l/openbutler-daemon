//! Between-step execution: one batch of collected tool calls —
//! context building, gating, approval resolution, the run itself,
//! and recording each pair so the next request is valid.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::Utc;
use openbutler_protocol::entry::NoticeTone;
use openbutler_protocol::session::{
    ToolCallRequest, ToolChange, ToolData, ToolEffect, ToolNetwork, ToolOutbound, ToolReversible,
};
use serde_json::json;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::super::entry::{grow_tool_output, push_notice, settle_tool_entry, start_tool_entry};
use super::super::{
    CollectedCall, DEFAULT_APPROVAL_TIMEOUT_SECONDS, SessionState, TurnRequest, TurnRunner,
};
use super::binding::account_is_unrestricted;
use crate::ledger::LedgerWriter;
use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::format::format_tool_result;
use crate::tool_runtime::pipeline::{
    ApprovalOutcome, GateDecision, GateReason, ToolCallContext, proposal_failure, run_tool_call,
    stop_result, stopped_result,
};

/// The MCP tools one turn discovered: definitions by registered
/// name, and the call state each name executes with.
#[derive(Default)]
pub(crate) struct McpTurnTools {
    pub definitions:
        std::collections::HashMap<String, crate::tool_runtime::pipeline::ToolDefinition>,
    pub contexts: std::collections::HashMap<
        String,
        std::sync::Arc<crate::tool_runtime::pipeline::McpCallContext>,
    >,
}

/// The live-output sink one tool call streams into:
/// chunks accumulate in a shared buffer and the publish arm of
/// the batch loop drains them into the running entry (throttled
/// here so a flooding command cannot publish per chunk).
struct LiveOutputSink {
    buffer: Arc<Mutex<String>>,
    notify: Arc<tokio::sync::Notify>,
    last_notice: Mutex<Instant>,
}

impl std::fmt::Debug for LiveOutputSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveOutputSink")
            .finish_non_exhaustive()
    }
}

impl crate::tool_call::OutputSink for LiveOutputSink {
    fn on_output(&self, text: &str) {
        {
            let mut buffer = self
                .buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            buffer.push_str(text);
        }
        let mut last = self
            .last_notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.elapsed() >= Duration::from_millis(100) {
            *last = Instant::now();
            self.notify.notify_one();
        }
    }
}

/// What one executed batch leaves behind for the turn loop's
/// post-batch decisions.
pub(crate) struct ExecutedBatch {
    /// A call was denied (or the ledger failed closed): the run stops.
    pub(crate) stopped: bool,
    /// The model named a tool the catalog never sent.
    pub(crate) unknown_error: Option<String>,
}

impl TurnRunner {
    /// Executes one step's collected calls in order: the step review,
    /// per-call gating and approval, the run, and the recorded pair
    /// for every call — denial included, so the next request is valid
    /// whatever happened.
    /// The host's structured logger, discarded only before the
    /// host has one (early boot): backend diagnostics raised in
    /// this loop land in the structured log, never bare stderr.
    pub(crate) fn logger(&self) -> crate::logging::Logger {
        self.host
            .upgrade()
            .map(|host| host.logger())
            .unwrap_or_else(crate::logging::Logger::discarded)
    }

    /// Discovers one account's MCP tools through the sidecar pool
    /// and registers them for this turn. No definitions, no answer
    /// or a dead sidecar all mean an empty registration — the static
    /// catalog is unaffected, and every failure is logged loudly
    /// instead of silently dropping the account's tools.
    pub(crate) async fn register_mcp_tools(
        &self,
        account_id: &str,
        origin: &str,
        client_home: bool,
        workspace_root: &Path,
    ) -> Vec<(
        crate::tool_runtime::execution::mcp::RegisteredMcpTool,
        std::sync::Arc<crate::tool_runtime::pipeline::McpCallContext>,
    )> {
        let mut servers = match crate::settings::mcp::resolved_definitions(
            &self.data_root,
            account_id,
            &self.logger(),
        ) {
            Ok(servers) => servers,
            Err(error) => {
                self.logger().error(
                    "mcp.definitions_unreadable",
                    serde_json::json!({"account": account_id, "error": error.to_string()})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                return Vec::new();
            }
        };
        // OAuth servers carry no credential in their definition: the
        // daemon resolves a fresh bearer per turn (refreshing when
        // due) and injects it as the Authorization header. The
        // blocking store and HTTP work runs off the async runtime.
        for definition in &mut servers {
            if !definition.oauth {
                continue;
            }
            let server_id = definition.id.clone();
            let data_root = self.data_root.clone();
            let account = account_id.to_owned();
            let logger = self.logger();
            let resolved = tokio::task::spawn_blocking(move || {
                crate::dispatch::oauth::ensure_access_token(
                    &data_root, &account, &server_id, &logger,
                )
            })
            .await;
            match resolved {
                Ok(Ok(Some(token))) => {
                    if definition.headers.contains_key("Authorization") {
                        self.logger().warn(
                            "oauth.header_replaced",
                            serde_json::json!({"server": definition.id})
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                        );
                    }
                    definition
                        .headers
                        .insert("Authorization".to_owned(), format!("Bearer {token}"));
                }
                Ok(Ok(None)) => {
                    self.logger().warn(
                        "oauth.token_unavailable",
                        serde_json::json!({"server": definition.id})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
                Ok(Err(error)) => {
                    self.logger().error(
                        "oauth.token_unavailable",
                        serde_json::json!({"server": definition.id, "error": error})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
                Err(error) => {
                    self.logger().error(
                        "oauth.token_unavailable",
                        serde_json::json!({"server": definition.id, "error": error.to_string()})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
            }
        }
        // Origin-scope servers: definitions live on the client
        // machine, reported at subscribe. Opening a session here
        // (before discovery) puts the executor's hosted process
        // behind the sidecar's relay transport for this turn; an
        // origin that cannot answer simply contributes no tools.
        if client_home && !origin.is_empty() {
            let origin_registry = self
                .host
                .upgrade()
                .map(|host| host.origin_registry().clone());
            if let Some(handle) = origin_registry
                .as_ref()
                .and_then(|registry| registry.get(origin))
            {
                let binding = origin_registry
                    .as_ref()
                    .and_then(|registry| registry.binding(origin));
                let bound_to_account = binding.as_ref().is_none_or(|binding| {
                    binding.account_id.is_empty() || binding.account_id == account_id
                });
                if !bound_to_account {
                    self.logger().warn(
                        "mcp.origin_refused",
                        serde_json::json!({"origin": origin, "account": account_id})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                } else {
                    for info in &handle.hosted_servers {
                        let root_text = workspace_root.display().to_string();
                        match info.transport.as_str() {
                            "stdio" => {
                                match crate::executor::relay::hub()
                                    .open_session(
                                        &handle,
                                        origin,
                                        &info.id,
                                        &root_text,
                                        &info.config_hash,
                                        true,
                                    )
                                    .await
                                {
                                    Ok(session_id) => {
                                        servers.push(openbutler_protocol::sidecar::McpServerDef {
                                            id: format!("client:{}", info.id),
                                            transport: "relay".to_owned(),
                                            command: None,
                                            args: Vec::new(),
                                            env: std::collections::BTreeMap::new(),
                                            cwd: None,
                                            url: None,
                                            headers: std::collections::BTreeMap::new(),
                                            oauth: false,
                                            relay_session_id: Some(session_id),
                                            relay_url: None,
                                            relay_origin: None,
                                            relay_workspace_root: None,
                                            relay_config_hash: None,
                                        })
                                    }
                                    Err(error) => {
                                        self.logger().warn(
                                            "mcp.server_unavailable",
                                            serde_json::json!({"server": info.id, "origin": origin, "error": error}).as_object().cloned().unwrap_or_default(),
                                        );
                                    }
                                }
                            }
                            // Origin HTTP servers dial through the
                            // executor per connection: no session is
                            // opened here; the sidecar transport asks
                            // the hub for one per HTTP connection.
                            "http" => {
                                let Some(url) = info.url.clone() else {
                                    continue;
                                };
                                servers.push(openbutler_protocol::sidecar::McpServerDef {
                                    id: format!("client:{}", info.id),
                                    transport: "relay-http".to_owned(),
                                    command: None,
                                    args: Vec::new(),
                                    env: std::collections::BTreeMap::new(),
                                    cwd: None,
                                    url: None,
                                    headers: std::collections::BTreeMap::new(),
                                    oauth: false,
                                    relay_session_id: None,
                                    relay_url: Some(url),
                                    relay_origin: Some(origin.to_owned()),
                                    relay_workspace_root: Some(root_text),
                                    relay_config_hash: Some(info.config_hash.clone()),
                                });
                            }
                            _ => continue,
                        }
                    }
                }
            }
        }
        if servers.is_empty() {
            return Vec::new();
        }
        let servers = std::sync::Arc::new(servers);
        let listed = match self.door.mcp_list(account_id, (*servers).clone()).await {
            Ok(listed) => listed,
            Err(error) => {
                self.logger().error(
                    "mcp.discovery_failed",
                    serde_json::json!({"account": account_id, "error": error.to_string()})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                return Vec::new();
            }
        };
        crate::tool_runtime::execution::mcp::register(listed, &self.logger())
            .into_iter()
            .map(|registered| {
                let call = std::sync::Arc::new(crate::tool_runtime::pipeline::McpCallContext {
                    door: self.door.clone(),
                    account_key: account_id.to_owned(),
                    servers: std::sync::Arc::clone(&servers),
                    server_id: registered.server_id.clone(),
                    tool_name: registered.tool_name.clone(),
                });
                (registered, call)
            })
            .collect()
    }

    pub(crate) async fn execute_calls(
        &self,
        request: &TurnRequest,
        state: &mut SessionState,
        turn_id: &str,
        tool_workspace: &Path,
        calls: &[CollectedCall],
        mcp: &McpTurnTools,
    ) -> ExecutedBatch {
        let (mut ledger, mut ledger_error) = match LedgerWriter::open(&self.data_root) {
            Ok(writer) => (Some(writer), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let mut stopped = false;
        let mut unknown_error: Option<String> = None;
        // One review per step: the calls the prover cannot vouch for are
        // judged together, so the step pays for one decision and the
        // reviewer reads it as one intent. A call this pass cannot judge
        // keeps the per-call path below.
        let step_answers = self
            .review_step(request, state, calls, tool_workspace)
            .await;
        // This install's machine id: same-machine workspaces stay
        // local, foreign origins route to their executor (spec:
        // remote client executor, faz8a task 5).
        let daemon_origin = crate::config::machine_id(&self.data_root);
        for (index, tool_call) in calls.iter().enumerate() {
            let started_at = Utc::now().timestamp_millis();
            // The running entry + live buffer for this call, filled
            // when its execution actually starts (below).
            let mut running_entry: Option<usize> = None;
            let (result, call_stopped) = if stopped {
                // A prior decline refuses the rest of the batch (L237).
                (stop_result(), false)
            } else if self.stop.load(Ordering::SeqCst) {
                // The owner stopped the run: the calls the model queued
                // after the interrupted one never start.
                (stopped_result(), false)
            } else if let Some(error) = ledger_error.take() {
                // Fail closed like the source's failed write-ahead: the
                // run stops and the sentence names the failure.
                (proposal_failure(&error), true)
            } else if let Some(definition) = native_definition(
                &tool_call.name,
                tool_workspace,
                request.command_shell.as_deref(),
            )
            .or_else(|| mcp.definitions.get(&tool_call.name).cloned())
            {
                match self.workspace_binding() {
                    // A bound session whose record cannot be read fails
                    // closed: refuse before the proposal instead of
                    // running the call on a less contained host.
                    Err(message) => (json!({ "status": "error", "error": message }), false),
                    Ok((workspace_host, owner, origin, local_ok)) => {
                        match ToolCallContext::with_ask(
                            tool_call.arguments.clone(),
                            request.approval_mode,
                            tool_workspace.to_path_buf(),
                            workspace_host,
                            crate::config::session_scratch_root(&owner, &self.session_id),
                            self.data_root.clone(),
                            self.session_id.clone(),
                            request.command_shell.clone(),
                            Some(Arc::new(self.ask_channel())),
                        ) {
                            // Invalid host metadata fails before the proposal —
                            // no ledger row, the pair still lands (timeout.ts).
                            Err(message) => (json!({ "status": "error", "error": message }), false),
                            Ok(context) => {
                                // A stop pressed during the run reaches the tool:
                                // a blocking command reads this flag and unwinds.
                                let context = context.with_stop(Some(Arc::clone(&self.stop)));
                                // Routed calls resolve origins against this
                                // host's registry (a gone host keeps the
                                // empty default: every origin reads offline).
                                let context = match self.host.upgrade() {
                                    Some(host) => {
                                        context.with_origin_registry(host.origin_registry().clone())
                                    }
                                    None => context,
                                };
                                // The account the session belongs to: the
                                // container backend names this account's
                                // sandbox from it.
                                let context = context
                                    .with_account(owner.clone())
                                    .with_sessions_unrestricted(account_is_unrestricted(
                                        &self.data_root,
                                        &owner,
                                    ));
                                // An MCP tool carries its call state (door,
                                // resolved definitions, server, tool); every
                                // workspace tool runs with none.
                                let context = match mcp.contexts.get(&tool_call.name) {
                                    Some(mcp) => context.with_mcp(std::sync::Arc::clone(mcp)),
                                    None => context,
                                };
                                // The machine this workspace lives on: the
                                // router picks local versus remote from it,
                                // and only on the record's locality fact.
                                let context = context.with_origin(origin).with_local_ok(local_ok);
                                // The outside whitelist rides the call from the
                                // turn's settings copy (the exception list for
                                // the outside layer - it never carries the
                                // boundary, the scope still decides first).
                                let context = {
                                    let host = self.host.upgrade();
                                    let guard = host.as_ref().map(|host| host.settings());
                                    let paths = guard
                                        .as_ref()
                                        .and_then(|guard| guard.as_ref())
                                        .and_then(|loaded| loaded.store.trusted_paths.clone());
                                    match paths {
                                        Some(paths) => context.with_trusted_paths(paths),
                                        None => context,
                                    }
                                };
                                // The gate's boundary fact is per (backend,
                                // configured shell): a packaged MSIX shell
                                // MXC refuses can never claim the boundary
                                // the backend alone would suggest.
                                let context = {
                                    let boundary =
                                        match crate::tools::execute_command::shell::resolve_shell(
                                            request.command_shell.as_deref(),
                                        ) {
                                            Ok(resolved) => {
                                                // The per-shell MXC probe exists
                                                // only on Windows (the builder is
                                                // cfg-gated there); elsewhere the
                                                // plain detection stands and the
                                                // command line is ignored.
                                                #[cfg(windows)]
                                                {
                                                    match crate::sandbox::native::mxc_window_commandline(
                                                    &resolved.executable,
                                                    &resolved.launcher_args,
                                                    "exit 0",
                                                ) {
                                                    Some(line) => crate::sandbox::native::NativeSandbox::detect_for_commandline(
                                                        &line,
                                                    ),
                                                    None => crate::sandbox::native::NativeSandbox::ApprovalGated,
                                                }
                                                }
                                                #[cfg(not(windows))]
                                                {
                                                    let _ = &resolved;
                                                    crate::sandbox::native::NativeSandbox::detect_for_commandline(
                                                    "",
                                                )
                                                }
                                            }
                                            Err(_) => {
                                                crate::sandbox::native::NativeSandbox::ApprovalGated
                                            }
                                        };
                                    context.with_native_boundary(boundary.has_boundary())
                                };
                                // The state set is never approvable: refuse
                                // before the proposal, the same
                                // fail-before-the-pair shape as invalid host
                                // metadata (no ledger row, no prompt). A
                                // remote workspace classifies through its
                                // origin first; an origin that never answers
                                // fails here with the pinned sentence.
                                match crate::tool_runtime::pipeline::assess_routed(
                                    &definition,
                                    &context,
                                    &daemon_origin,
                                )
                                .await
                                {
                                    Err(failure) => {
                                        let mut result = json!({
                                            "status": "error",
                                            "error": failure.to_string()
                                        });
                                        if let Some(remediation) =
                                            failure.remediation(&self.data_root, &context.origin)
                                        {
                                            result["remediation"] = remediation;
                                        }
                                        (result, false)
                                    }
                                    Ok(GateDecision::Refused { message }) => {
                                        (json!({ "status": "error", "error": message }), false)
                                    }
                                    Ok(decision) => {
                                        let approval = match decision {
                                            GateDecision::AutoApproved => ApprovalOutcome::Approved,
                                            // The outer arm already took `Refused`;
                                            // this one exists for exhaustiveness, and
                                            // a decline is the safe fallback - the
                                            // call does not run.
                                            GateDecision::Refused { .. } => {
                                                ApprovalOutcome::Declined
                                            }
                                            GateDecision::NeedsApproval { gate_reason } => {
                                                // auto-review could not prove this call safe: ask the
                                                // reviewer. No reviewer, no answer, or an escalation
                                                // falls through to the owner - never to a silent allow.
                                                let fingerprint =
                                                    crate::auto_review::approvals::fingerprint(
                                                        &definition.name,
                                                        &context.input,
                                                        &context
                                                            .workspace_root
                                                            .display()
                                                            .to_string(),
                                                    );
                                                // `approve` is a retry, not a standing yes: the
                                                // marker is taken here and gone next time.
                                                let reviewed = if gate_reason
                                                    == GateReason::ManualReview
                                                {
                                                    if crate::auto_review::approvals::consume_approval(
                                            &self.data_root,
                                            &fingerprint,
                                            &context.account_id,
                                        ) {
                                            Some(crate::auto_review::reviewer::Answer::Allow)
                                        } else if let Some(answer) =
                                            step_answers.get(index).and_then(Option::as_ref)
                                        {
                                            Some(answer.clone())
                                        } else {
                                            self.review_action(
                                                request,
                                                state,
                                                &definition,
                                                &context,
                                                &fingerprint,
                                            )
                                            .await
                                        }
                                                } else {
                                                    None
                                                };
                                                match reviewed {
                                        Some(crate::auto_review::reviewer::Answer::Allow) => {
                                            ApprovalOutcome::Approved
                                        }
                                        Some(crate::auto_review::reviewer::Answer::Deny {
                                            reason,
                                        }) => {
                                            let input_preview: String = context
                                                .input
                                                .to_string()
                                                .chars()
                                                .take(200)
                                                .collect();
                                            if let Err(error) =
                                                crate::auto_review::approvals::record_denial(
                                                    &self.data_root,
                                                    crate::auto_review::approvals::Denial {
                                                        fingerprint: fingerprint.clone(),
                                                        tool: definition.name.to_string(),
                                                        input_preview,
                                                        workspace: context
                                                            .workspace_root
                                                            .display()
                                                            .to_string(),
                                                        reason: reason.clone(),
                                                        denied_at_ms: Utc::now()
                                                            .timestamp_millis(),
                                                        user_id: context
                                                            .account_id
                                                            .clone(),
                                                    },
                                                ) {
                                                self.logger().error(
                                                    "ledger.write_failed",
                                                    serde_json::json!({"what": "denial-record", "tool": definition.name.to_string(), "error": error.to_string()}).as_object().cloned().unwrap_or_default(),
                                                );
                                            }
                                            push_notice(
                                                state,
                                                turn_id,
                                                &format!(
                                                    "Auto-review denied this action: {reason}"
                                                ),
                                                Some(NoticeTone::Warn),
                                            );
                                            ApprovalOutcome::AutoReviewDenied { reason }
                                        }
                                        Some(
                                            crate::auto_review::reviewer::Answer::Escalate,
                                        )
                                        | None => {
                                            let queue_request = ToolCallRequest {
                                                request_id: tool_call.call_id.clone(),
                                                provider_id: request.provider_key.clone(),
                                                name: tool_call.name.clone(),
                                                title: None,
                                                input: tool_call
                                                    .arguments
                                                    .as_object()
                                                    .cloned()
                                                    .unwrap_or_default(),
                                                effect: serde_json::from_str(
                                                    definition.effect_json,
                                                )
                                                .unwrap_or(ToolEffect {
                                                    change: ToolChange::Unknown,
                                                    data: ToolData::Unknown,
                                                    network: ToolNetwork::Unknown,
                                                    reversible: ToolReversible::Unknown,
                                                    outbound: ToolOutbound::Unknown,
                                                }),
                                                timeout_seconds: Some(context.timeout_seconds),
                                                gate_reason: Some(
                                                    gate_reason.as_str().to_owned(),
                                                ),
                                            };
                                            let outcome = self
                                                .request_manual_approval(
                                                    state,
                                                    turn_id,
                                                    queue_request,
                                                    gate_reason.as_str(),
                                                    request.approval_timeout_seconds.unwrap_or(
                                                        DEFAULT_APPROVAL_TIMEOUT_SECONDS,
                                                    ),
                                                )
                                                .await;
                                            if let ApprovalOutcome::TimedOut { seconds } =
                                                outcome
                                            {
                                                push_notice(
                                                    state,
                                                    turn_id,
                                                    &format!(
                                                        "No approval decision within {seconds} seconds; the action was not run."
                                                    ),
                                                    Some(NoticeTone::Warn),
                                                );
                                            }
                                            outcome
                                        }
                                    }
                                            }
                                        };
                                        match ledger.as_mut() {
                                            None => (
                                                proposal_failure("openbutler.db is unavailable"),
                                                true,
                                            ),
                                            Some(writer) => {
                                                // Live row first: attached clients see
                                                // the call running (and its output
                                                // grow) instead of only the settled
                                                // entry at the end.
                                                let buffer = Arc::new(Mutex::new(String::new()));
                                                let sink: Arc<dyn crate::tool_call::OutputSink> =
                                                    Arc::new(LiveOutputSink {
                                                        buffer: Arc::clone(&buffer),
                                                        notify: Arc::clone(&self.publish_notify),
                                                        last_notice: Mutex::new(
                                                            Instant::now()
                                                                - Duration::from_millis(200),
                                                        ),
                                                    });
                                                // Every call gets the sink:
                                                // producers that stream
                                                // (shell backends, MCP
                                                // progress) feed the live
                                                // entry; the rest never
                                                // call it.
                                                let context = context
                                                    .with_output_sink(Some(sink))
                                                    .with_logger(self.logger());
                                                let live_buffer = Some(buffer);
                                                running_entry = Some(start_tool_entry(
                                                    state,
                                                    turn_id,
                                                    &tool_call.name,
                                                    &tool_call.arguments,
                                                    started_at,
                                                ));
                                                self.publish_now(state, Some(turn_id), None, true);
                                                let pending = run_tool_call(
                                                    &definition,
                                                    &context,
                                                    &tool_call.call_id,
                                                    None,
                                                    approval,
                                                    writer,
                                                );
                                                tokio::pin!(pending);
                                                // The tool may queue a question while the
                                                // turn holds `state`; the roster publish
                                                // rides this select — a re-entrant call
                                                // would deadlock on the state lock.
                                                let call_outcome = loop {
                                                    tokio::select! {
                                                        biased;
                                                        outcome = &mut pending => break outcome,
                                                        _ = self.publish_notify.notified() => {
                                                            if let (Some(entry_index), Some(buffer)) =
                                                                (running_entry, live_buffer.as_ref())
                                                            {
                                                                let delta = {
                                                                    let mut held = buffer
                                                                        .lock()
                                                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                                                    std::mem::take(&mut *held)
                                                                };
                                                                if !delta.is_empty() {
                                                                    grow_tool_output(state, entry_index, &delta);
                                                                }
                                                            }
                                                            self.publish_now(state, Some(turn_id), None, true);
                                                        }
                                                    }
                                                };
                                                (call_outcome.result, call_outcome.run_stopped)
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                let message = format!("Unknown tool: {}.", tool_call.name);
                unknown_error = Some(message.clone());
                (json!({ "status": "error", "error": message }), false)
            };
            if call_stopped {
                stopped = true;
            }

            // The pair lands for every call — denial included — so the
            // next request is valid whatever happened (appendResponse).
            state.record.conversation.push(json!({
                "role": "tool",
                "content": [{
                    "type": "tool-result",
                    "toolCallId": tool_call.call_id,
                    "toolName": tool_call.name,
                    // ai v7's ModelMessage shape: the SDK reads
                    // `output.type` while converting (downloadAssets,
                    // ai/dist/index.js:1718); a bare `result` throws
                    // `Cannot read properties of undefined`.
                    "output": { "type": "json", "value": result.clone() },
                }],
            }));
            let (_, text) = format_tool_result(&tool_call.name, &result);
            let text = if text.is_empty() {
                "No output".to_owned()
            } else {
                text
            };
            settle_tool_entry(
                state,
                turn_id,
                &tool_call.name,
                &tool_call.arguments,
                &text,
                started_at,
                Utc::now().timestamp_millis() - started_at,
                running_entry,
            );
            state.dirty = true;
        }
        ExecutedBatch {
            stopped,
            unknown_error,
        }
    }
}
