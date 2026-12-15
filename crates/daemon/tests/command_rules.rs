//! `rules.manage` pins: the account authority matrix (own / other /
//! machine / unsigned / host scope), the add/list/remove round trip,
//! and the gate's three decisions over a real `shell` definition —
//! forbidden refuses with the rule's sentence, prompt surfaces in
//! the rules category, allow skips the prompt.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

mod common;

use common::temp_data_dir;
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_daemon::settings::{ApprovalPolicy, GranularPolicy, PolicyTriple, SandboxMode};
use openbutler_daemon::tool_runtime::catalog::create_shell_tool;
use openbutler_daemon::tool_runtime::execution::ExecutionHost;
use openbutler_daemon::tool_runtime::pipeline::{
    GateDecision, GateReason, ToolCallContext, ToolDefinition, assess,
};
use openbutler_daemon::tool_runtime::workspace_scope::WorkspaceScope;
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn seed_admin(dir: &Path, username: &str) -> String {
    UserStore::new(dir)
        .create(username, "correct horse battery")
        .expect("seed admin")
        .id
}

fn seed_member(dir: &Path, username: &str) -> String {
    UserStore::new(dir)
        .add(username, "correct horse battery", "member")
        .expect("seed member")
        .id
}

/// A signed-in member connection holding the identity key only — the
/// catalog gate for `rules.manage`.
fn member_state(account_id: &str) -> DispatchState {
    let mut state = DispatchState::new();
    state.set_actor("ses-member-test");
    state.set_remote(true);
    state.set_user(account_id);
    state.set_role("member");
    state.set_capabilities(
        [openbutler_protocol::Capability::Identity.as_str()]
            .iter()
            .map(|key| (*key).to_owned()),
    );
    state
}

fn machine_state() -> DispatchState {
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    state
}

fn call_as(host: &Host, dir: &Path, state: &mut DispatchState, payload: Value) -> DaemonResponse {
    let mut request = DaemonRequest::new("r1", "rules.manage");
    if let Value::Object(fields) = payload {
        for (key, value) in fields {
            request.payload.insert(key, value);
        }
    }
    dispatch::handle(host, dir, state, &request)
}

fn ok(host: &Host, dir: &Path, state: &mut DispatchState, payload: Value) -> Value {
    match call_as(host, dir, state, payload) {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got {error}"),
    }
}

fn refusal(host: &Host, dir: &Path, state: &mut DispatchState, payload: Value) -> String {
    match call_as(host, dir, state, payload) {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got {result}"),
    }
}

fn add_payload(pattern: Value, decision: &str) -> Value {
    json!({ "command": "add", "pattern": pattern, "decision": decision })
}

#[test]
fn a_member_manages_only_their_own_rules() {
    let dir = temp_data_dir("rules-own");
    let _alice = seed_admin(&dir, "alice");
    let bob = seed_member(&dir, "bob");
    let host = Host::new();
    let mut member = member_state(&bob);

    let added = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "add", "pattern": [["git"], ["status"]], "decision": "allow", "justification": "read only" }),
    );
    let rule_id = added["id"].as_str().expect("rule id").to_owned();
    assert_eq!(added["decision"], "allow");
    assert_eq!(added["justification"], "read only");

    let listed = ok(&host, &dir, &mut member, json!({ "command": "list" }));
    let rules = listed["rules"].as_array().expect("rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["id"], rule_id);
    assert_eq!(rules[0]["pattern"], json!([["git"], ["status"]]));
    assert!(
        rules[0].get("account").is_none(),
        "own-account listings carry no account: {listed}"
    );

    // Naming another account is refused, by the pinned sentence.
    let refused = refusal(
        &host,
        &dir,
        &mut member,
        json!({ "command": "add", "account": "alice", "pattern": [["rm"]], "decision": "forbidden" }),
    );
    assert_eq!(refused, "Cannot manage another account's command rules.");

    // Naming oneself is the own account, allowed.
    let _ = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "add", "account": "bob", "pattern": [["ls"]], "decision": "prompt" }),
    );
    assert_eq!(
        ok(&host, &dir, &mut member, json!({ "command": "list" }))["rules"]
            .as_array()
            .expect("rules")
            .len(),
        2
    );

    // Remove round-trips; an unknown id refuses by name.
    let removed = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "remove", "ruleId": rule_id }),
    );
    assert_eq!(removed["removed"], true);
    let refused = refusal(
        &host,
        &dir,
        &mut member,
        json!({ "command": "remove", "ruleId": rule_id }),
    );
    assert_eq!(
        refused,
        format!("Command rule {rule_id} is not configured.")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_machine_call_names_any_account_or_the_host_scope() {
    let dir = temp_data_dir("rules-machine");
    let _alice = seed_admin(&dir, "alice");
    let bob = seed_member(&dir, "bob");
    let host = Host::new();
    let mut machine = machine_state();

    // Naming an account: the answer carries the named account.
    let _ = ok(
        &host,
        &dir,
        &mut machine,
        json!({ "command": "add", "account": "bob", "pattern": [["rm"], ["-rf"]], "decision": "forbidden" }),
    );
    let listed = ok(
        &host,
        &dir,
        &mut machine,
        json!({ "command": "list", "account": "bob" }),
    );
    let rules = listed["rules"].as_array().expect("rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["account"], "bob");

    // Unnamed, the machine manages the host scope its own sessions
    // evaluate against; bob's list does not see it.
    let _ = ok(
        &host,
        &dir,
        &mut machine,
        json!({ "command": "add", "pattern": [["sudo"]], "decision": "prompt" }),
    );
    let host_rules = ok(&host, &dir, &mut machine, json!({ "command": "list" }));
    assert_eq!(
        host_rules["rules"].as_array().expect("rules").len(),
        1,
        "{host_rules}"
    );
    assert!(host_rules["rules"][0].get("account").is_none());
    let mut member = member_state(&bob);
    let bob_rules = ok(&host, &dir, &mut member, json!({ "command": "list" }));
    assert_eq!(bob_rules["rules"].as_array().expect("rules").len(), 1);

    // An unknown account name refuses by name.
    let refused = refusal(
        &host,
        &dir,
        &mut machine,
        json!({ "command": "list", "account": "nobody" }),
    );
    assert_eq!(refused, "Unknown account \"nobody\".");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unsigned_callers_are_refused() {
    let dir = temp_data_dir("rules-unsigned");
    let _alice = seed_admin(&dir, "alice");
    let host = Host::new();

    // No session, no keys: the catalog gate refuses with sign-in.
    let mut anonymous = DispatchState::new();
    let refused = refusal(&host, &dir, &mut anonymous, json!({ "command": "list" }));
    assert!(refused.contains("sign in first"), "{refused}");

    // Holding the identity key but no account and no machine
    // identity: the handler refuses in its own words.
    let mut keyed = DispatchState::new();
    keyed.set_capabilities(
        [openbutler_protocol::Capability::Identity.as_str()]
            .iter()
            .map(|key| (*key).to_owned()),
    );
    let refused = refusal(&host, &dir, &mut keyed, json!({ "command": "list" }));
    assert_eq!(refused, "Command rules need a signed-in account.");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn malformed_adds_refuse_at_the_protocol_shape() {
    let dir = temp_data_dir("rules-shape");
    let alice = seed_admin(&dir, "alice");
    let host = Host::new();
    let mut member = member_state(&alice);

    // Missing decision: the payload shape refuses before storage.
    let _ = refusal(
        &host,
        &dir,
        &mut member,
        json!({ "command": "add", "pattern": [["git"]] }),
    );
    // An empty position list is out of bounds.
    let _ = refusal(&host, &dir, &mut member, add_payload(json!([]), "allow"));
    // Nothing landed.
    let listed = ok(&host, &dir, &mut member, json!({ "command": "list" }));
    assert!(listed["rules"].as_array().expect("rules").is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

// --- the gate --------------------------------------------------------------

fn shell_context(
    dir: &Path,
    account_id: &str,
    command: &str,
    policy: PolicyTriple,
) -> ToolCallContext {
    // The workspace is a sibling of the data directory, never inside
    // it: the real shell scope reads the data dir's whole subtree
    // as the state set.
    let workspace = workspace_of(dir);
    std::fs::create_dir_all(&workspace).expect("workspace");
    ToolCallContext::new(
        json!({ "command": command }),
        policy,
        workspace.clone(),
        ExecutionHost::Client,
        workspace.join("scratch"),
        dir.to_path_buf(),
        "ses-rules-test".to_owned(),
        None,
    )
    .expect("plain shell input")
    .with_account(account_id.to_owned())
    .with_native_boundary(true)
    .with_local_ok(true)
}

fn workspace_of(dir: &Path) -> std::path::PathBuf {
    let name = dir
        .file_name()
        .expect("data dir name")
        .to_string_lossy()
        .into_owned();
    dir.parent().unwrap_or(dir).join(format!("{name}-ws"))
}

fn assess_command(
    dir: &Path,
    account_id: &str,
    command: &str,
    policy: PolicyTriple,
) -> GateDecision {
    let definition = create_shell_tool(&workspace_of(dir), None);
    let context = shell_context(dir, account_id, command, policy);
    assess(&definition, &context)
}

fn seed_rule(dir: &Path, account: &str, pattern: Value, decision: &str, justification: &str) {
    let host = Host::new();
    let mut machine = machine_state();
    let mut payload = add_payload(pattern, decision);
    payload
        .as_object_mut()
        .expect("payload object")
        .insert("account".to_owned(), json!(account));
    if !justification.is_empty() {
        payload
            .as_object_mut()
            .expect("payload object")
            .insert("justification".to_owned(), json!(justification));
    }
    let _ = ok(&host, dir, &mut machine, payload);
}

#[test]
fn forbidden_refuses_with_the_justification_sentence() {
    let dir = temp_data_dir("rules-gate-forbidden");
    let alice = seed_admin(&dir, "alice");
    seed_rule(
        &dir,
        "alice",
        json!([["rm"], ["-rf"]]),
        "forbidden",
        "Recursive deletes are never approved for this account.",
    );

    let decision = assess_command(&dir, &alice, "rm -rf build", PolicyTriple::WORKSPACE);
    assert_eq!(
        decision,
        GateDecision::Refused {
            message:
                "Refused by a command rule: Recursive deletes are never approved for this account."
                    .to_owned()
        }
    );
    // Hyphen tokens match wholly: `-r` alone does not trip the rule.
    assert_eq!(
        assess_command(&dir, &alice, "rm -r build", PolicyTriple::WORKSPACE),
        GateDecision::AutoApproved
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prompt_surfaces_in_the_rules_category_until_granular_turns_it_off() {
    let dir = temp_data_dir("rules-gate-prompt");
    let alice = seed_admin(&dir, "alice");
    seed_rule(&dir, "alice", json!([["git"], ["push"]]), "prompt", "");

    // On-request asks, as a manual review (reviewer routing unchanged).
    assert_eq!(
        assess_command(
            &dir,
            &alice,
            "git push origin main",
            PolicyTriple::WORKSPACE
        ),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );
    // Never runs: no prompt ever surfaces under that policy.
    assert_eq!(
        assess_command(
            &dir,
            &alice,
            "git push origin main",
            PolicyTriple {
                sandbox_mode: SandboxMode::WorkspaceWrite,
                approval_policy: ApprovalPolicy::Never,
                approvals_reviewer: PolicyTriple::WORKSPACE.approvals_reviewer,
            }
        ),
        GateDecision::AutoApproved
    );
    // Granular with rules off auto-rejects with the pinned sentence.
    let granular_off = PolicyTriple {
        sandbox_mode: SandboxMode::WorkspaceWrite,
        approval_policy: ApprovalPolicy::Granular(GranularPolicy {
            sandbox_approval: true,
            rules: false,
            mcp: true,
            request_permissions: true,
            skill_scripts: true,
        }),
        approvals_reviewer: PolicyTriple::WORKSPACE.approvals_reviewer,
    };
    assert_eq!(
        assess_command(&dir, &alice, "git push origin main", granular_off),
        GateDecision::Refused {
            message: "Refused by this session's approval policy: command rule approvals are off."
                .to_owned()
        }
    );
    // Granular with rules on surfaces the prompt again.
    let granular_on = PolicyTriple {
        approval_policy: ApprovalPolicy::Granular(GranularPolicy {
            rules: true,
            ..GranularPolicy::default()
        }),
        ..PolicyTriple::WORKSPACE
    };
    assert_eq!(
        assess_command(&dir, &alice, "git push origin main", granular_on),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn allow_skips_the_prompt_without_widening_anything_else() {
    let dir = temp_data_dir("rules-gate-allow");
    let alice = seed_admin(&dir, "alice");
    seed_rule(&dir, "alice", json!([["git"], ["status"]]), "allow", "");
    seed_rule(&dir, "alice", json!([["git"], ["push"]]), "prompt", "");
    seed_rule(
        &dir,
        "alice",
        json!([["git"], ["push"], ["--force"]]),
        "forbidden",
        "Force-pushes are refused.",
    );

    // On an unbounded host the in-workspace shell would ask (the
    // unbounded-shell exception); the allow rule skips that prompt.
    let definition = create_shell_tool(&workspace_of(&dir), None);
    let unbounded = shell_context(&dir, &alice, "git status", PolicyTriple::WORKSPACE)
        .with_native_boundary(false);
    assert_eq!(assess(&definition, &unbounded), GateDecision::AutoApproved);

    // Precedence across the three decisions on one prefix family.
    assert_eq!(
        assess_command(
            &dir,
            &alice,
            "git push origin main",
            PolicyTriple::WORKSPACE
        ),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );
    assert_eq!(
        assess_command(&dir, &alice, "git push --force", PolicyTriple::WORKSPACE),
        GateDecision::Refused {
            message: "Refused by a command rule: Force-pushes are refused.".to_owned()
        }
    );
    // Forbidden refuses even under `never`: it is a hard refusal, not
    // a prompt category.
    let never = PolicyTriple {
        approval_policy: ApprovalPolicy::Never,
        ..PolicyTriple::WORKSPACE
    };
    assert!(matches!(
        assess_command(&dir, &alice, "git push --force", never),
        GateDecision::Refused { .. }
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn host_scope_rules_apply_to_machine_sessions_only() {
    let dir = temp_data_dir("rules-gate-host");
    let alice = seed_admin(&dir, "alice");
    let host = Host::new();
    let mut machine = machine_state();
    let _ = ok(
        &host,
        &dir,
        &mut machine,
        json!({ "command": "add", "pattern": [["sudo"]], "decision": "forbidden", "justification": "No privilege escalation." }),
    );

    // A machine session (no owner account) evaluates the host scope.
    let machine_ctx = shell_context(&dir, "", "sudo make install", PolicyTriple::WORKSPACE);
    let definition = create_shell_tool(&workspace_of(&dir), None);
    assert_eq!(
        assess(&definition, &machine_ctx),
        GateDecision::Refused {
            message: "Refused by a command rule: No privilege escalation.".to_owned()
        }
    );
    // An account session does not inherit the host scope.
    assert_eq!(
        assess_command(&dir, &alice, "echo done", PolicyTriple::WORKSPACE),
        GateDecision::AutoApproved
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rules_never_apply_to_non_shell_tools() {
    let dir = temp_data_dir("rules-gate-nonshell");
    let alice = seed_admin(&dir, "alice");
    seed_rule(&dir, "alice", json!([["rm"]]), "forbidden", "never");
    fn workspace(_context: &ToolCallContext) -> WorkspaceScope {
        WorkspaceScope::Workspace
    }
    fn execute(
        _context: &ToolCallContext,
    ) -> openbutler_daemon::tool_runtime::pipeline::ToolFuture {
        Box::pin(async { json!({}) })
    }
    let definition = ToolDefinition {
        provider_id: "host".into(),
        name: "write".into(),
        description: String::new(),
        parameters: json!({}),
        effect_json: r#"{"change":"modify","data":"sensitive","network":"none","reversible":"compensating","outbound":"none"}"#,
        max_result_chars: 4096,
        scope: workspace,
        execute,
    };
    let context = shell_context(&dir, &alice, "rm -rf build", PolicyTriple::WORKSPACE);
    assert_eq!(assess(&definition, &context), GateDecision::AutoApproved);
    let _ = std::fs::remove_dir_all(&dir);
}
