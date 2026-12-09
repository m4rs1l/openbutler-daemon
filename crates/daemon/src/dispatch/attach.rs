//! The `attach` action — the chat path of `attachChat` (daemon-host.ts
//! L3312-3365), moved out of the router because it outgrew it. Returns
//! the response payload; the router wraps it in the envelope.

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::entry::UserEntrySource;
use openbutler_protocol::runtime::LocalClientKind;
use openbutler_protocol::session::{AttachResult, ExecutionHost, WorkspaceKind, WorkspaceView};
use serde_json::{Value, json};

use super::{CHAT_NOT_FOUND, DispatchState, Host, load_view};
use crate::state::{self, WorkspaceFilter};

/// The chat path of `attachChat` — the two local client kinds are the
/// protocol's own (`LocalClientKind`).
pub fn attach_chat(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: &DaemonRequest,
) -> Result<serde_json::Value, String> {
    // Source: daemon-host.ts attach handler (L3312), chat path.
    // Isolated/schedule/worker/new-chat attachment paths need the
    // runtime and land with it (M2); without one of them this
    // request falls to the source's own refusal.
    let client_kind = match request.payload.get("clientKind") {
        None => LocalClientKind::Terminal,
        Some(value) if *value == json!("terminal") => LocalClientKind::Terminal,
        Some(value) if *value == json!("web") => LocalClientKind::Web,
        Some(_) => {
            return Err("clientKind must be terminal or web.".to_owned());
        }
    };
    // Only a web client may window its attach (L3316).
    let entries_window = match request.payload.get("entriesWindow") {
        _ if client_kind != LocalClientKind::Web => None,
        None | Some(Value::Null) => None,
        Some(value) => {
            let window = value.as_i64().filter(|value| (1..=2000).contains(value));
            match window {
                Some(window) => Some(window),
                None => {
                    return Err("entriesWindow must be an integer between 1 and 2000.".to_owned());
                }
            }
        }
    };
    // validateAttachWorkspaceRoot (L4200): the string gate first, then
    // the absolute-path sentence.
    if let Some(root) = request.payload.get("workspaceRoot") {
        let path = super::require(Some(root), "workspaceRoot", super::MAX_WORKSPACE_PATH_BYTES)?;
        if !std::path::Path::new(&path).is_absolute() {
            return Err(format!(
                "workspaceRoot must be an absolute path on this host (got {path:?}). Omit workspaceRoot to use this host's default workspace."
            ));
        }
    }
    // The origin machine rides the selection (spec: remote client
    // executor, faz8a task2): at most 64 ASCII bytes, and absent means
    // this daemon stamps its own machine id — the client never becomes
    // the source of truth by omission.
    let origin_id = match request.payload.get("originId") {
        None => None,
        Some(value) => {
            let origin = super::require(Some(value), "originId", 64)?;
            if !origin.is_ascii() {
                return Err("originId must be ASCII.".to_owned());
            }
            Some(origin)
        }
    };
    // isolatedSession: any boolean or absent (L3327).
    if let Some(value) = request.payload.get("isolatedSession")
        && !value.is_boolean()
    {
        return Err("isolatedSession must be a boolean.".to_owned());
    }
    // newChatSession: exactly `true` or absent (L3346).
    if let Some(value) = request.payload.get("newChatSession")
        && value != &json!(true)
    {
        return Err("newChatSession must be true.".to_owned());
    }
    let has_chat = request.payload.get("chatSessionId").is_some();
    let has_new = request.payload.get("newChatSession") == Some(&json!(true));
    if has_chat && has_new {
        return Err("Choose an existing chat or a new chat.".to_owned());
    }
    // The chat branch carries its exclusions (L3335) and the projectId
    // shape (L3342): a new chat is the chat branch too (L3330).
    if (has_chat || has_new)
        && (request.payload.get("isolatedSession").is_some()
            || request.payload.get("scheduleId").is_some()
            || request.payload.get("workerSessionId").is_some()
            || request.payload.get("runningWorkerOf").is_some())
    {
        return Err(
            "A chat attachment cannot also select a custodian, worker, or background session."
                .to_owned(),
        );
    }
    if (has_chat || has_new)
        && request
            .payload
            .get("projectId")
            .is_some_and(|value| !value.is_null() && !value.is_string())
    {
        return Err("Invalid project ID.".to_owned());
    }
    // Non-chat attachments run the source's variant ladder (L3365-3440):
    // selection, custodian workspace, worker views, schedule lookup.
    if !has_chat && !has_new {
        return attach_non_chat(host, data_dir, state, client_kind, entries_window, request);
    }
    // Chat path: an existing chat by id, or a fresh chat draft. The
    // source opens a new chat through `createSession` (L1377) on the
    // session runtime; this build opens it through the same disk draft
    // `session.new` uses — same record shape, same snapshot event, and M2
    // swaps only the creator.
    let chat_session_id = if has_new {
        // The busy gate `session.new` carries: creating a new chat never
        // abandons a running one.
        if let Some(executor) = host.executor()
            && state
                .current_session
                .as_deref()
                .is_some_and(|id| executor.is_busy(id))
        {
            return Err("Wait for the current run before creating a new chat.".to_owned());
        }
        let mut draft = super::session_write::create_draft(host, data_dir, state.user());
        // An explicit workspaceRoot becomes the draft's workspace (the
        // source passes it into createSession).
        if let Some(root) = request.payload.get("workspaceRoot").and_then(Value::as_str) {
            draft.meta.workspace_root = Some(state::canonical_scope_root(root, data_dir)?);
        }
        // Stamp the record before the draft lands on disk: the one-shot
        // backfill imports legacy pairs with the machine id and stamps
        // the guard, so it must never claim the pair this selection is
        // about to create — the declared originId would lose to it
        // (faz8a task2: the origin is written once, at selection).
        if let Some(root) = draft.meta.workspace_root.clone() {
            stamp_workspace(data_dir, state, &root, origin_id.as_deref())?;
        }
        let id = draft.meta.id.clone();
        state::save_session(data_dir, &draft, true).map_err(|error| error.to_string())?;
        id
    } else {
        // The gate above guarantees the id on this branch; the source
        // answer stands if the impossible shape ever reaches here.
        let Some(chat_value) = request.payload.get("chatSessionId") else {
            return Err("Choose a chat or a session to attach.".to_owned());
        };
        super::require(Some(chat_value), "chatSessionId", 64)?
    };
    // Ownership scope on the chat path: a member attaches only what it
    // owns; the fresh-draft branch above stamped its own row already.
    if let Some(ids) = super::owned_session_ids(data_dir, state)
        && !ids.contains(&chat_session_id)
    {
        return Err(super::SESSION_NOT_YOURS.to_owned());
    }
    attach_session(
        host,
        data_dir,
        state,
        chat_session_id,
        client_kind,
        entries_window,
        origin_id.as_deref(),
    )
}

/// The workspace record this attachment binds to: one row per
/// (owner, root), created on first sight. The pipe's machine identity
/// owns records under the empty owner, like every other host-scoped row.
fn stamp_workspace(
    data_dir: &std::path::Path,
    state: &DispatchState,
    root: &str,
    origin_id: Option<&str>,
) -> Result<WorkspaceView, String> {
    // One rule everywhere: a chosen directory is a selection. Scratch
    // is no longer a workspace kind (the owner's model: the junk
    // drawer never becomes the work surface), so every attach stamps
    // a selected record.
    let kind = WorkspaceKind::Selected;
    let origin = origin_id
        .map(str::to_owned)
        .unwrap_or_else(|| crate::config::machine_id(data_dir));
    let record = crate::WorkspaceStore::new(data_dir)
        .upsert(
            state.user(),
            ExecutionHost::Client,
            kind,
            root,
            &origin,
            crate::auth::now_ms(),
        )
        .map_err(|error| error.to_string())?;
    Ok(WorkspaceView {
        id: record.id,
        host: record.host,
        kind: record.kind,
        root: record.root,
        root_warning_ack: record.root_warning_acknowledged_at,
    })
}

/// The tail every attach variant shares (L3451-3472): open the record,
/// bind the connection to it, build the payload, subscribe the sink with
/// that session's baseline, and queue the snapshot event. `session_id` is
/// whichever session the variant selected — the requested chat, a fresh
/// isolated draft, or the schedule's persistent record.
fn attach_session(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    session_id: String,
    client_kind: LocalClientKind,
    entries_window: Option<i64>,
    origin_id: Option<&str>,
) -> Result<Value, String> {
    let Some(mut view) = load_view(data_dir, &session_id) else {
        return Err(CHAT_NOT_FOUND.to_owned());
    };

    // Bind the attachment to its workspace record: one row per
    // (owner, root), stamped before the snapshot so the answer and the
    // disk carry the same id. No chosen directory means no workspace
    // at all - nothing to stamp, no id on the session, and the turn
    // resolves to the sandbox default (scratch is never stamped as a
    // workspace).
    let effective_root = super::session_write::chat_workspace_root(host, &view);
    let workspace = match effective_root.as_deref() {
        Some(root) => {
            let workspace = stamp_workspace(data_dir, state, root, origin_id)?;
            view.meta.workspace_id = Some(workspace.id.clone());
            crate::state::update_session(data_dir, &session_id, true, |record| {
                if record.meta.workspace_id.as_deref() == Some(workspace.id.as_str()) {
                    return Ok(false);
                }
                record.meta.workspace_id = Some(workspace.id.clone());
                Ok(true)
            })
            .map_err(|error| error.to_string())?
            .ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
            Some(workspace)
        }
        None => None,
    };

    state.current_session = Some(session_id.clone());
    state.client_kind = Some(match client_kind {
        LocalClientKind::Web => UserEntrySource::Web,
        LocalClientKind::Terminal => UserEntrySource::Terminal,
    });

    let (snapshot, runtime, workspace_root) =
        super::session_write::chat_snapshot(host, view, entries_window);
    // The connection binds to its workspace when it has one, and to
    // the session itself when it does not: the echo must always
    // exist, or every gated action after a rootless attach would
    // fail the binding gate.
    let binding = workspace_root.clone().unwrap_or_else(|| session_id.clone());
    // The connection's binding (L3461: bindingKey = workspace.root):
    // the key the response hands out and every later action must echo.
    state.binding_key = Some(binding.clone());
    // The picker rides the answer, so it takes the same scope
    // `session.list` applies: a member's attach carries only its rows.
    let mut saved_sessions =
        state::list_sessions(data_dir, &WorkspaceFilter::Any).unwrap_or_default();
    if let Some(ids) = super::owned_session_ids(data_dir, state) {
        saved_sessions.retain(|summary| ids.contains(&summary.id));
    }
    let result = AttachResult {
        host_entry: std::env::current_exe()
            .ok()
            .map(|path| path.display().to_string()),
        host_build_id: Some(None), // source run, no build id
        session_attachments: Some(true),
        binding_key: Some(binding),
        client_kind: Some(client_kind),
        snapshot: snapshot.clone(),
        runtime: runtime.clone(),
        saved_sessions,
        workspace,
    };
    if let Some(sink) = state.sink.clone() {
        let baseline = crate::agent::events::PublishSnapshot {
            session: snapshot.session.clone(),
            run: snapshot.run.clone(),
        };
        state.subscription = Some(host.fanout_handle().subscribe_owned_with_baseline(
            &session_id,
            sink,
            baseline,
        ));
    }
    super::session_write::queue_attach_event(state, snapshot, runtime);
    let mut value = serde_json::to_value(result)
        .map_err(|_| "The attach response could not be serialized.".to_owned())?;
    // The informed root warning rides along on the answer (spec: it
    // never blocks, the client shows it once and acks it).
    if let Some(view) = value.get("workspace").cloned()
        && let Some(sentence) = crate::workspace_warning::root_warning_for(&view)
    {
        value["rootWarning"] = serde_json::json!(sentence);
    }
    Ok(value)
}

/// The non-chat ladder (daemon-host.ts L3365-3440): every attachment
/// names what it attaches to, then the custodian workspace, the
/// worker-view gates, the worker id ladders, and the schedule lookup.
/// Validation is the source's, in the source's order; a passing ladder
/// opens the session the variant names — a fresh private record for
/// `isolatedSession`, the schedule's persistent record for `scheduleId` —
/// and binds the connection to it through the shared attach tail.
fn attach_non_chat(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    client_kind: LocalClientKind,
    entries_window: Option<i64>,
    request: &DaemonRequest,
) -> Result<Value, String> {
    // scopeRoot (L3326): only what the client names. An attachment that names
    // no directory makes no workspace claim, so there is nothing to compare
    // and nothing to invent — the directory the daemon happens to run in is
    // not a workspace either.
    let scope_root = match request.payload.get("workspaceRoot").and_then(Value::as_str) {
        Some(text) => Some(state::canonical_scope_root(text, data_dir)?),
        None => None,
    };

    // Every attachment names what it is attached to (L3365):
    // `isolatedSession !== true` selects nothing.
    let isolated = request.payload.get("isolatedSession") == Some(&json!(true));
    let schedule_id = request.payload.get("scheduleId");
    let worker_session = request.payload.get("workerSessionId");
    let running_of = request.payload.get("runningWorkerOf");
    let selected =
        isolated || schedule_id.is_some() || worker_session.is_some() || running_of.is_some();
    if !selected {
        return Err("Choose a chat or a session to attach.".to_owned());
    }
    // The custodian gate lives in `canonical_scope_root`: the one choke
    // point every root selection flows through refuses the state set
    // (and answers the custodian's own sentence for that directory),
    // so both the chat and the non-chat paths inherit it.
    // The worker-view gates (L3376-3384).
    if worker_session.is_some() && running_of.is_some() {
        return Err("Choose one worker view mode.".to_owned());
    }
    let worker_view = worker_session.is_some() || running_of.is_some();
    if worker_view && (isolated || schedule_id.is_some()) {
        return Err("A worker view cannot also open an isolated or schedule session.".to_owned());
    }
    if schedule_id.is_some() && isolated {
        return Err("A schedule session cannot also be an isolated one-shot session.".to_owned());
    }
    // The worker id ladders (L3388-3404): no live worker exists without
    // the M2 runtime, so the settled path decides — and this build has no
    // worker ledger, which is exactly `readWorkerRecord` returning null.
    if let Some(worker_id) = worker_session {
        super::require(Some(worker_id), "workerSessionId", 128)?;
        return Err("That session is not a subagent worker.".to_owned());
    }
    if let Some(parent_id) = running_of {
        super::require(Some(parent_id), "runningWorkerOf", 128)?;
        // `runningWorkerId` (worker-service.ts L286) scans the workers
        // map; nothing in this build runs a worker of any parent.
        return Err("That subagent is not running right now.".to_owned());
    }
    // The isolated variant opens a private session (L3414): a fresh
    // record in the claimed workspace — the named scope or the draft's
    // own scratch — hidden until it carries a message, then the shared
    // tail binds the connection to it.
    if isolated {
        let mut draft = super::session_write::create_draft(host, data_dir, state.user());
        draft.meta.workspace_root = scope_root.clone();
        let id = draft.meta.id.clone();
        state::save_session(data_dir, &draft, true).map_err(|error| error.to_string())?;
        return attach_session(host, data_dir, state, id, client_kind, entries_window, None);
    }
    // The schedule lookup (L3420-3436): the id limit, then the record,
    // then the workspace compare — a passing lookup opens the schedule's
    // own persistent session (L3436) under the ledger key the runner
    // mints, so the viewer and the firing meet in one session.
    if let Some(value) = schedule_id {
        let id = super::require(Some(value), "scheduleId", 64)?;
        let schedules = state::schedules::load(data_dir).map_err(|error| error.to_string())?;
        let Some(schedule) = schedules.iter().find(|schedule| schedule.id == id) else {
            return Err("The schedule does not belong to the requested workspace.".to_owned());
        };
        if let Some(scope_root) = &scope_root {
            let root = state::canonical_scope_root(&schedule.workspace_root, data_dir)?;
            if !super::binding_key_eq(&root, scope_root) {
                return Err("The schedule does not belong to the requested workspace.".to_owned());
            }
        }
        let session_id = {
            let writer =
                crate::ledger::LedgerWriter::open(data_dir).map_err(|error| error.to_string())?;
            crate::schedule::pump::persistent_session_id(&writer, data_dir, schedule)?
        };
        // Ownership scope on the schedule path, the same rule the chat
        // path applies: a connection scoped to its own sessions never
        // reaches a schedule's conversation, and the record creation
        // below stays out of its hands.
        if let Some(ids) = super::owned_session_ids(data_dir, state)
            && !ids.contains(&session_id)
        {
            return Err(super::SESSION_NOT_YOURS.to_owned());
        }
        // The record opens on first use exactly as the runner creates it
        // (pump.rs): same helper, same workspace, same hidden shape —
        // whichever side arrives first writes the same record.
        if state::record_path(data_dir, &session_id).is_none() {
            let mut record = super::session_write::create_draft(host, data_dir, state.user());
            record.meta.id = session_id.clone();
            record.meta.workspace_root = Some(state::canonical_scope_root(
                &schedule.workspace_root,
                data_dir,
            )?);
            state::save_session(data_dir, &record, true).map_err(|error| error.to_string())?;
        }
        return attach_session(
            host,
            data_dir,
            state,
            session_id,
            client_kind,
            entries_window,
            None,
        );
    }
    // The selection gate guarantees one of the four names — this is the
    // source answer for anything else (unreachable, defensively).
    Err("Choose a chat or a session to attach.".to_owned())
}
