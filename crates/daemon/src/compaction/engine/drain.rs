//! One drained sidecar request and its summary interpretation.

use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ledger::{StepUsageReport, UsageTokens};
use crate::sidecar::{Lane, SidecarDoor};
use openbutler_protocol::sidecar::{SidecarCall, SidecarEvent, SidecarTool};

use super::{CompactionRequest, EngineHooks};

/// What one drained call produced, before any policy interprets it -
/// plus the accounting report the call sites fire (the source's
/// `onStepUsage` payload, assembled where the call ends).
#[derive(Default)]
pub(super) struct Drain {
    pub(super) text: String,
    pub(super) tool_calls: usize,
    pub(super) finish: Option<String>,
    pub(super) usage: Option<UsageTokens>,
    pub(super) usage_raw: Option<Value>,
    pub(super) provider_metadata: Option<Value>,
    pub(super) response_id: Option<String>,
    /// Present iff a `finish` or `error` step ended the call — the source
    /// records only finished steps (`onStepFinish`), never a crashed or
    /// cancelled stream.
    pub(super) report: Option<StepUsageReport>,
    pub(super) stream_error: Option<String>,
}

/// The guards, in the source's order: stream error, length, then the
/// non-text-only finishes, then the empty summary. Every sentence is
/// byte-exact; the original context was kept in all of them.
pub(super) fn interpret_summary(
    drained: &Drain,
    max_output: Option<i64>,
) -> Result<String, String> {
    if let Some(error) = &drained.stream_error {
        return Err(error.clone());
    }
    let budget = max_output
        .map(|maximum| format!("{maximum} tokens requested"))
        .unwrap_or_else(|| "provider default".to_owned());
    let usage = drained.usage.as_ref();
    if drained.finish.as_deref() == Some("length") {
        let used = usage
            .and_then(|usage| usage.output_tokens)
            .map(|tokens| format!("{tokens} tokens used"))
            .unwrap_or_else(|| "usage unavailable".to_owned());
        let reasoning = usage
            .and_then(|usage| usage.reasoning_tokens)
            .map(|tokens| format!("; {tokens} reasoning tokens"))
            .unwrap_or_default();
        return Err(format!(
            "The compaction summary was cut off by the model output limit ({budget}; {used}{reasoning}); the original context was kept."
        ));
    }
    if matches!(
        drained.finish.as_deref(),
        Some("error") | Some("content-filter")
    ) || drained.tool_calls > 0
    {
        return Err(
            "The model did not finish a text-only compaction summary; the original context was kept."
                .to_owned(),
        );
    }
    let summary = drained.text.trim().to_owned();
    if summary.is_empty() {
        return Err(
            "The model returned an empty compaction summary; the original context was kept."
                .to_owned(),
        );
    }
    Ok(summary)
}

pub(super) fn build_call(
    request: &CompactionRequest,
    system: &str,
    messages: Vec<Value>,
    max_output: Option<i64>,
    tools: Vec<SidecarTool>,
) -> SidecarCall {
    SidecarCall {
        id: format!("{}:{}", request.call_tag, Uuid::new_v4()),
        provider: request.provider.clone(),
        model: request.model.clone(),
        messages: Value::Array(messages),
        system: Some(system.to_owned()),
        tools,
        max_output_tokens: max_output.map(|maximum| maximum.max(0) as u64),
        provider_options: request.provider_options.clone(),
        kind: openbutler_protocol::sidecar::SidecarCallKind::Call,
        schema: None,
    }
}

/// ToolSet (legacy shape) to the door's schema-only list: executors
/// never existed on the wire, so this is a field mapping.
pub(super) fn tool_set_to_sidecar(tools: &Value) -> Vec<SidecarTool> {
    let Some(object) = tools.as_object() else {
        return Vec::new();
    };
    object
        .iter()
        .map(|(name, definition)| SidecarTool {
            name: name.clone(),
            description: definition
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            parameters: definition
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({})),
        })
        .collect()
}

pub(super) async fn drain_call(
    door: &SidecarDoor,
    call: SidecarCall,
    hooks: EngineHooks<'_>,
) -> Result<Drain, String> {
    // When the provider call began — the source resets this in
    // `prepareStep`, so the duration covers the request itself.
    let started_at_ms = Utc::now().timestamp_millis();
    let mut stream = door
        .call(Lane::Interactive, call)
        .await
        .map_err(|error| error.to_string())?;
    let mut drain = Drain::default();
    while let Some(item) = stream.next().await {
        match item {
            Ok(SidecarEvent::TextDelta { delta, .. }) => {
                if let Some(hook) = hooks.on_text {
                    hook(&delta);
                }
                drain.text.push_str(&delta);
            }
            Ok(SidecarEvent::ReasoningDelta { delta, .. }) => {
                // The summarisation collects text only; the hook keeps
                // the visible thought stream (source onReasoningDelta).
                if let Some(hook) = hooks.on_reasoning {
                    hook(&delta);
                }
            }
            Ok(SidecarEvent::ToolCall { .. }) => drain.tool_calls += 1,
            Ok(SidecarEvent::Finish {
                finish_reason,
                provider_metadata,
                response_id,
                ..
            }) => {
                drain.finish = finish_reason;
                drain.provider_metadata = provider_metadata;
                drain.response_id = response_id;
            }
            Ok(SidecarEvent::Usage {
                prompt_tokens,
                completion_tokens,
                reasoning_tokens,
                total_tokens,
                no_cache_tokens,
                cache_read_tokens,
                cache_write_tokens,
                text_tokens,
                raw,
                ..
            }) => {
                drain.usage_raw = raw;
                drain.usage = Some(UsageTokens {
                    input_tokens: prompt_tokens.map(|value| value as i64),
                    output_tokens: completion_tokens.map(|value| value as i64),
                    reasoning_tokens: reasoning_tokens.map(|value| value as i64),
                    total_tokens: total_tokens.map(|value| value as i64),
                    no_cache_tokens: no_cache_tokens.map(|value| value as i64),
                    cache_read_tokens: cache_read_tokens.map(|value| value as i64),
                    cache_write_tokens: cache_write_tokens.map(|value| value as i64),
                    text_tokens: text_tokens.map(|value| value as i64),
                });
            }
            Ok(SidecarEvent::Error { message, kind, .. }) => {
                if drain.stream_error.is_none() {
                    drain.stream_error =
                        Some(message.unwrap_or_else(|| format!("sidecar error: {kind:?}")));
                }
            }
            Ok(_) => {}
            Err(error) => {
                if drain.stream_error.is_none() {
                    drain.stream_error = Some(error.to_string());
                }
            }
        }
    }
    // A finished or errored step is what the source records
    // (`onStepFinish`); a stream that never reported an outcome produces
    // no row. Each summarisation request is its own single-step stream,
    // so the attempt is 1 (the source's stepCount per streamText).
    let ended_at_ms = Utc::now().timestamp_millis();
    if drain.finish.is_some() || drain.stream_error.is_some() {
        let status = if drain.finish.is_some() && drain.finish.as_deref() != Some("error") {
            "ok"
        } else {
            "error"
        };
        drain.report = Some(StepUsageReport {
            started_at_ms,
            ended_at_ms,
            attempt: 1,
            status,
            tokens: drain.usage.clone().unwrap_or_default(),
            usage_raw: drain.usage_raw.clone(),
            provider_metadata: drain.provider_metadata.clone(),
            response_id: drain.response_id.clone(),
        });
    }
    Ok(drain)
}
