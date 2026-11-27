//! The review call's one authority: the `SidecarCall` the reviewer sends.
//!
//! Everything the door needs is decided here — the kind, the decision schema,
//! the policy system prompt — so the day the call path is wired there is
//! nothing left to get wrong at the call site. A review never streams, carries
//! no tools, and asks for no provider options: it is one decision or a refusal.

use openbutler_protocol::sidecar::{SidecarCall, SidecarCallKind, SidecarProvider};

use super::prompt;

/// What the host knows when it asks for a decision.
#[derive(Debug, Clone)]
pub struct ReviewCall {
    /// The call id the answer routes back on.
    pub id: String,
    /// The provider the review model lives on, exactly as the door wants it.
    pub provider: SidecarProvider,
    pub model: String,
    /// The review document plus the transcript, already assembled by the host.
    pub messages: serde_json::Value,
    /// The source's review budget: the decision is small, the input is not.
    pub max_output_tokens: Option<u64>,
}

/// Builds the call the door sends.
pub fn call(request: ReviewCall) -> SidecarCall {
    SidecarCall {
        id: request.id,
        provider: request.provider,
        model: request.model,
        messages: request.messages,
        system: Some(prompt::policy()),
        tools: Vec::new(),
        max_output_tokens: request.max_output_tokens,
        provider_options: None,
        kind: SidecarCallKind::Review,
        schema: Some(prompt::decision_schema()),
    }
}

/// Builds the call for a step that carries several calls: the same door shape,
/// with the step schema and the step policy, so one request answers for every
/// call in the step.
pub fn step_call(request: ReviewCall, count: usize) -> SidecarCall {
    let mut call = call(request);
    call.schema = Some(prompt::step_decision_schema(count));
    call.system = Some(prompt::step_policy(count));
    call
}

#[cfg(test)]
mod tests {
    use super::{ReviewCall, call};
    use crate::auto_review::prompt;
    use openbutler_protocol::sidecar::{SidecarCallKind, SidecarProvider};
    use serde_json::json;

    fn request() -> ReviewCall {
        ReviewCall {
            id: "rv-1".to_owned(),
            provider: SidecarProvider {
                key: "openai-compatible".to_owned(),
                url: None,
                api_key: None,
            },
            model: "gpt-x".to_owned(),
            messages: json!([{ "role": "user", "content": "review this" }]),
            max_output_tokens: Some(256),
        }
    }

    #[test]
    fn the_call_is_a_review_with_the_decision_schema_and_the_policy() {
        let call = call(request());
        assert_eq!(call.kind, SidecarCallKind::Review);
        assert_eq!(call.schema, Some(prompt::decision_schema()));
        let system = call.system.unwrap_or_default();
        assert!(system.contains("OpenButler Auto-review"), "{system}");
        // No tools and no provider options: a review can neither call a tool
        // nor tune its own sampling beyond what the host set.
        assert!(call.tools.is_empty());
        assert!(call.provider_options.is_none());
        assert_eq!(call.max_output_tokens, Some(256));
    }
}
