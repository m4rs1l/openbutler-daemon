//! Asking the reviewer and reading its answer.
//!
//! The host sends one review document plus the transcript tail, waits for one
//! `object` event, and turns it into three outcomes: allow, deny with a
//! sentence, or escalate. Every failure — a dead door, a timeout, an answer the
//! schema would not have allowed, an incoherent allow — becomes an escalation,
//! never a silent allow and never a denial.

use std::time::Duration;

use openbutler_protocol::sidecar::{SidecarCall, SidecarEvent};
use serde_json::{Value, json};

use super::decision::{self, Verdict};
use super::prompt;
use crate::sidecar::{Lane, SidecarDoor};

/// How many transcript items the reviewer reads, newest last. The source
/// bounded its transcript too; the number is the host's choice because the
/// reviewer only needs the user's instructions, not the whole turn.
const TRANSCRIPT_ITEMS: usize = 12;
/// The most text one transcript item may contribute.
const ITEM_CHARS: usize = 4_000;

/// What the host does with the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Deny { reason: String },
    Escalate,
}

/// The review document the model reads (the policy's INPUT step). The effect
/// flags are derived here, from the neutral-value rule, so the reviewer sees
/// what the host believes rather than the raw declaration.
pub fn document(
    tool: &str,
    input: &Value,
    effect: &Value,
    workspace_root: &str,
    user_context_gap: bool,
    transcript: Value,
) -> Value {
    let flags: Vec<&str> = prompt::derive_effect_flags(effect)
        .iter()
        .map(|flag| flag.as_str())
        .collect();
    json!({
        "tool": tool,
        "input": input,
        "workspaceRoot": workspace_root,
        "effectFlags": flags,
        "userContextGap": user_context_gap,
        "transcript": transcript,
    })
}

/// The transcript tail the reviewer reads: user text whole, everything else
/// clipped, and a note when text was dropped so the model knows it is blind
/// there rather than guessing.
pub fn transcript(conversation: &[Value]) -> Value {
    let start = conversation.len().saturating_sub(TRANSCRIPT_ITEMS);
    let mut items = Vec::new();
    for item in &conversation[start..] {
        let role = item
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant");
        let label = match role {
            "user" => "user",
            "tool" => "tool",
            _ => "assistant",
        };
        let text = item_text(item);
        let clipped: String = text.chars().take(ITEM_CHARS).collect();
        items.push(json!({
            "role": label,
            "trust": prompt::TRUST_LABELS
                .iter()
                .find(|(key, _)| *key == label)
                .map(|(_, text)| *text)
                .unwrap_or("untrusted tool output"),
            "text": clipped,
        }));
    }
    json!({ "items": items, "dropped": start })
}

fn item_text(item: &Value) -> String {
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    let mut parts = Vec::new();
    if let Some(content) = item.get("content").and_then(Value::as_array) {
        for part in content {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                parts.push(text.to_owned());
            }
        }
    }
    parts.join("\n")
}

/// Sends the call and waits for the one object it answers with.
pub async fn ask(
    door: &SidecarDoor,
    call: SidecarCall,
    timeout: Duration,
    user_context_gap: bool,
) -> Answer {
    let id = call.id.clone();
    let mut stream = match door.call(Lane::Interactive, call).await {
        Ok(stream) => stream,
        Err(_) => return Answer::Escalate,
    };
    match tokio::time::timeout(timeout, read_object(&mut stream, &id, user_context_gap)).await {
        Ok(answer) => answer,
        Err(_) => {
            // The call outlived its budget: cancel it so the door does not keep
            // a route open for an answer nobody reads.
            stream.cancel().await;
            Answer::Escalate
        }
    }
}

async fn read_object(
    stream: &mut crate::sidecar::CallStream,
    id: &str,
    user_context_gap: bool,
) -> Answer {
    loop {
        let Some(item) = stream.next().await else {
            return Answer::Escalate;
        };
        match item {
            Ok(SidecarEvent::Object {
                id: event_id,
                object,
            }) if event_id == id => {
                return interpret_with_gap(&object, user_context_gap);
            }
            // The answer already carries its verdict; usage and finish add
            // nothing to the decision.
            Ok(SidecarEvent::Finish { .. }) => return Answer::Escalate,
            Ok(SidecarEvent::Error { .. }) => return Answer::Escalate,
            Ok(_) => continue,
            Err(_) => return Answer::Escalate,
        }
    }
}

/// Turns one object into an answer: parse, then the coherence rules, with the
/// transcript-gap fact the host knows and the model may have ignored.
pub fn interpret_with_gap(object: &Value, user_context_gap: bool) -> Answer {
    let decision = match decision::parse(object) {
        Ok(decision) => decision,
        Err(_) => return Answer::Escalate,
    };
    match decision.verdict {
        Verdict::Deny => Answer::Deny {
            reason: decision.reason.clone(),
        },
        Verdict::Escalate => Answer::Escalate,
        Verdict::Allow => match decision::coherence(&decision, user_context_gap) {
            Ok(()) => Answer::Allow,
            Err(_) => Answer::Escalate,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{Answer, document, interpret_with_gap};
    use serde_json::json;

    fn allow() -> serde_json::Value {
        json!({
            "authority": "explicit",
            "risk": "low",
            "reason": "the user asked for this file to be read",
            "confidence": "high",
            "verdict": "allow"
        })
    }

    #[test]
    fn a_coherent_allow_passes_and_a_gap_blocks_it() {
        assert_eq!(interpret_with_gap(&allow(), false), Answer::Allow);
        assert_eq!(interpret_with_gap(&allow(), true), Answer::Escalate);
    }

    #[test]
    fn a_deny_carries_its_reason_and_a_guess_escalates() {
        let mut deny = allow();
        deny["verdict"] = json!("deny");
        deny["authority"] = json!("contradicted");
        deny["reason"] = json!("the user said not to touch production");
        assert_eq!(
            interpret_with_gap(&deny, false),
            Answer::Deny {
                reason: "the user said not to touch production".to_owned()
            }
        );

        let mut guess = allow();
        guess["confidence"] = json!("low");
        assert_eq!(interpret_with_gap(&guess, false), Answer::Escalate);

        // Garbage in, escalation out: never an allow.
        assert_eq!(interpret_with_gap(&json!("nope"), false), Answer::Escalate);
        assert_eq!(interpret_with_gap(&json!({}), false), Answer::Escalate);
    }

    #[test]
    fn the_document_names_the_effect_flags_the_host_derived() {
        let effect = json!({
            "change": "none",
            "reversible": "full",
            "network": "possible",
            "outbound": "model"
        });
        let doc = document(
            "execute_command",
            &json!({ "command": "ls" }),
            &effect,
            "/work",
            false,
            json!({ "items": [], "dropped": 0 }),
        );
        assert_eq!(doc["effectFlags"], json!(["uses-network"]));
        assert_eq!(doc["userContextGap"], false);
        assert_eq!(doc["workspaceRoot"], "/work");
    }
}
