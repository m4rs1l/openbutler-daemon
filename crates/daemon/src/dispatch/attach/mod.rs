//! The `attach` action — the chat path of `attachChat` (daemon-host.ts
//! L3312-3365), moved out of the router because it outgrew it. Returns
//! the response payload; the router wraps it in the envelope.

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::entry::UserEntrySource;
use openbutler_protocol::runtime::LocalClientKind;
use openbutler_protocol::session::{AttachResult, ExecutionHost, WorkspaceKind, WorkspaceView};
use serde_json::{Value, json};

mod acknowledge;

pub(super) use acknowledge::acknowledge_root;

use super::{CHAT_NOT_FOUND, CUSTODIAN_LOAD_ERROR, DispatchState, Host, load_view};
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
    //
    // The six position-stable top fields validate inside `parse`, in
    // this function's historical order; the branch ladder below keeps
    // validating its own fields where it always did.
    let payload: openbutler_protocol::payloads::session::AttachPayload =
        request.parse().map_err(|error| error.to_string())?;
    let client_kind = payload.client_kind;
    // Only a web client may window its attach (L3316) — the window
    // itself is validated in `parse`.
    let entries_window = payload.entries_window;
    let origin_id = payload.origin_id;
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
    let mut selection: Option<ResolvedSelection> = None;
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
        let pick =
            super::session_write::pair_pick(payload.provider_id.clone(), payload.model_id.clone())?;
        let mut draft = super::session_write::create_draft(data_dir, state.user(), pick);
        // An explicit workspaceRoot becomes the draft's workspace (the
        // source passes it into createSession), resolved against its
        // execution site before it lands anywhere.
        if let Some(raw) = request.payload.get("workspaceRoot").and_then(Value::as_str) {
            let resolved = resolve_selection(data_dir, state, raw, origin_id.as_deref())?;
            draft.meta.workspace_root = Some(resolved.root.clone());
            // Stamp the record before the draft lands on disk: the one-shot
            // backfill imports legacy pairs with the machine id and stamps
            // the guard, so it must never claim the pair this selection is
            // about to create — the declared originId would lose to it
            // (faz8a task2: the origin is written once, at selection).
            stamp_workspace(data_dir, state, &resolved)?;
            selection = Some(resolved);
        }
        if let Some(mode) = payload.sandbox_mode {
            draft.meta.sandbox_mode = Some(mode);
        }
        if let Some(policy) = payload.approval_policy {
            draft.meta.approval_policy = Some(policy);
        }
        if let Some(reviewer) = payload.approvals_reviewer {
            draft.meta.approvals_reviewer = Some(reviewer);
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
    stamp_policy_axes(
        data_dir,
        &chat_session_id,
        payload.sandbox_mode,
        payload.approval_policy,
        payload.approvals_reviewer,
    )?;
    attach_session(
        host,
        data_dir,
        state,
        chat_session_id,
        client_kind,
        entries_window,
        origin_id.as_deref(),
        selection,
    )
}

/// One resolved workspace selection: where the root lives, which host
/// runs its tools, and whether that host may be this daemon. Resolved
/// once per fresh selection at attach (spec: workspaceRoot strings
/// become a selection request resolved against the workspace record,
/// not a free-form path the daemon canonicalizes).
#[derive(Debug, Clone)]
struct ResolvedSelection {
    root: String,
    host: ExecutionHost,
    origin: String,
    local_ok: bool,
}

/// Whether a canonical server root sits inside the caller's own
/// account sandbox tree (`<state>-sandbox/<account>/…`) — the
/// container-folder outcome: such a root stamps a Container record,
/// never a daemon-local Client one. The account id must carry the
/// id-token shape before it enters a path.
fn in_account_sandbox(data_dir: &std::path::Path, account_id: &str, canonical_root: &str) -> bool {
    if account_id.is_empty()
        || !account_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return false;
    }
    let tree = crate::sandbox::lifecycle::account_tree(data_dir).join(account_id);
    let tree = std::fs::canonicalize(&tree).unwrap_or(tree);
    // Canonical roots arrive prefix-stripped (canonical_scope_root);
    // the comparison tree canonicalizes to the extended form on
    // Windows — strip it the same way so the prefix test is honest.
    let tree = crate::state::strip_windows_prefix(&tree);
    std::path::Path::new(canonical_root).starts_with(&tree)
}

/// Resolves one fresh workspace selection against its execution site.
/// The origin decides validation: a client machine's root is declared
/// (the daemon cannot canonicalize another machine's filesystem; the
/// executor validates it where the files are), while this daemon's
/// own roots canonicalize here. Local execution is a machine-local
/// fact, not a default a remote connection may claim: only an
/// unrestricted local caller stamps this daemon as the origin
/// machine for a Client root (a named account's own sandbox tree
/// stamps Container instead).
fn resolve_selection(
    data_dir: &std::path::Path,
    state: &DispatchState,
    raw_root: &str,
    origin_id: Option<&str>,
) -> Result<ResolvedSelection, String> {
    let daemon_origin = crate::config::machine_id(data_dir);
    let origin = origin_id
        .map(str::to_owned)
        .unwrap_or_else(|| daemon_origin.clone());
    if origin != daemon_origin {
        let root = raw_root.trim().to_owned();
        if root.is_empty() {
            return Err("Workspace path cannot be empty.".to_owned());
        }
        return Ok(ResolvedSelection {
            root,
            host: ExecutionHost::Client,
            origin,
            local_ok: false,
        });
    }
    if state.remote {
        return Err(
            "A remote workspace runs on its own machine: name its origin executor, or attach from this machine."
                .to_owned(),
        );
    }
    let root = state::canonical_scope_root(raw_root, data_dir)?;
    let host = if in_account_sandbox(data_dir, state.user(), &root) {
        ExecutionHost::Container
    } else {
        ExecutionHost::Client
    };
    // A daemon-local Client root executes tools on this host: only
    // an unrestricted caller (the machine identity or a
    // `sessions.any` holder) may claim it. A named account's own
    // sandbox tree above stays available on any local door; every
    // other host directory is closed to it — the door it arrived
    // through does not widen the claim.
    if host == ExecutionHost::Client && state.session_scope() != super::SessionScope::Unrestricted {
        return Err(
            "A remote workspace runs on its own machine: name its origin executor, or attach from this machine."
                .to_owned(),
        );
    }
    let local_ok = host == ExecutionHost::Client;
    Ok(ResolvedSelection {
        root,
        host,
        origin: daemon_origin,
        local_ok,
    })
}

/// The workspace record this attachment binds to: one row per
/// (owner, root), created on first sight. The pipe's machine identity
/// owns records under the empty owner, like every other host-scoped row.
fn stamp_workspace(
    data_dir: &std::path::Path,
    state: &DispatchState,
    selection: &ResolvedSelection,
) -> Result<WorkspaceView, String> {
    // One rule everywhere: a chosen directory is a selection. Scratch
    // is no longer a workspace kind (the owner's model: the junk
    // drawer never becomes the work surface), so every attach stamps
    // a selected record.
    let record = crate::WorkspaceStore::new(data_dir)
        .upsert(
            state.user(),
            selection.host,
            WorkspaceKind::Selected,
            &selection.root,
            &selection.origin,
            selection.local_ok,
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

/// Persists attach-carried policy axes onto an existing session
/// record (the continued-chat half of decisions 1/4 in the policy
/// design: flags re-stamp the session and the stamp then wins at
/// every later resolution). Absent axes keep their stamped values;
/// a record that changes nothing writes nothing.
fn stamp_policy_axes(
    data_dir: &std::path::Path,
    session_id: &str,
    sandbox_mode: Option<openbutler_protocol::runtime::SandboxMode>,
    approval_policy: Option<openbutler_protocol::runtime::ApprovalPolicy>,
    approvals_reviewer: Option<openbutler_protocol::runtime::ApprovalsReviewer>,
) -> Result<(), String> {
    if sandbox_mode.is_none() && approval_policy.is_none() && approvals_reviewer.is_none() {
        return Ok(());
    }
    crate::state::update_session(data_dir, session_id, true, |record| {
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
        Ok(changed)
    })
    .map_err(|error| error.to_string())?
    .ok_or_else(|| CHAT_NOT_FOUND.to_owned())?;
    Ok(())
}

/// The tail every attach variant shares (L3451-3472): open the record,
/// bind the connection to it, build the payload, subscribe the sink with
/// that session's baseline, and queue the snapshot event. `session_id` is
/// whichever session the variant selected — the requested chat, a fresh
/// isolated draft, or the schedule's persistent record.
#[allow(clippy::too_many_arguments)]
fn attach_session(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    session_id: String,
    client_kind: LocalClientKind,
    entries_window: Option<i64>,
    origin_id: Option<&str>,
    selection: Option<ResolvedSelection>,
) -> Result<Value, String> {
    // The custodian is the machine's own conversation, never a chat a
    // connection opens — the same refusal `session.load` answers, on
    // every attach variant that shares this tail.
    if session_id == crate::state::CUSTODIAN_SESSION_ID {
        return Err(CUSTODIAN_LOAD_ERROR.to_owned());
    }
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
            // A fresh selection arrives resolved by its caller; an
            // existing session's stored root is grandfathered (never
            // refused retroactively): its record keeps the provenance
            // it was stamped with, or resolves fresh below.
            let legacy;
            let selection = match &selection {
                Some(selected) => selected,
                None => {
                    // A legacy attach never earns locality it did not
                    // already have: an existing row's provenance (host,
                    // origin, local_ok) stands verbatim, and a missing
                    // row resolves by the fresh-selection rules — a
                    // remote or scoped caller cannot stamp a
                    // daemon-local claim here either. When resolution
                    // itself fails (a grandfathered root that no
                    // longer exists), the fail-closed shape stamps
                    // instead of refusing the read.
                    let existing = crate::WorkspaceStore::new(data_dir)
                        .list_for_owner(state.user())
                        .ok()
                        .and_then(|rows| rows.into_iter().find(|r| r.root == root));
                    legacy = match existing {
                        Some(record) => ResolvedSelection {
                            root: root.to_owned(),
                            host: record.host,
                            origin: record.origin,
                            local_ok: record.local_ok,
                        },
                        None => match resolve_selection(data_dir, state, root, origin_id) {
                            Ok(resolved) => resolved,
                            Err(_) => ResolvedSelection {
                                root: root.to_owned(),
                                host: ExecutionHost::Client,
                                origin: origin_id.unwrap_or_default().to_owned(),
                                local_ok: false,
                            },
                        },
                    };
                    &legacy
                }
            };
            let workspace = stamp_workspace(data_dir, state, selection)?;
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
        super::session_write::chat_snapshot(host, data_dir, view, entries_window);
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
        state::list_sessions(data_dir, &WorkspaceFilter::Any, &host.logger()).unwrap_or_default();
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
    // not a workspace either. A named root is a fresh selection, resolved
    // against its execution site before anything is stamped.
    let origin_id = request
        .payload
        .get("originId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // Every attachment names what it is attached to (L3365):
    // `isolatedSession !== true` selects nothing.
    let isolated = request.payload.get("isolatedSession") == Some(&json!(true));
    let schedule_id = request.payload.get("scheduleId");
    // Only the isolated variant makes a fresh selection on this path;
    // a schedule attach compares roots (its workspace was chosen when
    // the schedule was created), so its scope root stays the plain
    // canonical comparison string and the ownership check below —
    // not locality resolution — decides who may open it.
    let (selection, scope_root) = if isolated {
        let selected = match request.payload.get("workspaceRoot").and_then(Value::as_str) {
            Some(text) => Some(resolve_selection(
                data_dir,
                state,
                text,
                origin_id.as_deref(),
            )?),
            None => None,
        };
        let root = selected.as_ref().map(|selected| selected.root.clone());
        (selected, root)
    } else {
        // Schedule/worker variants: the named root is only a compare
        // key here (and the custodian gate's input, which runs before
        // the worker ladder as it always did) — canonicalize it as
        // before; no fresh selection is resolved on these paths.
        let root = match request.payload.get("workspaceRoot").and_then(Value::as_str) {
            Some(text) => Some(state::canonical_scope_root(text, data_dir)?),
            None => None,
        };
        (None, root)
    };
    let worker_session = request.payload.get("workerSessionId");
    let running_of = request.payload.get("runningWorkerOf");
    let selected =
        isolated || schedule_id.is_some() || worker_session.is_some() || running_of.is_some();
    if !selected {
        return Err("Choose a chat or a session to attach.".to_owned());
    }
    // The custodian gate lives in `canonical_scope_root`, which every
    // daemon-hosted selection flows through (`resolve_selection`):
    // it refuses the state set (and answers the custodian's own
    // sentence for that directory), so both paths inherit it.
    // Client-hosted roots are declared, not canonicalized here — the
    // executing machine validates them at job time.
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
        let pick = super::session_write::pair_pick(
            request
                .payload
                .get("providerId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            request
                .payload
                .get("modelId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )?;
        let mut draft = super::session_write::create_draft(data_dir, state.user(), pick);
        draft.meta.workspace_root = selection.as_ref().map(|selected| selected.root.clone());
        // Stamp before the draft lands, as on the chat path: the
        // backfill must never claim this selection's pair first.
        if let Some(selected) = &selection {
            let _ = stamp_workspace(data_dir, state, selected)?;
        }
        let id = draft.meta.id.clone();
        state::save_session(data_dir, &draft, true).map_err(|error| error.to_string())?;
        return attach_session(
            host,
            data_dir,
            state,
            id,
            client_kind,
            entries_window,
            origin_id.as_deref(),
            selection,
        );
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
            let pick = super::session_write::pair_pick(
                schedule.provider_id.clone(),
                schedule.model_id.clone(),
            )?;
            let mut record = super::session_write::create_draft(data_dir, state.user(), pick);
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
            None,
        );
    }
    // The selection gate guarantees one of the four names — this is the
    // source answer for anything else (unreachable, defensively).
    Err("Choose a chat or a session to attach.".to_owned())
}
