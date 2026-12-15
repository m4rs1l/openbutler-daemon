use super::settle::last_transcript_turn;
use super::tools::compaction_tools;
use super::*;

impl TurnRunner {
    /// The step-boundary compaction (agent-session L2327, agent.ts
    /// L426): every model request asks once — forced when a queued
    /// request waited, automatic otherwise (the engine skips below its
    /// threshold with zero calls). The caller has released the state
    /// guard, so the row hook's `try_lock` is free by construction.
    /// The run's own context decides the request (the source passes
    /// the step context straight in). Every failure is a notice here:
    /// a summarisation must never cost the turn (source catch
    /// L2394-2401 — the warn text with the continue suffix).
    /// The catalog's real per-million prices for this model (owner rule
    /// 2026-11-24: an estimate comes from real prices or not at all).
    /// `None` without a boot-installed catalog or for an unpriceable
    /// model — the row then keeps `cost_source: none`.
    pub(crate) fn usage_prices(&self, provider_id: &str, model_id: &str) -> Option<TokenPrices> {
        let catalog = self.host.upgrade()?.catalog()?;
        let cost = catalog.get_token_price(provider_id, model_id)?;
        Some(TokenPrices {
            input: cost.input,
            output: cost.output,
            reasoning: cost.reasoning,
            cache_read: cost.cache_read,
            cache_write: cost.cache_write,
        })
    }

    pub(crate) async fn compact_at_boundary(&self, run: &TurnRequest, pending: Option<bool>) {
        let (conversation, compaction_turn, active_turn, meta) = {
            let state = self.state.lock().await;
            let active_turn = self
                .active_turn_id
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            (
                state.record.conversation.clone(),
                last_transcript_turn(&state),
                active_turn,
                state.record.meta.clone(),
            )
        };
        let (window, output) = self
            .host
            .upgrade()
            .map(|host| compaction_budget(&host, &meta))
            .unwrap_or((meta.context_window_tokens, None));
        let recovery = pending.unwrap_or(false);
        let request = CompactionRequest {
            call_tag: "compact".to_owned(),
            provider: SidecarProvider {
                key: run.provider_key.clone(),
                url: run.provider_url.clone(),
                api_key: run.provider_api_key.clone(),
            },
            model: run.model.clone(),
            provider_options: None,
            // The run's own system: the request about to go out and
            // the summarisation share the prefix.
            system: run.system.clone().unwrap_or_default(),
            messages: conversation,
            transcript: None,
            tools: compaction_tools(
                &self.data_root,
                run.workspace_root.as_deref(),
                run.command_shell.as_deref(),
            ),
            archive_path: state::record_path(&self.data_root, &self.session_id)
                .map(|path| path.display().to_string()),
            context_window: window,
            output_limit: output,
            previous_context: meta.context_tokens,
            previous_context_estimate: meta.context_estimate_tokens,
            // Queued request → forced; the automatic half lets the
            // engine's own trigger decide.
            force: pending.is_some(),
            recovery,
        };

        // The row names the run's turn while a run is live (source
        // `compactionTurn()`: activeTurnId ?? compactionTurnId).
        let row_turn = active_turn.clone().or(compaction_turn);
        let on_start = self.on_start_hook(
            row_turn.clone(),
            active_turn.clone(),
            meta.context_tokens,
            recovery,
        );
        let notice_turn = active_turn.as_deref();
        let stream = CompactionStream::default();
        let entry_turn = active_turn.clone();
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
                        row_turn,
                        notice_turn,
                        provider_id: &meta.provider_id,
                        model_id: &meta.model_id,
                        busy: true,
                        stream: &stream,
                    },
                )
                .await;
            }
            Err(error) => {
                self.fail_compaction(
                    notice_turn,
                    format!(
                        "Compaction failed: {error} The turn continues with the original context."
                    ),
                    NoticeTone::Warn,
                    true,
                    &stream,
                )
                .await;
            }
        }
    }
}
