use super::settle::last_transcript_turn;
use super::tools::compaction_tools;
use super::*;

impl TurnRunner {
    /// One standalone compaction attempt (the arm path: settings and
    /// the prompt rebuilt here — the source builds them too when no
    /// run supplies them).
    pub(super) async fn compact_standalone(&self, recovery: bool) -> Result<(), String> {
        // Snapshot under the lock: the engine must never hold it across
        // the await (the door stream can take minutes).
        let (conversation, compaction_turn, meta) = {
            let state = self.state.lock().await;
            (
                state.record.conversation.clone(),
                last_transcript_turn(&state),
                state.record.meta.clone(),
            )
        };
        if conversation.is_empty() {
            // No active turn here, so the notice carries no turn id —
            // `addEntry` stamps `activeTurnId`, which is undefined.
            let mut state = self.state.lock().await;
            push_scoped_notice(&mut state, None, EMPTY_NOTICE, None, None);
            let _ = self.save(&mut state);
            self.publish_now(&state, None, None, false);
            return Ok(());
        }

        // The settings half: the same resolution the turn uses (one
        // read authority) and the shared prompt assembly.
        let host = self
            .host
            .upgrade()
            .ok_or_else(|| "the host has dropped".to_owned())?;
        let context = resolve_turn_context(&host, &self.data_root, &meta)?;
        let (window, output) = compaction_budget(&host, &meta);
        let system = build_turn_system(&self.data_root, context.workspace_root.as_deref(), None)?
            .ok_or_else(|| "the agent system prompt is missing".to_owned())?;
        let tools = compaction_tools(
            &self.data_root,
            context.workspace_root.as_deref(),
            context.command_shell.as_deref(),
        );
        let request = CompactionRequest {
            call_tag: "compact".to_owned(),
            provider: SidecarProvider {
                key: context.provider_key,
                url: context.provider_url,
                api_key: context.provider_api_key,
            },
            model: meta.model_id.clone(),
            // Reasoning options are not ported yet (documented in
            // agent-loop.md): the request rides without them.
            provider_options: None,
            system,
            messages: conversation,
            transcript: None,
            tools,
            archive_path: state::record_path(&self.data_root, &self.session_id)
                .map(|path| path.display().to_string()),
            context_window: window,
            output_limit: output,
            previous_context: meta.context_tokens,
            previous_context_estimate: meta.context_estimate_tokens,
            // Manual compaction: skip the trigger and the no-reduction
            // guard (source `force: true`).
            force: true,
            recovery,
        };

        let on_start =
            self.on_start_hook(compaction_turn.clone(), None, meta.context_tokens, recovery);
        // No active turn here: the streamed entry carries no turn id
        // (source addEntry stamps activeTurnId, undefined).
        let stream = CompactionStream::default();
        let entry_turn: Option<String> = None;
        let text_hook = self.stream_text_hook(&stream, &entry_turn);
        let reasoning_hook = self.stream_reasoning_hook(&stream, &entry_turn);
        // One ledger row per summarisation request (`onStepUsage` →
        // `recordUsage`): best effort — a failed write logs and the
        // compaction continues, exactly as the source's sink does
        // (`if (!sink) return` when the writer cannot open).
        let usage_logger = self.logger();
        let usage_ledger = Mutex::new(match LedgerWriter::open(&self.data_root) {
            Ok(writer) => Some(writer),
            Err(error) => {
                self.logger().error(
                    "ledger.open_failed",
                    serde_json::json!({"what": "compaction", "error": error.to_string()})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                None
            }
        });
        let usage_session = self.session_id.clone();
        let usage_workspace = meta.workspace_root.clone();
        let usage_provider = meta.provider_id.clone();
        let usage_model = meta.model_id.clone();
        let usage_prices = self.usage_prices(&usage_provider, &usage_model);
        let on_usage = {
            let usage_ledger = &usage_ledger;
            move |report: &StepUsageReport| {
                let input = UsageInput {
                    session_id: usage_session.clone(),
                    event_id: None,
                    run_kind: "compaction",
                    workspace_root: usage_workspace.clone(),
                    provider_id: usage_provider.clone(),
                    model_id: usage_model.clone(),
                    prices: usage_prices.clone(),
                    report: report.clone(),
                };
                let mut guard = usage_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(writer) = guard.as_mut()
                    && let Err(error) = writer.record_usage(&input.row())
                {
                    usage_logger.error(
                        "ledger.write_failed",
                        serde_json::json!({"what": "usage-record", "error": error.to_string()})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
            }
        };
        let hooks = EngineHooks {
            on_start: Some(&on_start),
            on_text: Some(&text_hook),
            on_reasoning: Some(&reasoning_hook),
            on_usage: Some(&on_usage),
        };
        match compact_conversation(&self.door, request, hooks).await {
            Ok(outcome) => {
                self.settle_outcome(
                    outcome,
                    SettleContext {
                        row_turn: compaction_turn,
                        notice_turn: None,
                        provider_id: &meta.provider_id,
                        model_id: &meta.model_id,
                        busy: false,
                        stream: &stream,
                    },
                )
                .await;
            }
            Err(error) => {
                self.fail_compaction(
                    None,
                    format!("Compaction failed: {error}"),
                    NoticeTone::Error,
                    false,
                    &stream,
                )
                .await;
            }
        }
        Ok(())
    }
}
