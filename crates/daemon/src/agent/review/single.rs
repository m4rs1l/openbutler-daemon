//! The two single-request review shapes: one decision per call in a
//! multi-call step (`review_step_call`), and the one-call judge
//! (`review_action`).

use std::time::Duration;

use serde_json::{Value, json};

use super::super::{SessionState, TurnRequest, TurnRunner};
use super::review_id;
use crate::tool_runtime::pipeline::ToolCallContext;

impl TurnRunner {
    /// The one request a multi-call step spends: settings pick the model and
    /// the budget, the door answers one decision per call.
    pub(crate) async fn review_step_call(
        &self,
        request: &TurnRequest,
        state: &SessionState,
        pending: &[(
            usize,
            crate::tool_runtime::pipeline::ToolDefinition,
            ToolCallContext,
            String,
        )],
        role: &str,
    ) -> Option<Vec<crate::auto_review::reviewer::Answer>> {
        let host = self.host.upgrade()?;
        let (model, timeout) = {
            let guard = host.settings();
            let loaded = guard.as_ref()?;
            let choice = crate::default_model::resolve_role_model(
                &loaded.store,
                host.catalog().as_deref(),
                &[],
                role,
            );
            let model = match choice {
                Some(choice) if choice.provider_id == request.provider_key => choice.model_id,
                _ => request.model.clone(),
            };
            let timeout = loaded
                .store
                .auto_review_timeout_seconds
                .unwrap_or(30)
                .clamp(5, 600);
            (model, Duration::from_secs(timeout))
        };
        let transcript = crate::auto_review::reviewer::transcript(&state.record.conversation);
        let gap = transcript["dropped"].as_u64().unwrap_or(0) > 0;
        let entries: Vec<Value> = pending
            .iter()
            .enumerate()
            .map(|(position, (_, definition, context, _))| {
                let effect: Value =
                    serde_json::from_str(definition.effect_json).unwrap_or(Value::Null);
                crate::auto_review::reviewer::call_entry(
                    position,
                    definition.name,
                    &context.input,
                    &effect,
                    &context.workspace_root.display().to_string(),
                )
            })
            .collect();
        let document = crate::auto_review::reviewer::step_document(entries, gap, transcript);
        let count = pending.len();
        let call = crate::auto_review::request::step_call(
            crate::auto_review::request::ReviewCall {
                id: review_id(&self.session_id),
                provider: openbutler_protocol::sidecar::SidecarProvider {
                    key: request.provider_key.clone(),
                    url: request.provider_url.clone(),
                    api_key: request.provider_api_key.clone(),
                },
                model,
                messages: json!([{ "role": "user", "content": document.to_string() }]),
                max_output_tokens: Some((256 * count as u64).min(2048)),
            },
            count,
        );
        Some(
            crate::auto_review::reviewer::ask_step(
                &self.door,
                call,
                timeout,
                count,
                Some(self.stop_watch.subscribe()),
                gap,
            )
            .await,
        )
    }

    /// auto-review's judge: one structured decision before the owner is asked.
    ///
    /// `None` means "ask the owner" - no reviewer configured, a door that will
    /// not take the call, a timeout, or an answer that chose to escalate. The
    /// review rides the turn's own provider because that key is already in
    /// hand; a `review` role bound to another provider falls back to the turn's
    /// model (divergence recorded in the CHANGELOG).
    pub(crate) async fn review_action(
        &self,
        request: &TurnRequest,
        state: &SessionState,
        definition: &crate::tool_runtime::pipeline::ToolDefinition,
        context: &ToolCallContext,
        fingerprint: &str,
    ) -> Option<crate::auto_review::reviewer::Answer> {
        let host = self.host.upgrade()?;
        // The same call, asked twice by the same account, is answered
        // once: only an identical fingerprint under the same owner is
        // reused, and an escalation is never cached.
        if let Some(answer) = host.review_cache().get(&context.account_id, fingerprint) {
            return Some(answer);
        }
        let (model, timeout) = {
            let guard = host.settings();
            let loaded = guard.as_ref()?;
            let choice = crate::default_model::resolve_role_model(
                &loaded.store,
                host.catalog().as_deref(),
                &[],
                "review",
            );
            let model = match choice {
                Some(choice) if choice.provider_id == request.provider_key => choice.model_id,
                _ => request.model.clone(),
            };
            let timeout = loaded
                .store
                .auto_review_timeout_seconds
                .unwrap_or(30)
                .clamp(5, 600);
            (model, std::time::Duration::from_secs(timeout))
        };
        let effect: Value = serde_json::from_str(definition.effect_json).unwrap_or(Value::Null);
        let transcript = crate::auto_review::reviewer::transcript(&state.record.conversation);
        let gap = transcript["dropped"].as_u64().unwrap_or(0) > 0;
        let document = crate::auto_review::reviewer::document(
            definition.name,
            &context.input,
            &effect,
            &context.workspace_root.display().to_string(),
            gap,
            transcript,
        );
        let call = crate::auto_review::request::call(crate::auto_review::request::ReviewCall {
            id: review_id(&context.session_id),
            provider: openbutler_protocol::sidecar::SidecarProvider {
                key: request.provider_key.clone(),
                url: request.provider_url.clone(),
                api_key: request.provider_api_key.clone(),
            },
            model,
            messages: serde_json::json!([{ "role": "user", "content": document.to_string() }]),
            max_output_tokens: Some(256),
        });
        let answer = crate::auto_review::reviewer::ask(
            &self.door,
            call,
            timeout,
            Some(self.stop_watch.subscribe()),
            gap,
        )
        .await;
        host.review_cache()
            .put(&context.account_id, fingerprint, answer.clone());
        Some(answer)
    }
}
