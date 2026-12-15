//! The turn loop: admission, the batch loop over door steps, and
//! settlement. Tool execution between steps lives in `execution.rs`.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use openbutler_protocol::entry::{NoticeTone, TurnOutcome};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::entry::{finish_user_entry, push_notice};
use super::super::queue::push_user_entry;
use super::super::{MAX_TOOL_STEPS, TurnError, TurnReport, TurnRequest, TurnRunner};
use super::settle::BusyGuard;
use crate::ledger::{LedgerWriter, UsageInput};
use crate::sidecar::sidecar_call;
use crate::tool_runtime::catalog::native_definition;

impl TurnRunner {
    /// Runs one turn to settlement: the user entry lands and is saved
    /// before the model is asked, the stream maps into transcript entries,
    /// and the user entry is stamped `completed`/`cancelled`/`failed`.
    pub async fn send(&self, request: TurnRequest) -> Result<TurnReport, TurnError> {
        let mut state = self.state.lock().await;
        // Turn boundary: a queued model pick lands on the record before
        // anything of this turn is built — legacy `selectModel` adopting
        // the session's state; the admission save writes it to disk.
        if let Some(host) = self.host.upgrade()
            && let Some((provider_id, model_id)) = host.take_model_pick(&self.session_id)
        {
            state.record.meta.provider_id = provider_id;
            state.record.meta.model_id = model_id;
            state.dirty = true;
        }
        self.stop.store(false, Ordering::SeqCst);
        let turn_id = Uuid::new_v4().to_string();
        // The running turn is the admission current (steering
        // refusals compare against it) and the chat's workspace
        // binding feeds the refusal bypass. The guard clears both on
        // **every** way out of this function: an early `?` (a failed
        // admission save, a refused write) must not leave the runner
        // looking busy behind a turn that never existed.
        let _busy = BusyGuard::arm(self, &request, &turn_id);
        *self
            .session_workspace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            state.record.meta.workspace_root.clone();
        push_user_entry(&mut state, &request, &turn_id);
        // Admission save: the message on disk before any provider call.
        self.save(&mut state)?;
        self.publish_now(&state, Some(&turn_id), None, true);

        let mut call = sidecar_call(&turn_id, &request.provider_key);
        call.provider.url = request.provider_url.clone();
        call.provider.api_key = request.provider_api_key.clone();
        call.model = request.model.clone();
        call.system = request.system.clone();

        // The batch loop: one door call per step, tools executed by the
        // host in between. The SDK's own loop stays off (the door runs
        // `stopWhen: isStepCount(1)`), so a step that ends in tool calls
        // needs a follow-up request carrying the paired messages.
        let tool_workspace = request
            .workspace_root
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                // No selection: the turn runs in the sandbox, so the
                // tools describe the container's root; a sandboxless
                // install gets no catalog at all (the branch below).
                if crate::sandbox::lifecycle::agent_computer_on(&self.data_root) {
                    PathBuf::from(crate::sandbox::WORKSPACE_TARGET)
                } else {
                    self.data_root.clone()
                }
            });
        // The catalog the model sees (`sidecar_tool` shapes it with the
        // denotation suffix and the timeout field). Built once per turn
        // from the turn's workspace and shell — the batch loop resolves
        // names per call from the same catalog.
        //
        // No workspace and no container means the agent has no tools at
        // all: the natural absence, never a per-call refusal (owner
        // rule, 2026-12-10). The batch loop below then sees no calls;
        // a session that does have a context keeps the binding gate and
        // its fail-closed sentences for a broken record.
        let execution_context = request.workspace_root.is_some()
            || crate::sandbox::lifecycle::agent_computer_on(&self.data_root);
        call.tools = if execution_context {
            [
                "execute_command",
                "question",
                "file_read",
                "file_write",
                "file_edit",
                "glob",
                "grep",
                "session_list",
                "session_read",
                "session_search",
            ]
            .iter()
            .filter_map(|name| {
                native_definition(name, &tool_workspace, request.command_shell.as_deref())
            })
            .filter_map(|definition| crate::tool_runtime::catalog::sidecar_tool(&definition).ok())
            .collect()
        } else {
            Vec::new()
        };
        // MCP tools for this turn's account, discovered through the
        // sidecar pool beside the static catalog. No account (machine
        // session) or no definitions means no MCP tools — never a
        // guessed fallback set.
        let mut mcp_tools = super::execution::McpTurnTools::default();
        if let Ok((binding_host, owner, binding_origin, _)) = self.workspace_binding()
            && !owner.is_empty()
        {
            let client_home = binding_host == openbutler_protocol::session::ExecutionHost::Client;
            for (registered, call_context) in self
                .register_mcp_tools(&owner, &binding_origin, client_home, &tool_workspace)
                .await
            {
                call.tools.push(openbutler_protocol::sidecar::SidecarTool {
                    name: registered.namespaced.clone(),
                    description: Some(registered.sidecar_description.clone()),
                    parameters: registered.definition.parameters.clone(),
                });
                mcp_tools
                    .contexts
                    .insert(registered.namespaced.clone(), call_context);
                mcp_tools
                    .definitions
                    .insert(registered.namespaced.clone(), registered.definition);
            }
        }
        // One ledger row per model request (legacy `onStepUsage`): the
        // writer opens once per turn; a database that will not open means
        // no rows — the source's absent sink (`if (!sink) return`).
        let mut usage_ledger = match LedgerWriter::open(&self.data_root) {
            Ok(writer) => Some(writer),
            Err(error) => {
                self.logger().error(
                    "ledger.open_failed",
                    serde_json::json!({"what": "turn", "error": error.to_string()})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                None
            }
        };
        let mut steps = 0usize;
        let (outcome, final_reply) = loop {
            steps += 1;
            // The prepareStep order (agent.ts L411/L426): steered
            // messages enter first, then the compaction boundary runs
            // — the previous tool batch settled, the next model
            // request not built. The guard releases so the boundary
            // (queued-forced or the automatic threshold check) can
            // take the state, and the request below reads whatever
            // conversation it leaves.
            self.admit_steered(&mut state, &turn_id, &request);
            let pending = self.take_pending_compaction();
            drop(state);
            self.compact_at_boundary(&request, pending).await;
            state = self.state.lock().await;
            let mut step_call = call.clone();
            step_call.messages = Value::Array(state.record.conversation.clone());
            let drained = self.drain(step_call, &mut state, &turn_id).await;
            // The accounting row lands before anyone reads the outcome —
            // the source fires `onStepFinish` while the step is still
            // being processed, failed steps included.
            if let (Some(writer), Some(report)) = (usage_ledger.as_mut(), drained.usage.as_ref()) {
                // The turn's step index is the source's stepCount inside
                // one streamText run (steps already counts this step).
                let mut report = report.clone();
                report.attempt = steps as i64;
                let input = UsageInput {
                    session_id: self.session_id.clone(),
                    event_id: None,
                    run_kind: "chat",
                    workspace_root: request.workspace_root.clone(),
                    provider_id: request.provider_key.clone(),
                    model_id: request.model.clone(),
                    prices: self.usage_prices(&request.provider_key, &request.model),
                    report,
                };
                if let Err(error) = writer.record_usage(&input.row()) {
                    self.logger().error(
                        "ledger.write_failed",
                        serde_json::json!({"what": "usage-record", "error": error.to_string()})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
            }
            if drained.outcome != TurnOutcome::Completed {
                break (drained.outcome, drained.reply);
            }
            if drained.calls.is_empty() {
                // Legacy order: the final text lands first (L2474),
                // then the admission check reopens the run (L2489-2496)
                // — a queued steer starts a new request in this same
                // turn instead of completing it.
                if !drained.reply.is_empty() {
                    state.record.conversation.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "text", "text": drained.reply }]
                    }));
                    state.dirty = true;
                }
                if self.admit_steered(&mut state, &turn_id, &request) == 0 {
                    break (TurnOutcome::Completed, String::new());
                }
                continue;
            }
            if steps >= MAX_TOOL_STEPS {
                push_notice(
                    &mut state,
                    &turn_id,
                    "The tool call loop exceeded its step limit; this run has stopped.",
                    Some(NoticeTone::Error),
                );
                break (TurnOutcome::Failed, drained.reply);
            }

            // This step's assistant message: streamed text (when any) and
            // the calls it asked for, in the SDK's own shapes.
            let mut content: Vec<Value> = Vec::new();
            if !drained.reply.is_empty() {
                content.push(json!({ "type": "text", "text": drained.reply }));
            }
            for tool_call in &drained.calls {
                content.push(json!({
                    "type": "tool-call",
                    "toolCallId": tool_call.call_id,
                    "toolName": tool_call.name,
                    "input": tool_call.arguments,
                }));
            }
            state
                .record
                .conversation
                .push(json!({ "role": "assistant", "content": content }));
            state.dirty = true;

            let executed = self
                .execute_calls(
                    &request,
                    &mut state,
                    &turn_id,
                    &tool_workspace,
                    &drained.calls,
                    &mcp_tools,
                )
                .await;
            let stopped = executed.stopped;
            let unknown_error = executed.unknown_error;
            // Persist the pairs before the next request — the admission
            // save's twin (a crash must not orphan a tool message).
            let _ = self.save(&mut state);
            // A stop that landed during the batch ends the turn here: the
            // pair above already names the interruption, so the next turn
            // reads a stopped command, not a finished one.
            if self.stop.swap(false, Ordering::SeqCst) {
                push_notice(&mut state, &turn_id, "Run cancelled.", None);
                break (TurnOutcome::Cancelled, drained.reply);
            }
            if stopped {
                push_notice(
                    &mut state,
                    &turn_id,
                    "The tool call was denied; this run has stopped.",
                    Some(NoticeTone::Warn),
                );
                break (TurnOutcome::Completed, drained.reply);
            }
            if let Some(message) = unknown_error {
                // An unknown name is an authored failure (no source
                // counterpart): the model asked for something the catalog
                // never sent, so the run cannot continue productively.
                push_notice(&mut state, &turn_id, &message, Some(NoticeTone::Error));
                break (TurnOutcome::Failed, drained.reply);
            }
        };

        finish_user_entry(&mut state.record, &turn_id, outcome);
        if outcome == TurnOutcome::Completed && !final_reply.is_empty() {
            state.record.conversation.push(json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": final_reply }]
            }));
        }
        state.dirty = true;
        self.save(&mut state)?;
        // The turn is over: the roster learns `busy: false` with the
        // settled record (the outcome stamp, the final assistant text).
        self.publish_now(&state, Some(&turn_id), None, false);

        Ok(TurnReport { turn_id, outcome })
    }
}
