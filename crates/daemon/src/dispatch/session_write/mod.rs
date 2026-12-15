//! The disk-side chat mutations: `session.new`, `session.flush`,
//! `session.add-entry` and the three `runtime.save-*` preference arms.
//!
//! Source: legacy `daemon-host.ts` L3643-3702, `parseSessionEntry`
//! (L4127), `agent-session.ts` `addEntry` / `flushSave` /
//! `setReasoningPreference` (read 2026-11-18). One adaptation: this
//! build has no deferred save queue — every mutation writes here and
//! now, so failures surface at the arm instead of `sessionSaveError`.

use std::path::Path;

use openbutler_protocol::entry::{NoticeTone, SessionEntry};
use openbutler_protocol::session::SessionMeta;
use serde_json::{Map, Value};

use super::{CHAT_NOT_FOUND, DispatchState, Host, SESSION_NOT_YOURS};

use crate::state::{self, SessionRecord};

/// The entry parser (`parseSessionEntry`, L4127) — the whitelist is the
/// contract: fields the source does not copy never enter the record, and
/// an unknown kind is refused with the source's sentence.
pub fn parse_session_entry(value: &Value) -> Result<SessionEntry, String> {
    let Some(entry) = value.as_object() else {
        return Err("Session entry is invalid.".to_owned());
    };
    let kind = entry
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "Session entry is invalid.".to_owned())?;
    match kind {
        "tool" => parse_tool(entry),
        "user" => parse_user(entry),
        "notice" => {
            let text = entry
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "Session entry kind is not supported.".to_owned())?;
            let detail = entry
                .get("detail")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(|value| slice_utf16(value, 2000));
            let tone = match entry.get("tone").and_then(Value::as_str) {
                Some("warn") => Some(NoticeTone::Warn),
                Some("error") => Some(NoticeTone::Error),
                _ => None,
            };
            Ok(SessionEntry::Notice {
                meta: Default::default(),
                text: text.to_owned(),
                detail,
                tone,
                cause: None,
            })
        }
        "assistant" | "reasoning" => {
            let text = entry
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "Session entry kind is not supported.".to_owned())?;
            // The typed union has no `detail` field on these two kinds
            // (`session-store.ts` L74/86) — unlike the source's untyped
            // spread, it is dropped here.
            if kind == "assistant" {
                Ok(SessionEntry::Assistant {
                    meta: Default::default(),
                    text: text.to_owned(),
                })
            } else {
                Ok(SessionEntry::Reasoning {
                    meta: Default::default(),
                    text: text.to_owned(),
                    duration_ms: None,
                })
            }
        }
        _ => Err("Session entry kind is not supported.".to_owned()),
    }
}

fn parse_tool(entry: &Map<String, Value>) -> Result<SessionEntry, String> {
    let input_is_record = entry.get("input").is_some_and(Value::is_object);
    let command_is_string = entry.get("command").is_some_and(Value::is_string);
    let tool_is_string = entry.get("tool").is_some_and(Value::is_string);
    let shape_ok = command_is_string || (input_is_record && tool_is_string);
    let bad = !shape_ok
        || (entry.contains_key("input") && !input_is_record)
        || !entry.get("result").is_some_and(Value::is_string)
        || (entry.contains_key("running") && !entry.get("running").is_some_and(Value::is_boolean))
        || (entry.contains_key("preparing")
            && !entry.get("preparing").is_some_and(Value::is_boolean))
        || (entry.contains_key("tool") && !tool_is_string)
        || (entry.contains_key("toolTitle")
            && !entry.get("toolTitle").is_some_and(Value::is_string))
        || (entry.contains_key("session") && !entry.get("session").is_some_and(Value::is_string));
    if bad {
        return Err("Tool session entry is invalid.".to_owned());
    }
    let input = input_is_record.then(|| {
        entry
            .get("input")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    });
    let command = (!input_is_record).then(|| {
        entry
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    });
    Ok(SessionEntry::Tool {
        meta: Default::default(),
        command,
        input,
        result: entry["result"].as_str().unwrap_or_default().to_owned(),
        running: entry
            .get("running")
            .and_then(Value::as_bool)
            .filter(|value| *value)
            .map(|_| true),
        preparing: entry
            .get("preparing")
            .and_then(Value::as_bool)
            .filter(|value| *value)
            .map(|_| true),
        tool: entry.get("tool").and_then(Value::as_str).map(str::to_owned),
        tool_title: entry
            .get("toolTitle")
            .and_then(Value::as_str)
            .map(str::to_owned),
        session: entry
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_owned),
        duration_ms: None,
        outcome: None,
    })
}

fn parse_user(entry: &Map<String, Value>) -> Result<SessionEntry, String> {
    let text = entry.get("text").and_then(Value::as_str);
    let workspace_root = entry.get("workspaceRoot");
    let image_count = entry.get("imageCount");
    let workspace_ok = workspace_root.is_none_or(Value::is_string);
    let count_ok = image_count.is_none_or(|value| {
        value
            .as_i64()
            .is_some_and(|count| (1..=i64::from(u32::MAX)).contains(&count))
    });
    let (Some(text), true, true) = (text, workspace_ok, count_ok) else {
        return Err("User session entry is invalid.".to_owned());
    };
    Ok(SessionEntry::User {
        meta: Default::default(),
        text: text.to_owned(),
        workspace_root: workspace_root.and_then(Value::as_str).map(str::to_owned),
        image_count: image_count
            .and_then(Value::as_u64)
            .map(|count| count as u32),
        attachments: None,
        source: None,
        event_id: None,
    })
}

/// JS `slice(0, 2000)` semantics — UTF-16 code units, not bytes/chars.
fn slice_utf16(text: &str, units: usize) -> String {
    let mut out = String::new();
    let mut taken = 0;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if taken + width > units {
            break;
        }
        taken += width;
        out.push(ch);
    }
    out
}

/// The shared timestamp authority (`ledger::now_iso`) — this module
/// joins it rather than keeping a second copy.
use crate::ledger::now_iso;

/// The connection's current chat record — `None` on disk reads back as
/// the router's fixed miss sentence.
fn current_record(data_dir: &Path, state: &DispatchState) -> Result<SessionRecord, String> {
    let id = state
        .current_session
        .as_deref()
        .ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let path = state::record_path(data_dir, id).ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    state::read_session_record(&path, id).ok_or_else(|| CHAT_NOT_FOUND.to_owned())
}

/// The explicit pair a fresh chat was opened with: both halves or
/// neither — there is no default provider or model anywhere to fall
/// back to, so an unpaired pick is refused at creation, not at the
/// first turn.
pub(crate) fn pair_pick(
    provider_id: Option<String>,
    model_id: Option<String>,
) -> Result<Option<(String, String)>, String> {
    match (provider_id, model_id) {
        (Some(provider), Some(model)) => Ok(Some((provider, model))),
        (None, None) => Ok(None),
        _ => Err("providerId and modelId must be given together.".to_owned()),
    }
}

/// `createSession` (session-store.ts L254): the fresh draft — hidden from
/// the list until it carries a user message, exactly like the source's
/// unsaved controller from the reader's side.
///
/// The draft carries exactly the pair its opener named (`pick`), or
/// none: a session without a pair refuses its first turn with the
/// naming sentence, never a guessed model.
pub(crate) fn create_draft(
    data_dir: &Path,
    owner_user_id: &str,
    pick: Option<(String, String)>,
) -> SessionRecord {
    let (provider_id, model_id) = pick.unwrap_or_default();
    let now = now_iso();
    let id = crate::id::SESSION.mint();
    if !owner_user_id.is_empty() {
        // Ownership is fail-closed (the repository swallows a failed
        // stamp): the chat stays unowned, never wrongly visible.
        crate::store::sessions::stamp_owner(data_dir, &id, owner_user_id);
    }
    // No directory is pre-filled: a draft names no workspace, so the
    // turn resolves to the sandbox default (the owner's rule - scratch
    // is the junk drawer, never the work surface).
    let workspace_root: Option<String> = None;
    // A fresh session stamps its resolved seed triple at birth:
    // the owner's account seed over the host seed over the
    // built-ins. From here the stamp is the session's authority.
    let seed = crate::agent::context::seed_triple_for(data_dir, owner_user_id);
    SessionRecord {
        meta: SessionMeta {
            project: None,
            version: 1,
            id,
            title: "New session".to_owned(),
            created_at: now.clone(),
            updated_at: now.clone(),
            last_activity_at: Some(now.clone()),
            provider_id,
            model_id,
            reasoning: None,
            show_reasoning: None,
            reasoning_variants: None,
            supports_vision: None,
            reasoning_support: None,
            reasoning_metadata_source: None,
            reasoning_titles: None,
            sandbox_mode: Some(seed.sandbox_mode.into()),
            approval_policy: Some(seed.approval_policy.into()),
            approvals_reviewer: Some(seed.approvals_reviewer.into()),
            workspace_root,
            workspace_id: None,
            context_tokens: None,
            context_estimate_tokens: None,
            context_window_tokens: None,
            key_positions: Some(Map::new()),
            has_user_message: None,
            automatic_wake_held: None,
            preview: None,
            first_user_message: None,
            last_assistant_message: None,
        },
        entries: Vec::new(),
        conversation: Vec::new(),
        conversation_archive: None,
    }
}

/// `session.new` — busy gate, project id check, draft on disk, the
/// connection points at it, and the attach snapshot rides behind the
/// answer (the source's `attachChat`, L1459).
pub fn new_chat(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<(), String> {
    if let Some(executor) = host.executor()
        && state
            .current_session
            .as_deref()
            .is_some_and(|id| executor.is_busy(id))
    {
        return Err("Wait for the current run before creating a new chat.".to_owned());
    }
    let parsed: openbutler_protocol::payloads::session::SessionNewPayload =
        request.parse().map_err(|error| error.to_string())?;
    let pick = pair_pick(parsed.provider_id, parsed.model_id)?;
    let draft = create_draft(data_dir, state.user(), pick);
    let id = draft.meta.id.clone();
    state::save_session(data_dir, &draft, true).map_err(|error| error.to_string())?;
    state.current_session = Some(id.clone());
    // The attach snapshot event for the fresh chat (shared builder).
    let path = state::record_path(data_dir, &id).ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let view = state::read_session_view(&path, &id).ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let (snapshot, runtime, _workspace_root) = chat_snapshot(host, data_dir, view, None);
    queue_attach_event(state, snapshot, runtime);
    Ok(())
}

/// `session.flush` — there is no deferred write to force in this build
/// (every arm writes synchronously); the arm reports the open chat's
/// health: an unreadable or vanished record surfaces the fixed miss.
pub fn flush(data_dir: &Path, state: &DispatchState) -> Result<(), String> {
    current_record(data_dir, state).map(|_| ())
}

/// `session.add-entry` — parse, view-only gate (notices stay
/// postable), stamp, append, persist immediately.
pub fn add_entry(
    data_dir: &Path,
    state: &mut DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<(), String> {
    let payload: openbutler_protocol::payloads::session::SessionAddEntryPayload =
        request.parse().map_err(|error| error.to_string())?;
    let raw = payload
        .entry
        .as_ref()
        .ok_or_else(|| "Session entry is invalid.".to_owned())?;
    let entry = parse_session_entry(raw)?;
    if state.read_only && !matches!(entry, SessionEntry::Notice { .. }) {
        return Err("This subagent session is view-only.".to_owned());
    }
    let id = state
        .current_session
        .as_deref()
        .ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let mut entry = entry;
    let stamp = entry.meta_mut();
    if stamp.at.is_none() {
        stamp.at = Some(chrono::Utc::now().timestamp_millis());
    }
    let is_user = matches!(entry, SessionEntry::User { .. });
    let outcome = state::update_session(data_dir, id, true, |record| {
        record.entries.push(entry);
        if is_user {
            record.meta.last_activity_at = Some(now_iso());
        }
        Ok(true)
    })
    .map_err(|error| error.to_string())?;
    if outcome.is_none() {
        return Err(CHAT_NOT_FOUND.to_owned());
    }
    Ok(())
}

/// `runtime.save-reasoning` — session-scoped by design; a repeat value
/// writes nothing (the source's early return keeps `updatedAt` put).
pub fn save_reasoning(
    data_dir: &Path,
    state: &DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<(), String> {
    let payload: openbutler_protocol::payloads::integrations::RuntimeSaveReasoningPayload =
        request.parse().map_err(|error| error.to_string())?;
    let variant = payload.variant_id;
    let id = state
        .current_session
        .as_deref()
        .ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let outcome = state::update_session(data_dir, id, true, |record| {
        if record.meta.reasoning.as_deref() == Some(variant.as_str()) {
            return Ok(false);
        }
        record.meta.reasoning = Some(variant);
        Ok(true)
    })
    .map_err(|error| error.to_string())?;
    if outcome.is_none() {
        return Err(CHAT_NOT_FOUND.to_owned());
    }
    Ok(())
}

/// `runtime.save-show-reasoning` — the same session-scoped write for the
/// visibility toggle.
pub fn save_show_reasoning(
    data_dir: &Path,
    state: &DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<(), String> {
    let payload: openbutler_protocol::payloads::integrations::RuntimeSaveShowReasoningPayload =
        request.parse().map_err(|error| error.to_string())?;
    let visible = payload.visible;
    let id = state
        .current_session
        .as_deref()
        .ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    let outcome = state::update_session(data_dir, id, true, |record| {
        if record.meta.show_reasoning == Some(visible) {
            return Ok(false);
        }
        record.meta.show_reasoning = Some(visible);
        Ok(true)
    })
    .map_err(|error| error.to_string())?;
    if outcome.is_none() {
        return Err(CHAT_NOT_FOUND.to_owned());
    }
    Ok(())
}

/// `runtime.save-policy` — the caller's account seed axes: only
/// the present axes are written, and only ever to the caller's own
/// row. It seeds new sessions; it never clamps or rewrites an
/// existing session's stamp. A bare call (no axes) writes nothing
/// and answers the current account seed; a write answers the seed
/// as it stands after the write.
pub fn save_policy(
    data_dir: &Path,
    state: &super::DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::integrations::RuntimeSavePolicyPayload =
        request.parse().map_err(|error| error.to_string())?;
    let seed = crate::settings::PolicySeed {
        sandbox_mode: payload.sandbox_mode.map(crate::settings::SandboxMode::from),
        approval_policy: payload
            .approval_policy
            .map(crate::settings::ApprovalPolicy::from),
        approvals_reviewer: payload
            .approvals_reviewer
            .map(crate::settings::ApprovalsReviewer::from),
    };
    let store = crate::auth::UserStore::new(data_dir);
    if !seed.is_empty() {
        let updated = store
            .set_policy_seed(state.user(), seed)
            .map_err(|error| format!("Could not save the policy: {error}"))?;
        if !updated {
            return Err("Could not save the policy: no such account.".to_owned());
        }
    }
    let current = store
        .policy_seed(state.user())
        .map_err(|error| format!("Could not save the policy: {error}"))?;
    Ok(seed_answer(current))
}

/// The account-seed answer: each axis as stored (or `null` when
/// the seed does not speak for it).
fn seed_answer(seed: crate::settings::PolicySeed) -> Value {
    serde_json::json!({
        "sandboxMode": seed.sandbox_mode.map(|mode| mode.as_str()),
        "approvalPolicy": seed.approval_policy.map(|policy| {
            serde_json::to_value(openbutler_protocol::runtime::ApprovalPolicy::from(policy))
                .unwrap_or(Value::Null)
        }),
        "approvalsReviewer": seed.approvals_reviewer.map(|reviewer| reviewer.as_str()),
    })
}

/// `session.set-policy` — stamp axes onto one session: the named
/// session, or the attached one when `sessionId` is absent. Only
/// the provided axes move; the rest keep their stored values. The
/// authority is the attached session itself, or an owned
/// `sessionId` — anything else answers the not-yours sentence.
/// The answer is composed here from the stored stamp after the
/// write.
pub fn set_session_policy(
    data_dir: &Path,
    state: &super::DispatchState,
    request: &openbutler_protocol::DaemonRequest,
) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::integrations::SessionSetPolicyPayload =
        request.parse().map_err(|error| error.to_string())?;
    let id = match &payload.session_id {
        Some(id) => id.clone(),
        None => state
            .current_session
            .clone()
            .ok_or_else(|| CHAT_NOT_FOUND.to_owned())?,
    };
    let is_current = state.current_session.as_deref() == Some(id.as_str());
    if !is_current
        && let Some(ids) = super::owned_session_ids(data_dir, state)
        && !ids.contains(&id)
    {
        return Err(SESSION_NOT_YOURS.to_owned());
    }
    let sandbox_mode = payload.sandbox_mode;
    let approval_policy = payload.approval_policy;
    let approvals_reviewer = payload.approvals_reviewer;
    let mut stored = (None, None, None);
    let outcome = state::update_session(data_dir, &id, true, |record| {
        let mut changed = false;
        if let Some(mode) = sandbox_mode
            && record.meta.sandbox_mode != Some(mode)
        {
            record.meta.sandbox_mode = Some(mode);
            changed = true;
        }
        if let Some(policy) = &approval_policy
            && record.meta.approval_policy.as_ref() != Some(policy)
        {
            record.meta.approval_policy = Some(*policy);
            changed = true;
        }
        if let Some(reviewer) = approvals_reviewer
            && record.meta.approvals_reviewer != Some(reviewer)
        {
            record.meta.approvals_reviewer = Some(reviewer);
            changed = true;
        }
        stored = (
            record.meta.sandbox_mode,
            record.meta.approval_policy,
            record.meta.approvals_reviewer,
        );
        Ok(changed)
    })
    .map_err(|error| error.to_string())?;
    if outcome.is_none() {
        return Err(CHAT_NOT_FOUND.to_owned());
    }
    Ok(serde_json::json!({
        "sessionId": id,
        "sandboxMode": stored.0,
        "approvalPolicy": stored.1,
        "approvalsReviewer": stored.2,
    }))
}

/// The workspace a chat opens in: the record's own root, the configured
/// default, then this daemon's working directory — the source's
/// `resolveInteractiveScope({cwd: process.cwd()})` fallback chain. One
/// authority: the attach snapshot, the attach binding and the
/// `session.load` rebind all resolve through here.
pub(super) fn chat_workspace_root(
    _host: &Host,
    view: &openbutler_protocol::SessionView,
) -> Option<String> {
    // Only a chosen directory counts: a chat that never named one has
    // no workspace root (the sandbox default takes the turn; scratch
    // is never substituted for a workspace).
    view.meta.workspace_root.clone()
}

/// The attach snapshot + runtime: workspace resolution, the tail window
/// (`windowedSnapshotData`, L3824) and a settled run state — the one
/// builder `attach` and `session.new` share.
pub(super) fn chat_snapshot(
    host: &Host,
    data_dir: &Path,
    view: openbutler_protocol::SessionView,
    entries_window: Option<i64>,
) -> (
    openbutler_protocol::session::SessionSnapshotData,
    openbutler_protocol::runtime::RuntimeViewData,
    Option<String>,
) {
    // The bootstrap triple resolves per session — stamp over
    // account seed over host seed — exactly as a turn resolves it;
    // the attach path never reports the host seed alone.
    let host_seed = host
        .settings()
        .as_ref()
        .map(|loaded| loaded.store.policy_triple())
        .unwrap_or_default();
    let policy = crate::agent::context::resolve_policy(host_seed, data_dir, &view.meta);
    let workspace_root = chat_workspace_root(host, &view);
    // The view belongs to this chat: another chat's model must never colour
    // this snapshot.
    let runtime = host.runtime_view(&view.meta.id).unwrap_or_else(|| {
        super::bootstrap_runtime_view(&view.meta, workspace_root.as_deref(), policy)
    });

    let total = view.entries.len() as i64;
    let from = entries_window
        .map(|window| (total - window).max(0))
        .unwrap_or(0);
    let mut windowed = view;
    if entries_window.is_some() {
        let tail = windowed.entries.split_off(from as usize);
        windowed.entries = tail;
    }
    let snapshot = openbutler_protocol::session::SessionSnapshotData {
        session: windowed,
        run: openbutler_protocol::session::RunState {
            busy: false,
            running_turn_id: None,
            pending_approval: None,
            pending_approval_id: None,
            pending_question: None,
            queued_message_count: 0,
            first_queued_message: None,
            queued_messages: Vec::new(),
            session_save_error: None,
            streaming_assistant_index: None,
        },
        entries_from: entries_window.map(|_| from),
        total_entries: entries_window.map(|_| total),
    };
    (snapshot, runtime, workspace_root)
}

/// The attach snapshot event that rides behind the answer (L1459):
/// queued as a pending frame, flushed by the connection after the
/// response is written.
pub(super) fn queue_attach_event(
    state: &mut DispatchState,
    snapshot: openbutler_protocol::session::SessionSnapshotData,
    runtime: openbutler_protocol::runtime::RuntimeViewData,
) {
    if state.sink.is_some() {
        let event = openbutler_protocol::DaemonEvent::Snapshot {
            version: openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            snapshot,
            runtime,
        };
        if let Ok(mut bytes) = serde_json::to_vec(&event) {
            bytes.push(b'\n');
            state.pending_events.push(bytes);
        }
    }
}
