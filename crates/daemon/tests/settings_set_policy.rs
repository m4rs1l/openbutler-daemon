//! `settings.set-policy` — the host seed axes plus the reviewer
//! timeouts and model behind one atomic write, replacing the
//! removed `permissions.manage` / `permissions.set-mode` surface.
//! The host composes the screen and the saved list; this test pins
//! the one answer a client renders, the persistence through the
//! load→save path, and the absence of the old action names.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{WORKSPACE_KEY, temp_data_dir};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_daemon::settings::load_settings;
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn set_policy(dir: &Path, host: &Host, payload: Value) -> Result<Value, String> {
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new("policy-1", "settings.set-policy");
    if let Value::Object(fields) = payload {
        for (key, value) in fields {
            request.payload.insert(key, value);
        }
    }
    match dispatch::handle(host, dir, &mut state, &request) {
        DaemonResponse::Success { result, .. } => Ok(result),
        DaemonResponse::Failure { error, .. } => Err(error),
    }
}

fn texts(report: &Value) -> Vec<(String, String)> {
    report["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| {
            (
                line["tone"].as_str().unwrap().to_owned(),
                line["text"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn the_default_report_names_the_seed_triple_and_defaults() {
    let dir = temp_data_dir("policy-defaults");
    let host = Host::new();
    let report = set_policy(&dir, &host, json!({})).unwrap();
    assert_eq!(report["sandboxMode"], json!("workspace-write"));
    assert_eq!(report["approvalPolicy"], json!("on-request"));
    assert_eq!(report["approvalsReviewer"], json!("user"));
    assert_eq!(report["reviewTimeout"], json!("15 seconds (default)"));
    assert_eq!(report["approvalTimeout"], json!("120 seconds (default)"));
    assert_eq!(report["reviewModel"], json!("(main model)"));
    assert_eq!(report["saved"], json!([]));
    // Six kv rows, then the two explanations; nothing saved.
    let tones: Vec<&str> = report["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["tone"].as_str().unwrap())
        .collect();
    assert_eq!(
        tones,
        vec![
            "plain", "plain", "plain", "plain", "plain", "plain", "info", "info"
        ]
    );
    let lines = texts(&report);
    assert!(
        lines[0].1.starts_with("  Sandbox mode") && lines[0].1.ends_with("Workspace write"),
        "{}",
        lines[0].1
    );
    assert!(
        lines[1].1.starts_with("  Approval policy") && lines[1].1.ends_with("On request"),
        "{}",
        lines[1].1
    );
    assert!(
        lines[2].1.starts_with("  Approvals reviewer") && lines[2].1.ends_with("User"),
        "{}",
        lines[2].1
    );
}

#[test]
fn axes_timeouts_and_review_model_persist_together() {
    let dir = temp_data_dir("policy-full");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();
    let report = set_policy(
        &dir,
        &host,
        json!({
            "sandboxMode": "danger-full-access",
            "approvalPolicy": "never",
            "approvalsReviewer": "auto-review",
            "reviewTimeoutSeconds": 30,
            "approvalTimeoutSeconds": 60,
            "reviewModel": "mock/vision"
        }),
    )
    .unwrap();
    assert_eq!(report["sandboxMode"], json!("danger-full-access"));
    assert_eq!(report["approvalPolicy"], json!("never"));
    assert_eq!(report["approvalsReviewer"], json!("auto-review"));
    assert_eq!(
        report["saved"],
        json!([
            "sandboxMode",
            "approvalPolicy",
            "approvalsReviewer",
            "reviewTimeout",
            "approvalTimeout",
            "reviewModel"
        ])
    );
    let lines = texts(&report);
    // 6 kv + 2 info + 6 success + restart hint.
    assert_eq!(lines.len(), 15, "{lines:?}");
    assert_eq!(
        lines[8],
        (
            "success".into(),
            "Saved sandbox mode: Danger full access.".into()
        )
    );
    assert_eq!(
        lines[9],
        ("success".into(), "Saved approval policy: Never.".into())
    );
    assert_eq!(
        lines[10],
        (
            "success".into(),
            "Saved approvals reviewer: Auto-review.".into()
        )
    );
    assert_eq!(
        lines[11],
        (
            "success".into(),
            "Auto-review timeout set to 30 seconds.".into()
        )
    );
    assert_eq!(
        lines[12],
        (
            "success".into(),
            "Approval timeout set to 60 seconds.".into()
        )
    );
    assert_eq!(
        lines[13],
        (
            "success".into(),
            "Auto-review model set to mock/vision.".into()
        )
    );
    assert_eq!(lines[14].0, "info");
    assert!(
        lines[14]
            .1
            .starts_with("Restart the host for the reviewer model"),
        "{}",
        lines[14].1
    );

    let stored = load_settings(&dir).unwrap();
    assert_eq!(
        stored.store.sandbox_mode,
        openbutler_daemon::settings::SandboxMode::DangerFullAccess
    );
    assert_eq!(
        stored.store.approval_policy,
        openbutler_daemon::settings::ApprovalPolicy::Never
    );
    assert_eq!(
        stored.store.approvals_reviewer,
        openbutler_daemon::settings::ApprovalsReviewer::AutoReview
    );
    let yaml = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(yaml.contains("sandboxMode: danger-full-access"), "{yaml}");
    assert!(yaml.contains("approvalPolicy: never"), "{yaml}");
    assert!(yaml.contains("approvalsReviewer: auto-review"), "{yaml}");
    assert!(
        !yaml.contains("approvalMode:"),
        "the legacy key is never written again: {yaml}"
    );
    let live = host.settings();
    assert_eq!(
        live.as_ref()
            .expect("live copy")
            .store
            .sandbox_mode
            .as_str(),
        "danger-full-access",
        "the live copy follows the write"
    );
}

#[test]
fn a_subset_write_leaves_the_other_axes_at_their_seed() {
    let dir = temp_data_dir("policy-subset");
    let host = Host::new();
    let report = set_policy(
        &dir,
        &host,
        json!({
            "approvalPolicy": {
                "granular": {
                    "sandboxApproval": false,
                    "rules": true,
                    "mcp": false,
                    "requestPermissions": true,
                    "skillScripts": true
                }
            }
        }),
    )
    .unwrap();
    assert_eq!(report["saved"], json!(["approvalPolicy"]));
    assert_eq!(report["sandboxMode"], json!("workspace-write"));
    assert_eq!(report["approvalsReviewer"], json!("user"));
    assert_eq!(
        report["approvalPolicy"],
        json!({
            "granular": {
                "sandboxApproval": false,
                "rules": true,
                "mcp": false,
                "requestPermissions": true,
                "skillScripts": true
            }
        })
    );
    let stored = load_settings(&dir).unwrap();
    assert_eq!(
        stored.store.approval_policy,
        openbutler_daemon::settings::ApprovalPolicy::Granular(
            openbutler_daemon::settings::GranularPolicy {
                sandbox_approval: false,
                rules: true,
                mcp: false,
                request_permissions: true,
                skill_scripts: true,
            }
        )
    );
    // And the granular object round-trips through the file shape.
    let yaml = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(yaml.contains("sandboxApproval: false"), "{yaml}");
    let reloaded = load_settings(&dir).unwrap();
    assert_eq!(reloaded.store.approval_policy, stored.store.approval_policy);
}

#[test]
fn invalid_axes_and_timeouts_refuse_without_writing() {
    let dir = temp_data_dir("policy-invalid");
    let host = Host::new();
    assert_eq!(
        set_policy(&dir, &host, json!({ "sandboxMode": "yolo" })).unwrap_err(),
        "sandboxMode must be read-only, workspace-write, or danger-full-access."
    );
    assert_eq!(
        set_policy(&dir, &host, json!({ "approvalsReviewer": "robot" })).unwrap_err(),
        "approvalsReviewer must be user or auto-review."
    );
    assert_eq!(
        set_policy(&dir, &host, json!({ "reviewTimeoutSeconds": 4 })).unwrap_err(),
        "--review-timeout must be a whole number of seconds between 5 and 600."
    );
    assert_eq!(
        set_policy(&dir, &host, json!({ "approvalTimeoutSeconds": 601 })).unwrap_err(),
        "--approval-timeout must be a whole number of seconds between 5 and 600."
    );
    assert_eq!(
        set_policy(&dir, &host, json!({ "reviewModel": "no-slash" })).unwrap_err(),
        "--review-model must be <provider>/<model>, or `none` to reuse the main model."
    );
    assert!(
        !dir.join("settings.yaml").exists(),
        "a refused write never lands on disk"
    );
}

#[test]
fn the_review_model_writes_the_role_and_its_legacy_mirrors() {
    let dir = temp_data_dir("policy-review-model");
    let host = Host::new();
    let report = set_policy(&dir, &host, json!({ "reviewModel": "mock/model-x" })).unwrap();
    assert_eq!(report["reviewModel"], json!("mock/model-x"));
    assert_eq!(report["saved"], json!(["reviewModel"]));
    let stored = load_settings(&dir).unwrap();
    let role = stored
        .store
        .roles
        .as_ref()
        .and_then(|roles| roles.get("review"))
        .expect("the review role must be bound");
    assert_eq!(role.provider, "mock");
    assert_eq!(role.model, "model-x");
    assert_eq!(stored.store.auto_review_provider.as_deref(), Some("mock"));
    assert_eq!(stored.store.auto_review_model.as_deref(), Some("model-x"));

    // `none` clears the role and its mirrors: the main model is reused.
    let report = set_policy(&dir, &host, json!({ "reviewModel": "none" })).unwrap();
    assert_eq!(report["reviewModel"], json!("(main model)"));
    let lines = texts(&report);
    assert_eq!(
        lines[lines.len() - 2],
        (
            "success".into(),
            "Auto-review will reuse the main model.".into()
        )
    );
    assert_eq!(lines[lines.len() - 1].0, "info");
    let stored = load_settings(&dir).unwrap();
    assert!(
        stored
            .store
            .roles
            .as_ref()
            .is_none_or(|roles| !roles.contains_key("review"))
    );
    assert!(stored.store.auto_review_provider.is_none());
    assert!(stored.store.auto_review_model.is_none());
}

/// The removed surfaces answer the unknown-action sentence: the
/// names are gone from the router, asserted by absence.
#[test]
fn the_removed_permissions_actions_are_absent() {
    let dir = temp_data_dir("policy-absent");
    let host = Host::new();
    for action in [
        "permissions.manage",
        "permissions.set-mode",
        "runtime.save-approval-mode",
    ] {
        let mut state = common::signed_in_state();
        state.binding_key = Some(WORKSPACE_KEY.to_owned());
        let request = DaemonRequest::new("gone-1", action).with("bindingKey", WORKSPACE_KEY);
        let response = dispatch::handle(&host, &dir, &mut state, &request);
        let DaemonResponse::Failure { error, .. } = response else {
            panic!("{action} must be refused, got {response:?}");
        };
        assert_eq!(error, format!("Unknown IPC action: {action}"));
    }
}
