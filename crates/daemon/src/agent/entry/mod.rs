//! Transcript entry construction: one owner message, one assistant block,
//! one tool row and one notice - how they are built, grown and settled.
use chrono::Utc;
use openbutler_protocol::SessionEntryMeta;
use openbutler_protocol::entry::{NoticeTone, SessionEntry, TurnOutcome, UserEntrySource};
use serde_json::{Value, json};

use super::{SessionState, TurnRequest};
use crate::state::SessionRecord;
use openbutler_protocol::entry::EntryInternal;

/// The model-visible user message: host-context labels in front of the raw
/// text, parts array (`queuedUserMessageToModelMessage`). Labels never enter
/// the transcript — only this message carries them.
pub(super) fn user_model_message(request: &TurnRequest) -> Value {
    let source_label = match request.source {
        UserEntrySource::Terminal => "[Host context: owner message via terminal]",
        UserEntrySource::Web => "[Host context: owner message via web]",
        UserEntrySource::Inbox
        | UserEntrySource::OwnerInbox
        | UserEntrySource::Team
        | UserEntrySource::Worker => "[Host context: inbox notification]",
        UserEntrySource::Schedule | UserEntrySource::Background => "",
    };
    // The label travels only to the model; newlines in a path would break
    // the line structure, so the source spaces them out.
    let workspace_label = match request.workspace_root.as_deref() {
        Some(root) => format!(
            "[Host context: active workspace {}]",
            root.replace(['\r', '\n'], " ")
        ),
        None => String::new(),
    };
    let text = [
        source_label,
        workspace_label.as_str(),
        request.text.as_str(),
    ]
    .iter()
    .filter(|part| !part.is_empty())
    .copied()
    .collect::<Vec<_>>()
    .join("\n");
    let content = if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({ "type": "text", "text": text })]
    };
    let mut content = content;
    if !request.attachments.is_empty() {
        content.push(json!({
            "type": "text",
            "text": attachment_references(&request.attachments)
        }));
    }
    json!({ "role": "user", "content": content })
}

/// `attachmentReferences`: `[image#N="path"]` / `[file#N="path"]`,
/// image and file counters kept apart, joined by newlines.
fn attachment_references(attachments: &[openbutler_protocol::entry::FileAttachment]) -> String {
    let mut images = 0usize;
    let mut files = 0usize;
    attachments
        .iter()
        .map(|attachment| {
            let label = if attachment.media_type.starts_with("image/") {
                images += 1;
                format!("image#{images}")
            } else {
                files += 1;
                format!("file#{files}")
            };
            let path = serde_json::to_string(&attachment.path).unwrap_or_else(|_| "\"\"".into());
            format!("[{label}={path}]")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `finishTurn`: stamp the turn's outcome onto the user entry that opened
/// it, in place — the row keeps its position and timing.
pub(super) fn finish_user_entry(record: &mut SessionRecord, turn_id: &str, outcome: TurnOutcome) {
    let ended_at = Utc::now().timestamp_millis();
    for entry in &mut record.entries {
        if let SessionEntry::User { meta, .. } = entry
            && meta.turn_id.as_deref() == Some(turn_id)
        {
            meta.turn_outcome = Some(outcome);
            meta.turn_ended_at = Some(ended_at);
        }
    }
}

pub(super) fn push_notice(
    state: &mut SessionState,
    turn_id: &str,
    text: &str,
    tone: Option<NoticeTone>,
) {
    state.record.entries.push(SessionEntry::Notice {
        meta: SessionEntryMeta {
            at: Some(Utc::now().timestamp_millis()),
            turn_id: Some(turn_id.to_owned()),
            ..SessionEntryMeta::default()
        },
        text: text.to_owned(),
        detail: None,
        tone,
        cause: None,
    });
    state.dirty = true;
}

/// A notice the compaction hooks write: the turn is optional (a
/// standalone compaction has no active turn — the source's `addEntry`
/// stamps `activeTurnId` only when one is running) and a refusal
/// carries its classification band as `cause`.
pub(super) fn push_scoped_notice(
    state: &mut SessionState,
    turn_id: Option<&str>,
    text: &str,
    tone: Option<NoticeTone>,
    cause: Option<&str>,
) {
    state.record.entries.push(SessionEntry::Notice {
        meta: SessionEntryMeta {
            at: Some(Utc::now().timestamp_millis()),
            turn_id: turn_id.map(str::to_owned),
            ..SessionEntryMeta::default()
        },
        text: text.to_owned(),
        detail: None,
        tone,
        cause: cause.map(str::to_owned),
    });
    state.dirty = true;
}

/// The running-start tool entry: pushed when a call begins
/// executing so attached clients see the row (and its growing
/// output) live. Returns the entry index the settle updates.
pub(super) fn start_tool_entry(
    state: &mut SessionState,
    turn_id: &str,
    name: &str,
    arguments: &Value,
    at: i64,
) -> usize {
    state.record.entries.push(SessionEntry::Tool {
        meta: SessionEntryMeta {
            at: Some(at),
            turn_id: Some(turn_id.to_owned()),
            ..SessionEntryMeta::default()
        },
        command: None,
        input: arguments.as_object().cloned(),
        result: String::new(),
        running: Some(true),
        preparing: None,
        tool: Some(name.to_owned()),
        tool_title: None,
        session: None,
        duration_ms: None,
        outcome: None,
    });
    state.dirty = true;
    state.record.entries.len() - 1
}

/// The live-output cap for a running entry's result text: the
/// settled text replaces it whole at the end, so the preview is
/// bounded to the head of the output (char-boundary safe).
const LIVE_OUTPUT_CAP_CHARS: usize = 64_000;

/// Appends one streamed chunk to a running entry's result text.
pub(super) fn grow_tool_output(state: &mut SessionState, index: usize, delta: &str) {
    let Some(SessionEntry::Tool { result, .. }) = state.record.entries.get_mut(index) else {
        return;
    };
    let room = LIVE_OUTPUT_CAP_CHARS.saturating_sub(result.chars().count());
    if room == 0 {
        return;
    }
    let kept: String = delta.chars().take(room).collect();
    result.push_str(&kept);
    state.dirty = true;
}

/// The settled tool entry: written after execution with `running: false`,
/// the display text and the duration — `onToolResult` (L1576-1593).
/// With a running index (the batch loop's live row) the settle
/// updates that entry in place; without one it pushes the settled
/// row exactly as before.
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_tool_entry(
    state: &mut SessionState,
    turn_id: &str,
    name: &str,
    arguments: &Value,
    text: &str,
    at: i64,
    duration_ms: i64,
    index: Option<usize>,
) {
    if let Some(index) = index
        && let Some(SessionEntry::Tool {
            result,
            running,
            duration_ms: slot,
            ..
        }) = state.record.entries.get_mut(index)
    {
        *result = text.to_owned();
        *running = Some(false);
        *slot = Some(duration_ms);
        state.dirty = true;
        return;
    }
    state.record.entries.push(SessionEntry::Tool {
        meta: SessionEntryMeta {
            at: Some(at),
            turn_id: Some(turn_id.to_owned()),
            ..SessionEntryMeta::default()
        },
        command: None,
        input: arguments.as_object().cloned(),
        result: text.to_owned(),
        running: Some(false),
        preparing: None,
        tool: Some(name.to_owned()),
        tool_title: None,
        session: None,
        duration_ms: Some(duration_ms),
        outcome: None,
    });
    state.dirty = true;
}

/// One streamed reply grows **one** assistant entry (`appendStreamedText`).
pub(super) fn grow_assistant(
    state: &mut SessionState,
    assistant_index: &mut Option<usize>,
    delta: &str,
    turn_id: &str,
    reply: &mut String,
) {
    match *assistant_index {
        Some(index) => {
            if let SessionEntry::Assistant { text, .. } = &mut state.record.entries[index] {
                text.push_str(delta);
            }
        }
        None => {
            state.record.entries.push(SessionEntry::Assistant {
                meta: SessionEntryMeta {
                    at: Some(Utc::now().timestamp_millis()),
                    turn_id: Some(turn_id.to_owned()),
                    ..SessionEntryMeta::default()
                },
                text: delta.to_owned(),
            });
            *assistant_index = Some(state.record.entries.len() - 1);
        }
    }
    reply.push_str(delta);
    state.dirty = true;
}

/// A streamed compaction delta grows one assistant entry tagged with
/// the compaction provenance (source `appendStreamedText(text,
/// 'compaction')`): the checkpoint can never read as the turn's
/// answer, and the separate index cell makes the source's merge guard
/// structural.
pub(super) fn grow_compaction_text(
    state: &mut SessionState,
    assistant_index: &mut Option<usize>,
    delta: &str,
    turn_id: Option<&str>,
) {
    match *assistant_index {
        Some(index) => {
            if let SessionEntry::Assistant { text, .. } = &mut state.record.entries[index] {
                text.push_str(delta);
            }
        }
        None => {
            state.record.entries.push(SessionEntry::Assistant {
                meta: SessionEntryMeta {
                    at: Some(Utc::now().timestamp_millis()),
                    turn_id: turn_id.map(str::to_owned),
                    internal: Some(EntryInternal::Compaction),
                    ..SessionEntryMeta::default()
                },
                text: delta.to_owned(),
            });
            *assistant_index = Some(state.record.entries.len() - 1);
        }
    }
    state.dirty = true;
}

/// Thinking grows one reasoning entry, spliced **before** the streamed
/// assistant entry when one exists (`appendStreamedReasoning`); otherwise it
/// appends at the end, and the assistant that follows lands after it.
pub(super) fn grow_reasoning(
    state: &mut SessionState,
    reasoning_index: &mut Option<usize>,
    reasoning_started_at: &mut Option<i64>,
    assistant_index: &mut Option<usize>,
    delta: &str,
    turn_id: Option<&str>,
    internal: Option<EntryInternal>,
) {
    if let Some(index) = *reasoning_index {
        if let SessionEntry::Reasoning { text, .. } = &mut state.record.entries[index] {
            text.push_str(delta);
        }
        state.dirty = true;
        return;
    }
    let entry = SessionEntry::Reasoning {
        meta: SessionEntryMeta {
            at: Some(Utc::now().timestamp_millis()),
            turn_id: turn_id.map(str::to_owned),
            internal,
            ..SessionEntryMeta::default()
        },
        text: delta.to_owned(),
        duration_ms: None,
    };
    let position = match *assistant_index {
        Some(index) => index,
        None => state.record.entries.len(),
    };
    state.record.entries.insert(position, entry);
    *reasoning_index = Some(position);
    *reasoning_started_at = Some(Utc::now().timestamp_millis());
    if let Some(assistant) = assistant_index {
        // The splice shifted the assistant one row down.
        *assistant += 1;
    }
    state.dirty = true;
}

/// The block ends at the next assistant token, a tool call, or the stream's
/// end: stamp `durationMs` and clear the handle (`finishStreamedReasoning`).
pub(super) fn finish_reasoning_block(
    state: &mut SessionState,
    reasoning_index: &mut Option<usize>,
    reasoning_started_at: &mut Option<i64>,
) {
    let (Some(index), Some(started_at)) = (*reasoning_index, *reasoning_started_at) else {
        *reasoning_index = None;
        *reasoning_started_at = None;
        return;
    };
    if let SessionEntry::Reasoning { duration_ms, .. } = &mut state.record.entries[index]
        && duration_ms.is_none()
    {
        *duration_ms = Some((Utc::now().timestamp_millis() - started_at).max(0));
        state.dirty = true;
    }
    *reasoning_index = None;
    *reasoning_started_at = None;
}
