//! `settings.set-policy`: the host seed axes plus the reviewer
//! timeouts and model, behind one atomic write — the successor of
//! the removed `permissions.manage` surface. Answers the composed
//! screen and what this call saved; the client only renders it.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

use super::super::{DispatchState, Host, audit_event, failure, success};
use crate::settings::schema::SettingsStore;
use crate::shape::{kv_line, screen_line};

/// `settings.set-policy` — audited under `audit.permissions_changed`.
pub(crate) fn policy(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match handle(host, data_dir, request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.permissions_changed",
                "set-policy",
                "ok",
                "",
            );
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.permissions_changed",
                "set-policy",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}

fn handle(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    // Parse everything before touching the store: a refused flag
    // leaves no write behind. The axes are closed sets the payload
    // owns; the timeouts stay lenient JSON values here and the
    // ladder below owns their grammar, exactly as it did.
    let payload: openbutler_protocol::payloads::integrations::SetPolicyPayload =
        request.parse().map_err(|error| error.to_string())?;
    let sandbox_mode = payload.sandbox_mode.map(crate::settings::SandboxMode::from);
    let approval_policy = payload
        .approval_policy
        .map(crate::settings::ApprovalPolicy::from);
    let approvals_reviewer = payload
        .approvals_reviewer
        .map(crate::settings::ApprovalsReviewer::from);
    let review_timeout = seconds(payload.review_timeout_seconds.as_ref(), "--review-timeout")?;
    let approval_timeout = seconds(
        payload.approval_timeout_seconds.as_ref(),
        "--approval-timeout",
    )?;
    const REVIEW_MODEL_USAGE: &str =
        "--review-model must be <provider>/<model>, or `none` to reuse the main model.";
    let review_model: Option<Option<(String, String)>> = match &payload.review_model {
        None => None,
        Some(text) if text == "none" || text.is_empty() => Some(None),
        Some(text) => {
            let Some((provider, model)) = text.split_once('/') else {
                return Err(REVIEW_MODEL_USAGE.to_owned());
            };
            if provider.is_empty() || model.is_empty() {
                return Err(REVIEW_MODEL_USAGE.to_owned());
            }
            Some(Some((provider.to_owned(), model.to_owned())))
        }
    };

    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    let mut saved: Vec<&str> = Vec::new();
    if let Some(mode) = sandbox_mode {
        loaded.store.sandbox_mode = mode;
        saved.push("sandboxMode");
    }
    if let Some(policy) = approval_policy {
        loaded.store.approval_policy = policy;
        saved.push("approvalPolicy");
    }
    if let Some(reviewer) = approvals_reviewer {
        loaded.store.approvals_reviewer = reviewer;
        saved.push("approvalsReviewer");
    }
    if let Some(value) = review_timeout {
        loaded.store.auto_review_timeout_seconds = Some(value);
        saved.push("reviewTimeout");
    }
    if let Some(value) = approval_timeout {
        loaded.store.approval_timeout_seconds = Some(value);
        saved.push("approvalTimeout");
    }
    if let Some(binding) = &review_model {
        match binding {
            None => {
                if let Some(roles) = loaded.store.roles.as_mut() {
                    roles.remove("review");
                }
                loaded.store.auto_review_provider = None;
                loaded.store.auto_review_model = None;
            }
            Some((provider, model)) => {
                loaded
                    .store
                    .roles
                    .get_or_insert_with(std::collections::BTreeMap::new)
                    .insert(
                        "review".to_owned(),
                        crate::settings::RoleBinding {
                            provider: provider.clone(),
                            model: model.clone(),
                        },
                    );
                loaded.store.auto_review_provider = Some(provider.clone());
                loaded.store.auto_review_model = Some(model.clone());
            }
        }
        saved.push("reviewModel");
    }
    if !saved.is_empty() {
        crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
        host.reload_settings(data_dir)
            .map_err(|error| error.to_string())?;
    }

    screen(
        &loaded.store,
        &saved,
        review_timeout,
        approval_timeout,
        &review_model,
    )
}

/// The composed screen and answer: the host seed triple, both
/// timeouts and the review model, then one success line per flag
/// this call carried.
fn screen(
    store: &SettingsStore,
    saved: &[&str],
    review_timeout: Option<u64>,
    approval_timeout: Option<u64>,
    review_model: &Option<Option<(String, String)>>,
) -> Result<Value, String> {
    let sandbox_value = sandbox_label(store.sandbox_mode);
    let policy_value = approval_policy_label(store.approval_policy);
    let reviewer_value = reviewer_label(store.approvals_reviewer);
    let review_timeout_value = store
        .auto_review_timeout_seconds
        .map(|value| format!("{value} seconds"))
        .unwrap_or_else(|| "15 seconds (default)".to_owned());
    let approval_timeout_value = store
        .approval_timeout_seconds
        .map(|value| format!("{value} seconds"))
        .unwrap_or_else(|| "120 seconds (default)".to_owned());
    let review_model_value = match (&store.auto_review_provider, &store.auto_review_model) {
        (Some(provider), Some(model)) => format!("{provider}/{model}"),
        _ => "(main model)".to_owned(),
    };

    let mut lines: Vec<Value> = vec![
        kv_line("Sandbox mode", sandbox_value),
        kv_line("Approval policy", policy_value),
        kv_line("Approvals reviewer", reviewer_value),
        kv_line("Auto-review timeout", &review_timeout_value),
        kv_line("Approval timeout", &approval_timeout_value),
        kv_line("Auto-review model", &review_model_value),
        screen_line(
            "info",
            "Workspace paths run without prompts inside the sandbox boundary. Actions outside it follow the approval policy; the reviewer axis decides who answers.",
        ),
        screen_line(
            "info",
            "Danger full access runs without a boundary, and never approval runs without prompts; both are explicit choices, never inherited.",
        ),
    ];
    if saved.contains(&"sandboxMode") {
        lines.push(screen_line(
            "success",
            format!("Saved sandbox mode: {sandbox_value}."),
        ));
    }
    if saved.contains(&"approvalPolicy") {
        lines.push(screen_line(
            "success",
            format!("Saved approval policy: {policy_value}."),
        ));
    }
    if saved.contains(&"approvalsReviewer") {
        lines.push(screen_line(
            "success",
            format!("Saved approvals reviewer: {reviewer_value}."),
        ));
    }
    if let Some(value) = review_timeout
        && saved.contains(&"reviewTimeout")
    {
        lines.push(screen_line(
            "success",
            format!("Auto-review timeout set to {value} seconds."),
        ));
    }
    if let Some(value) = approval_timeout
        && saved.contains(&"approvalTimeout")
    {
        lines.push(screen_line(
            "success",
            format!("Approval timeout set to {value} seconds."),
        ));
    }
    if saved.contains(&"reviewModel") {
        match review_model {
            Some(Some((provider, model))) => lines.push(screen_line(
                "success",
                format!("Auto-review model set to {provider}/{model}."),
            )),
            _ => lines.push(screen_line(
                "success",
                "Auto-review will reuse the main model.",
            )),
        }
    }
    if review_model.is_some() {
        lines.push(screen_line(
            "info",
            "Restart the host for the reviewer model to take effect: openbutler daemon restart",
        ));
    }

    Ok(json!({
        "sandboxMode": store.sandbox_mode.as_str(),
        "approvalPolicy": serde_json::to_value(
            openbutler_protocol::runtime::ApprovalPolicy::from(store.approval_policy)
        )
        .unwrap_or(Value::Null),
        "approvalsReviewer": store.approvals_reviewer.as_str(),
        "reviewTimeout": review_timeout_value,
        "approvalTimeout": approval_timeout_value,
        "reviewModel": review_model_value,
        "saved": saved,
        "lines": lines,
    }))
}

/// One timeout flag: an integer in `5..=600`, or the pinned sentence.
fn seconds(value: Option<&Value>, flag: &str) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(number) = value.as_u64() else {
        return Err(format!(
            "{flag} must be a whole number of seconds between 5 and 600."
        ));
    };
    if !(5..=600).contains(&number) {
        return Err(format!(
            "{flag} must be a whole number of seconds between 5 and 600."
        ));
    }
    Ok(Some(number))
}

fn sandbox_label(mode: crate::settings::SandboxMode) -> &'static str {
    match mode {
        crate::settings::SandboxMode::ReadOnly => {
            "Read-only (gate-level; bound where the backend supports it)"
        }
        crate::settings::SandboxMode::WorkspaceWrite => "Workspace write",
        crate::settings::SandboxMode::DangerFullAccess => "Danger full access",
    }
}

fn approval_policy_label(policy: crate::settings::ApprovalPolicy) -> &'static str {
    match policy {
        crate::settings::ApprovalPolicy::OnRequest => "On request",
        crate::settings::ApprovalPolicy::Never => "Never",
        crate::settings::ApprovalPolicy::Granular(_) => "Granular",
    }
}

fn reviewer_label(reviewer: crate::settings::ApprovalsReviewer) -> &'static str {
    match reviewer {
        crate::settings::ApprovalsReviewer::User => "User",
        crate::settings::ApprovalsReviewer::AutoReview => "Auto-review",
    }
}
