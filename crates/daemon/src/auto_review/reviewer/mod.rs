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
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    user_context_gap: bool,
) -> Answer {
    ask_with(door, call, timeout, cancel, Answer::Escalate, |object| {
        interpret_with_gap(object, user_context_gap)
    })
    .await
}

/// Asks for one decision per call in the step. A partial list, a duplicate
/// index, or a dead door escalates what it cannot vouch for - never a silent
/// allow.
pub async fn ask_step(
    door: &SidecarDoor,
    call: SidecarCall,
    timeout: Duration,
    count: usize,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    user_context_gap: bool,
) -> Vec<Answer> {
    let fallback = vec![Answer::Escalate; count];
    ask_with(door, call, timeout, cancel, fallback, |object| {
        interpret_step(object, count, user_context_gap)
    })
    .await
}

async fn ask_with<T: Clone>(
    door: &SidecarDoor,
    call: SidecarCall,
    timeout: Duration,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    fallback: T,
    interpret: impl Fn(&Value) -> T,
) -> T {
    let id = call.id.clone();
    let mut stream = match door.call(Lane::Interactive, call).await {
        Ok(stream) => stream,
        Err(_) => return fallback,
    };
    let outcome = tokio::select! {
        biased;
        // The owner stopped the run: the answer is not worth waiting for.
        _ = stopped(cancel) => None,
        answer = tokio::time::timeout(
            timeout,
            read_object(&mut stream, &id, &fallback, &interpret),
        ) => Some(answer),
    };
    match outcome {
        Some(Ok(answer)) => answer,
        Some(Err(_)) | None => {
            // Either the budget ran out or the run was stopped: the route must
            // not stay open for an answer nobody reads.
            stream.cancel().await;
            fallback
        }
    }
}

/// Resolves when the run is stopped, now or later. No signal means never.
async fn stopped(cancel: Option<tokio::sync::watch::Receiver<bool>>) {
    let Some(mut receiver) = cancel else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *receiver.borrow_and_update() {
            return;
        }
        if receiver.changed().await.is_err() {
            std::future::pending::<()>().await;
            return;
        }
    }
}

async fn read_object<T: Clone>(
    stream: &mut crate::sidecar::CallStream,
    id: &str,
    fallback: &T,
    interpret: &impl Fn(&Value) -> T,
) -> T {
    loop {
        let Some(item) = stream.next().await else {
            return fallback.clone();
        };
        match item {
            Ok(SidecarEvent::Object {
                id: event_id,
                object,
            }) if event_id == id => {
                return interpret(&object);
            }
            // The answer already carries its verdict; usage and finish add
            // nothing to the decision.
            Ok(SidecarEvent::Finish { .. }) => return fallback.clone(),
            Ok(SidecarEvent::Error { .. }) => return fallback.clone(),
            Ok(_) => continue,
            Err(_) => return fallback.clone(),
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

/// One call inside a step document: what the reviewer needs to judge it, with
/// the index its decision has to come back under.
pub fn call_entry(
    index: usize,
    tool: &str,
    input: &Value,
    effect: &Value,
    workspace_root: &str,
) -> Value {
    let flags: Vec<&str> = prompt::derive_effect_flags(effect)
        .iter()
        .map(|flag| flag.as_str())
        .collect();
    json!({
        "index": index,
        "tool": tool,
        "input": input,
        "workspaceRoot": workspace_root,
        "effectFlags": flags,
    })
}

/// The document a step review reads: every call the step carries plus the one
/// transcript they share.
pub fn step_document(calls: Vec<Value>, user_context_gap: bool, transcript: Value) -> Value {
    json!({
        "step": { "calls": calls.len() },
        "calls": calls,
        "userContextGap": user_context_gap,
        "transcript": transcript,
    })
}

/// One answer per call. A malformed list, a duplicate index, or an index the
/// schema would not have allowed escalates the whole answer: a partial decision
/// list cannot be trusted item by item. A call the model simply left out keeps
/// its escalation.
pub fn interpret_step(object: &Value, count: usize, user_context_gap: bool) -> Vec<Answer> {
    let escalate = || vec![Answer::Escalate; count];
    let Some(map) = object.as_object() else {
        return escalate();
    };
    if map.keys().any(|key| key != "decisions") {
        return escalate();
    }
    let Some(decisions) = map.get("decisions").and_then(Value::as_array) else {
        return escalate();
    };
    let mut answers = escalate();
    let mut seen = vec![false; count];
    for decision in decisions {
        let Some(item) = decision.as_object() else {
            return escalate();
        };
        let Some(index) = item.get("index").and_then(Value::as_u64) else {
            return escalate();
        };
        let index = index as usize;
        if index >= count || seen[index] {
            return escalate();
        }
        seen[index] = true;
        let mut copy = item.clone();
        copy.remove("index");
        answers[index] = interpret_with_gap(&Value::Object(copy), user_context_gap);
    }
    answers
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

#[cfg(test)]
mod step_tests {
    use super::{Answer, interpret_step};
    use serde_json::json;

    fn decision(index: usize, verdict: &str) -> serde_json::Value {
        json!({
            "index": index,
            "authority": "explicit",
            "risk": "low",
            "reason": "the user asked for it",
            "confidence": "high",
            "verdict": verdict
        })
    }

    #[test]
    fn each_decision_lands_on_its_own_call() {
        let answers = interpret_step(
            &json!({ "decisions": [decision(1, "deny"), decision(0, "allow")] }),
            2,
            false,
        );
        assert_eq!(answers[0], Answer::Allow);
        assert!(
            matches!(answers[1], Answer::Deny { .. }),
            "{:?}",
            answers[1]
        );
    }

    #[test]
    fn a_duplicate_index_escalates_the_whole_step() {
        let answers = interpret_step(
            &json!({ "decisions": [decision(0, "allow"), decision(0, "allow")] }),
            2,
            false,
        );
        assert_eq!(answers, vec![Answer::Escalate, Answer::Escalate]);
    }

    #[test]
    fn a_missing_decision_leaves_that_call_escalated() {
        let answers = interpret_step(&json!({ "decisions": [decision(0, "allow")] }), 2, false);
        assert_eq!(answers, vec![Answer::Allow, Answer::Escalate]);
    }

    #[test]
    fn an_index_outside_the_step_escalates_the_whole_step() {
        let answers = interpret_step(&json!({ "decisions": [decision(3, "allow")] }), 2, false);
        assert_eq!(answers, vec![Answer::Escalate, Answer::Escalate]);
    }

    #[test]
    fn an_unknown_top_level_field_escalates_the_whole_step() {
        let answers = interpret_step(
            &json!({ "decisions": [decision(0, "allow")], "extra": 1 }),
            1,
            false,
        );
        assert_eq!(answers, vec![Answer::Escalate]);
    }

    #[test]
    fn the_single_call_answer_is_not_a_step_answer() {
        // A plain decision has no decisions array: every call escalates.
        let answers = interpret_step(&decision(0, "allow"), 2, false);
        assert_eq!(answers, vec![Answer::Escalate, Answer::Escalate]);
    }
}
