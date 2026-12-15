//! c2 — the shared tool pipeline: the gate every tool call passes, the
//! denial contract, the ledger sequence, and the model-facing wire shape.
//! One definition per tool, one path for all of them.
//!
//! Sources: legacy `src/tools/registry.ts` — `stopped` (L237), `failClosed`
//! (L286), `proposed` (L303), scope (L310), `autoApproved` (L336),
//! `gateReason` (L349), denial messages (L366-381), `approved`/`started`
//! (L417), result bounding (L454-459), `truncatedResult` (L676),
//! `toolOutcome` (L650); `src/tools/timeout.ts` (field + limits);
//! `src/tools/execute-command.ts` (definition, L25-41).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::ledger::LedgerWriter;
use openbutler_daemon::settings::PolicyTriple;
use openbutler_daemon::tool_runtime::catalog::{create_shell_tool, sidecar_tool};
use openbutler_daemon::tool_runtime::execution::{ExecutionHost, host_property};
use openbutler_daemon::tool_runtime::pipeline::{
    ApprovalOutcome, DEFAULT_TOOL_TIMEOUT_SECONDS, GateDecision, GateReason, TOOL_TIMEOUT_FIELD,
    ToolCallContext, ToolDefinition, ToolFuture, approval_failure, assess, denial_message,
    denial_result, policy_failure, proposal_failure, run_tool_call, stop_result,
    tool_timeout_seconds,
};
use openbutler_daemon::tool_runtime::workspace_scope::WorkspaceScope;
use serde_json::json;
use std::path::Path;

fn state_scope(_context: &ToolCallContext) -> WorkspaceScope {
    WorkspaceScope::State
}

fn workspace_scope(_context: &ToolCallContext) -> WorkspaceScope {
    WorkspaceScope::Workspace
}

fn outside_scope(_context: &ToolCallContext) -> WorkspaceScope {
    WorkspaceScope::Outside
}

fn unknown_scope(_context: &ToolCallContext) -> WorkspaceScope {
    WorkspaceScope::Unknown
}

/// The execute path under test: a no-effect echo stand-in for the ledger
/// sequence; definitions carry function pointers, so helpers never capture.
fn echo_tool() -> ToolDefinition {
    ToolDefinition {
        provider_id: "host".into(),
        name: "shell".into(),
        description: "echo stand-in".to_owned(),
        parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        effect_json: r#"{"change":"unknown","data":"unknown","network":"possible","reversible":"unknown","outbound":"model"}"#,
        max_result_chars: 16_000,
        scope: workspace_scope,
        execute: |context| {
            let command = context.input["command"]
                .as_str()
                .unwrap_or("echo")
                .to_owned();
            Box::pin(async move {
                json!({ "status": "completed", "exitCode": 0, "stdout": format!("{command}\n"), "stderr": "" })
            })
        },
    }
}

/// A writer stand-in: effect `modify`, in-workspace scope.
fn write_tool() -> ToolDefinition {
    let mut definition = echo_tool();
    definition.name = "write".into();
    definition.effect_json = r#"{"change":"modify","data":"sensitive","network":"none","reversible":"compensating","outbound":"none"}"#;
    definition
}

/// The non-zero exit path behind the future interface.
fn exit_seven(_context: &ToolCallContext) -> ToolFuture {
    Box::pin(async { json!({ "status": "completed", "exitCode": 7, "stdout": "", "stderr": "" }) })
}

fn invalid_tool() -> ToolDefinition {
    let mut definition = echo_tool();
    definition.execute = |_| {
        Box::pin(async { json!({ "status": "invalid", "error": "command must be a string." }) })
    };
    definition
}

/// An oversized result: 16_001 characters of text over the inline budget.
fn big_result(_context: &ToolCallContext) -> ToolFuture {
    let result =
        json!({ "status": "completed", "exitCode": 0, "text": "x".repeat(16_001), "stdout": "" });
    Box::pin(async move { result })
}

/// The gate's in-workspace auto-approval for `shell` stands
/// only inside a real boundary, so the shared fixture pins the
/// bounded arm on the context. Tests for the unbounded arm override
/// it with `with_native_boundary(false)`.
fn context(workspace: &Path, mode: PolicyTriple) -> ToolCallContext {
    ToolCallContext::new(
        json!({ "command": "echo hello" }),
        mode,
        workspace.to_path_buf(),
        ExecutionHost::Client,
        workspace.join("scratch"),
        workspace.to_path_buf(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .expect("plain input carries no timeout field")
    // The fixture's workspace is this machine's own temp dir: the
    // local route needs the record-provenance fact the binding
    // would stamp for a machine-local selection.
    .with_local_ok(true)
    .with_native_boundary(true)
}

// --- the backend seam --------------------------------------------------------

static CONTAINER_SIDE_EFFECT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A definition that records whether it ran: the refusal must fire
/// before this ever gets a chance to.
fn counting_tool() -> ToolDefinition {
    ToolDefinition {
        execute: |_| {
            CONTAINER_SIDE_EFFECT.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({ "status": "completed" }) })
        },
        ..echo_tool()
    }
}

#[tokio::test]
async fn a_container_host_without_a_backend_refuses_before_running() {
    let dir = temp_data_dir("pipeline-container");
    let mut ledger = LedgerWriter::open(&dir).expect("writer opens");
    let mut ctx = context(&dir, PolicyTriple::FULL_ACCESS);
    ctx.host = openbutler_daemon::tool_runtime::execution::ExecutionHost::Container;
    CONTAINER_SIDE_EFFECT.store(false, std::sync::atomic::Ordering::SeqCst);

    let outcome = run_tool_call(
        &counting_tool(),
        &ctx,
        "req-container",
        None,
        ApprovalOutcome::Approved,
        &mut ledger,
    )
    .await;

    assert_eq!(
        outcome.result["error"],
        "The container execution backend is not available on this host yet."
    );
    assert_eq!(outcome.result["status"], "failed");
    assert!(
        !CONTAINER_SIDE_EFFECT.load(std::sync::atomic::Ordering::SeqCst),
        "the tool never ran"
    );
    assert!(!outcome.run_stopped, "a failed host is not a denial");

    let _ = std::fs::remove_dir_all(&dir);
}

fn transitions(data_dir: &Path, request_id: &str) -> Vec<String> {
    let connection = rusqlite::Connection::open(data_dir.join("openbutler.db")).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT state FROM openbutler_action_transitions \
             WHERE request_id = ?1 ORDER BY id",
        )
        .unwrap();
    statement
        .query_map([request_id], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

// --- gate --------------------------------------------------------------------

#[test]
fn gate_decisions_follow_the_policy_matrix() {
    use openbutler_daemon::settings::{
        ApprovalPolicy, ApprovalsReviewer, GranularPolicy, PolicyTriple, SandboxMode,
    };

    let dir = temp_data_dir("pipeline-gate");
    let triple = |sandbox_mode, approval_policy, approvals_reviewer| PolicyTriple {
        sandbox_mode,
        approval_policy,
        approvals_reviewer,
    };
    let on_request_user = PolicyTriple::WORKSPACE;
    let on_request_auto = PolicyTriple::AUTO_REVIEW;
    let never_user = PolicyTriple::FULL_ACCESS;
    let danger_never = triple(
        SandboxMode::DangerFullAccess,
        ApprovalPolicy::Never,
        ApprovalsReviewer::User,
    );

    // Scope is computed first, always: even danger + never refuses
    // the state set outright — no prompt, no run.
    let state_tool = ToolDefinition {
        scope: state_scope,
        ..echo_tool()
    };
    for mode in [on_request_user, never_user, danger_never] {
        let ctx = context(&dir, mode);
        assert_eq!(
            assess(&state_tool, &ctx),
            GateDecision::Refused {
                message: "The application's own data is closed to tools.".to_owned()
            },
            "{mode:?} vs the state set"
        );
    }

    // Never auto-approves inside its boundary in every scope (the
    // read-only layer below is the only gate above it).
    for mode in [never_user, danger_never] {
        for scope_fn in [
            workspace_scope as fn(&ToolCallContext) -> WorkspaceScope,
            outside_scope,
            unknown_scope,
        ] {
            let tool = ToolDefinition {
                scope: scope_fn,
                ..echo_tool()
            };
            assert_eq!(
                assess(&tool, &context(&dir, mode)),
                GateDecision::AutoApproved,
                "{mode:?} never asks"
            );
        }
    }

    // On-request + user: in-workspace (bounded) runs, outside and
    // unknown ask with their scope reasons.
    assert_eq!(
        assess(&echo_tool(), &context(&dir, on_request_user)),
        GateDecision::AutoApproved
    );
    for (scope_fn, reason) in [
        (
            outside_scope as fn(&ToolCallContext) -> WorkspaceScope,
            GateReason::OutsideWorkspace,
        ),
        (
            unknown_scope as fn(&ToolCallContext) -> WorkspaceScope,
            GateReason::UnknownScope,
        ),
    ] {
        let tool = ToolDefinition {
            scope: scope_fn,
            ..echo_tool()
        };
        assert_eq!(
            assess(&tool, &context(&dir, on_request_user)),
            GateDecision::NeedsApproval {
                gate_reason: reason
            }
        );
    }

    // On-request + auto-review: the prover routes the same scope
    // answer — a proven reader runs, anything else surfaces as
    // ManualReview, outside/unknown keep their reasons.
    assert_eq!(
        assess(&echo_tool(), &context(&dir, on_request_auto)),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        },
        "echo is not a proven reader"
    );
    let mut reader = context(&dir, on_request_auto);
    reader.input = json!({ "command": "ls -la" });
    assert_eq!(assess(&echo_tool(), &reader), GateDecision::AutoApproved);
    let outside_tool = ToolDefinition {
        scope: outside_scope,
        ..echo_tool()
    };
    assert_eq!(
        assess(&outside_tool, &context(&dir, on_request_auto)),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::OutsideWorkspace
        }
    );

    // Granular: same scope answer, mapped per category. With
    // sandbox_approval off, outside calls and the unbounded-shell
    // exception auto-reject with the pinned sentence; in-workspace
    // bounded calls still run.
    let granular_off = triple(
        SandboxMode::WorkspaceWrite,
        ApprovalPolicy::Granular(GranularPolicy {
            sandbox_approval: false,
            ..GranularPolicy::default()
        }),
        ApprovalsReviewer::User,
    );
    assert_eq!(
        assess(&outside_tool, &context(&dir, granular_off)),
        GateDecision::Refused {
            message: "Refused by this session's approval policy: sandbox approvals are off."
                .to_owned()
        }
    );
    assert_eq!(
        assess(&echo_tool(), &context(&dir, granular_off)),
        GateDecision::AutoApproved,
        "bounded in-workspace work is not a sandbox approval"
    );
    let unbounded = context(&dir, granular_off).with_native_boundary(false);
    assert_eq!(
        assess(&echo_tool(), &unbounded),
        GateDecision::Refused {
            message: "Refused by this session's approval policy: sandbox approvals are off."
                .to_owned()
        },
        "the unbounded-shell exception is a sandbox approval too"
    );
    // With the category on, the prompt surfaces as before.
    let granular_on = triple(
        SandboxMode::WorkspaceWrite,
        ApprovalPolicy::Granular(GranularPolicy::default()),
        ApprovalsReviewer::User,
    );
    assert_eq!(
        assess(&outside_tool, &context(&dir, granular_on)),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::OutsideWorkspace
        }
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The read-only layer: write/edit tools (effect `modify`) refuse,
/// shell runs only proven readers, and readers keep the scope
/// answer — under every approval policy, `never` included.
#[test]
fn read_only_refuses_writers_and_unproven_shells() {
    use openbutler_daemon::settings::{
        ApprovalPolicy, ApprovalsReviewer, PolicyTriple, SandboxMode,
    };

    let dir = temp_data_dir("pipeline-readonly");
    let read_only_never = PolicyTriple {
        sandbox_mode: SandboxMode::ReadOnly,
        approval_policy: ApprovalPolicy::Never,
        approvals_reviewer: ApprovalsReviewer::User,
    };
    let refused = GateDecision::Refused {
        message: "This session runs read-only: this call would change files and is refused."
            .to_owned(),
    };

    // A writer refuses even under never.
    assert_eq!(
        assess(&write_tool(), &context(&dir, read_only_never)),
        refused
    );
    // An unproven shell refuses; a proven reader runs (never, in scope).
    let mut writer_shell = context(&dir, read_only_never);
    writer_shell.input = json!({ "command": "rm -rf build" });
    assert_eq!(assess(&echo_tool(), &writer_shell), refused);
    let mut reader_shell = context(&dir, read_only_never);
    reader_shell.input = json!({ "command": "cat Cargo.toml" });
    assert_eq!(
        assess(&echo_tool(), &reader_shell),
        GateDecision::AutoApproved
    );
    // A reader tool keeps its scope answer under read-only +
    // on-request: outside still asks.
    let read_only_on_request = PolicyTriple {
        sandbox_mode: SandboxMode::ReadOnly,
        approval_policy: ApprovalPolicy::OnRequest,
        approvals_reviewer: ApprovalsReviewer::User,
    };
    let mut outside_read = write_tool();
    outside_read.name = "read".into();
    outside_read.effect_json = r#"{"change":"none","data":"sensitive","network":"none","reversible":"full","outbound":"model"}"#;
    outside_read.scope = outside_scope;
    assert_eq!(
        assess(&outside_read, &context(&dir, read_only_on_request)),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::OutsideWorkspace
        }
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// MCP calls under the category switches: unknown-effect MCP is
/// refused by the read-only layer and by granular `mcp=false`, and
/// surfaces the unknown-scope prompt when the category is on.
#[tokio::test]
async fn mcp_categories_gate_unknown_effect_calls() {
    use std::sync::Arc;
    use std::time::Duration;

    use openbutler_daemon::settings::{
        ApprovalPolicy, ApprovalsReviewer, GranularPolicy, PolicyTriple, SandboxMode,
    };
    use openbutler_daemon::sidecar::{DoorConfig, SidecarDoor};
    use openbutler_daemon::tool_runtime::pipeline::McpCallContext;

    let dir = temp_data_dir("pipeline-mcp-gate");
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("sidecar")
        .join("src")
        .join("entry.mjs");
    let (door, _ready) = SidecarDoor::spawn(
        DoorConfig {
            node_program: Path::new("node").to_path_buf(),
            node_args: Vec::new(),
            script,
            mode: String::new(),
            providers: Some(vec!["openai-compatible".to_owned()]),
            log_file: None,
            env: Vec::new(),
            spawn_timeout: Duration::from_secs(15),
            idle_kill: Duration::from_secs(3600),
            queue_max_wait: Duration::from_millis(2500),
            first_event_timeout: Duration::from_secs(900),
            inter_event_timeout: Duration::from_secs(900),
            concurrency: 4,
            line_cap: 64 * 1024,
        },
        openbutler_daemon::logging::Logger::discarded(),
    )
    .await
    .expect("door boots");
    let mcp = Arc::new(McpCallContext {
        door,
        account_key: "acct".into(),
        servers: Arc::new(Vec::new()),
        server_id: "srv".into(),
        tool_name: "thing".into(),
    });
    let mut tool = echo_tool();
    tool.name = "srv__thing".into();
    tool.scope = unknown_scope;

    // Read-only refuses the unknown effect outright.
    let read_only = PolicyTriple {
        sandbox_mode: SandboxMode::ReadOnly,
        approval_policy: ApprovalPolicy::OnRequest,
        approvals_reviewer: ApprovalsReviewer::User,
    };
    let ctx = context(&dir, read_only).with_mcp(Arc::clone(&mcp));
    assert_eq!(
        assess(&tool, &ctx),
        GateDecision::Refused {
            message: "This session runs read-only: this call would change files and is refused."
                .to_owned()
        }
    );

    // Granular mcp=false auto-rejects; mcp=true surfaces the prompt.
    let granular = |mcp_on: bool| PolicyTriple {
        sandbox_mode: SandboxMode::WorkspaceWrite,
        approval_policy: ApprovalPolicy::Granular(GranularPolicy {
            mcp: mcp_on,
            ..GranularPolicy::default()
        }),
        approvals_reviewer: ApprovalsReviewer::User,
    };
    let ctx = context(&dir, granular(false)).with_mcp(Arc::clone(&mcp));
    assert_eq!(
        assess(&tool, &ctx),
        GateDecision::Refused {
            message: "Refused by this session's approval policy: MCP approvals are off.".to_owned()
        }
    );
    let ctx = context(&dir, granular(true)).with_mcp(mcp);
    assert_eq!(
        assess(&tool, &ctx),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::UnknownScope
        }
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The bound exception: an in-workspace `shell` auto-approves
/// only where a real boundary confines the spawn. Without one (the
/// approval-gated shape: no native marker) it asks in either scoped
/// mode — even for a proven reader — the container host is bounded by
/// construction, and other tools keep their scope-only answer.
#[test]
fn an_unbounded_shell_asks_in_either_scoped_mode() {
    let dir = temp_data_dir("pipeline-unbounded");

    // Workspace mode, no boundary: asks.
    let ctx = context(&dir, PolicyTriple::WORKSPACE).with_native_boundary(false);
    assert_eq!(
        assess(&echo_tool(), &ctx),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );

    // Auto-review mode, proven reader, no boundary: still asks.
    let mut reader = context(&dir, PolicyTriple::AUTO_REVIEW).with_native_boundary(false);
    reader.input = json!({ "command": "ls -la" });
    assert_eq!(
        assess(&echo_tool(), &reader),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );

    // The container backend is bounded by construction: no native
    // boundary needed.
    let mut container = context(&dir, PolicyTriple::WORKSPACE).with_native_boundary(false);
    container.host = ExecutionHost::Container;
    assert_eq!(assess(&echo_tool(), &container), GateDecision::AutoApproved);

    // Other tools keep the scope-only answer without a boundary.
    let mut other = echo_tool();
    other.name = "read".into();
    let ctx = context(&dir, PolicyTriple::WORKSPACE).with_native_boundary(false);
    assert_eq!(assess(&other, &ctx), GateDecision::AutoApproved);

    // Full-access is the owner's explicit opt-out: unchanged.
    let ctx = context(&dir, PolicyTriple::FULL_ACCESS).with_native_boundary(false);
    assert_eq!(assess(&echo_tool(), &ctx), GateDecision::AutoApproved);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The local route needs provenance, not just the origin string: a
/// context naming this daemon as origin without the record's
/// machine-local stamp never reaches the local gate — fail-closed
/// unreachable, exactly like an offline origin.
#[tokio::test]
async fn a_local_route_without_provenance_is_unreachable() {
    use openbutler_daemon::tool_runtime::execution::BackendFailure;
    use openbutler_daemon::tool_runtime::pipeline::assess_routed;

    let dir = temp_data_dir("pipeline-locality");
    let mut ctx = context(&dir, PolicyTriple::WORKSPACE)
        .with_origin("machine-daemon-x")
        .with_local_ok(false);

    let refused = assess_routed(&echo_tool(), &ctx, "machine-daemon-x").await;
    assert!(
        matches!(refused, Err(BackendFailure::OriginUnreachable)),
        "no provenance, no local gate: {refused:?}"
    );

    ctx = ctx.with_local_ok(true);
    let decided = assess_routed(&echo_tool(), &ctx, "machine-daemon-x").await;
    assert_eq!(
        decided.expect("provenance routes local"),
        GateDecision::AutoApproved
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- denial contract ---------------------------------------------------------

#[test]
fn denial_results_are_the_source_sentences() {
    let declined = denial_result(&ApprovalOutcome::Declined);
    assert_eq!(declined["status"], "denied");
    assert_eq!(
        declined["error"],
        "The approval was declined. The tool call was not run."
    );

    let denied = denial_result(&ApprovalOutcome::AutoReviewDenied {
        reason: "this writes outside the workspace.".to_owned(),
    });
    assert_eq!(
        denied["error"],
        "Auto-review denied this exact action: this writes outside the workspace. Do not retry it, change its wording, or switch tools to bypass the decision. Propose a materially safer alternative or drop this line of work and say so in your report."
    );

    // An absent reason interpolates as an empty string (L370): the sentence
    // keeps its double space rather than rewording itself.
    let absent = denial_result(&ApprovalOutcome::AutoReviewDenied {
        reason: String::new(),
    });
    assert_eq!(
        absent["error"],
        "Auto-review denied this exact action:  Do not retry it, change its wording, or switch tools to bypass the decision. Propose a materially safer alternative or drop this line of work and say so in your report."
    );
    // The message builder is the single source: denial results and ledger
    // records share it.
    assert_eq!(
        denial_message(&ApprovalOutcome::Declined),
        "The approval was declined. The tool call was not run."
    );

    let timed_out = denial_result(&ApprovalOutcome::TimedOut { seconds: 60 });
    assert_eq!(
        timed_out["error"],
        "No approval decision within 60 seconds: nobody approved or declined, so the action was not run. This is not a refusal on the merits. Work around it: propose a materially safer alternative that needs no approval, defer it, and name the blocked action in your report."
    );
    let custom = denial_result(&ApprovalOutcome::TimedOut { seconds: 120 });
    assert!(
        custom["error"]
            .as_str()
            .unwrap()
            .starts_with("No approval decision within 120 seconds:")
    );

    // Prior decline stops the run before any ledger write (L237).
    let stopped = stop_result();
    assert_eq!(stopped["status"], "denied");
    assert_eq!(
        stopped["error"],
        "A previous tool call was declined; this agent run has stopped."
    );

    // Fail-closed branches keep their own sentences (L286/L303/L352).
    let policy = policy_failure("boom");
    assert_eq!(policy["status"], "error");
    assert_eq!(
        policy["error"],
        "Tool approval policy failed; the tool was not run: boom"
    );
    assert_eq!(
        proposal_failure("boom")["error"],
        "The tool was not run because its proposal could not be recorded: boom"
    );
    assert_eq!(
        approval_failure("boom")["error"],
        "Tool approval failed; the tool was not run: boom"
    );
}

// --- ledger sequence ---------------------------------------------------------

#[tokio::test]
async fn the_ledger_records_the_full_sequence() {
    let dir = temp_data_dir("pipeline-seq");
    let mut ledger = LedgerWriter::open(&dir).expect("writer opens");
    let ctx = context(&dir, PolicyTriple::WORKSPACE);

    // Auto-approved run: proposed → approved → started → completed (L303, L417).
    let outcome = run_tool_call(
        &echo_tool(),
        &ctx,
        "req-ok",
        None,
        ApprovalOutcome::Approved,
        &mut ledger,
    )
    .await;
    assert_eq!(outcome.result["status"], "completed");
    assert!(!outcome.run_stopped, "a success never stops the run");
    assert_eq!(
        transitions(&dir, "req-ok"),
        ["proposed", "approved", "started", "completed"],
        "write-ahead order"
    );

    // A non-zero exit is a failed state with a normal result (L656-658):
    // execution failures are results, not run stops.
    let outcome = run_tool_call(
        &ToolDefinition {
            execute: exit_seven,
            ..echo_tool()
        },
        &ctx,
        "req-exit",
        None,
        ApprovalOutcome::Approved,
        &mut ledger,
    )
    .await;
    assert!(!outcome.run_stopped);
    assert_eq!(transitions(&dir, "req-exit").last().unwrap(), "failed");

    // The source maps every other status — including a validation refusal
    // that never ran a command — to `completed` (L650-664).
    let outcome = run_tool_call(
        &invalid_tool(),
        &ctx,
        "req-invalid",
        None,
        ApprovalOutcome::Approved,
        &mut ledger,
    )
    .await;
    assert_eq!(
        outcome.result["status"], "invalid",
        "the tool result passes through unchanged"
    );
    assert_eq!(
        transitions(&dir, "req-invalid").last().unwrap(),
        "completed"
    );

    // A plain decline: proposed → denied, and it stops the agent run.
    let outcome = run_tool_call(
        &echo_tool(),
        &ctx,
        "req-declined",
        None,
        ApprovalOutcome::Declined,
        &mut ledger,
    )
    .await;
    assert!(outcome.run_stopped, "a decline stops the run (L365)");
    assert_eq!(outcome.result["status"], "denied");
    assert_eq!(transitions(&dir, "req-declined"), ["proposed", "denied"]);

    // Auto-review denial and approval timeouts never stop the run (L365).
    for (index, resolution) in [
        ApprovalOutcome::AutoReviewDenied {
            reason: "risky.".to_owned(),
        },
        ApprovalOutcome::TimedOut { seconds: 60 },
    ]
    .into_iter()
    .enumerate()
    {
        let request_id = format!("req-soft-{index}");
        let outcome = run_tool_call(
            &echo_tool(),
            &ctx,
            &request_id,
            None,
            resolution,
            &mut ledger,
        )
        .await;
        assert!(!outcome.run_stopped, "soft denials keep the run alive");
        // A timeout is its own verdict; a soft denial stays `denied`.
        let expected = if index == 0 {
            ["proposed", "denied"]
        } else {
            ["proposed", "timeout"]
        };
        assert_eq!(transitions(&dir, &request_id), expected);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// --- timeout field + wire shape ---------------------------------------------

#[test]
fn the_timeout_field_is_host_owned_and_stripped() {
    let dir = temp_data_dir("pipeline-timeout");

    // Present: extracted and removed — a host option never reaches the tool
    // (timeout.ts L1: "control metadata never becomes tool/server arguments").
    let ctx = ToolCallContext::new(
        json!({ "command": "echo", "_timeoutSeconds": 120 }),
        PolicyTriple::FULL_ACCESS,
        dir.clone(),
        ExecutionHost::Client,
        dir.join("scratch"),
        dir.clone(),
        "session".to_owned(),
        None,
    )
    .expect("valid timeout");
    assert_eq!(ctx.timeout_seconds, 120);
    assert!(
        ctx.input.get(TOOL_TIMEOUT_FIELD).is_none(),
        "stripped from the tool input"
    );

    // Absent: the default of 60 (timeout.ts L7).
    let ctx = context(&dir, PolicyTriple::FULL_ACCESS);
    assert_eq!(ctx.timeout_seconds, DEFAULT_TOOL_TIMEOUT_SECONDS);

    // Invalid values fail closed with the source sentence (timeout.ts L15).
    for bad in [json!(0), json!(501), json!(1.5), json!("30"), json!(true)] {
        let error = ToolCallContext::new(
            json!({ "command": "echo", "_timeoutSeconds": bad }),
            PolicyTriple::FULL_ACCESS,
            dir.clone(),
            ExecutionHost::Client,
            dir.join("scratch"),
            dir.clone(),
            "session".to_owned(),
            None,
        )
        .expect_err("rejected");
        assert_eq!(
            error,
            "_timeoutSeconds must be an integer from 1 to 500 seconds."
        );
    }

    // The parser takes the field's value — absent is the default (60),
    // present-but-invalid is refused, `null` included (timeout.ts L15).
    assert_eq!(tool_timeout_seconds(None).unwrap(), 60);
    assert_eq!(tool_timeout_seconds(Some(&json!(500))).unwrap(), 500);
    assert!(tool_timeout_seconds(Some(&json!(1.5))).is_err());
    assert!(tool_timeout_seconds(Some(&json!(null))).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_wire_shape_matches_the_registry_s_denotation() {
    let dir = temp_data_dir("pipeline-wire");
    // A shell setting nothing can resolve → the description carries the
    // source's `unavailable` label (execute-command.ts L19-24).
    let definition = create_shell_tool(&dir, Some("not-a-real-shell-xyz"));
    let tool = sidecar_tool(&definition).expect("reserved field absent");

    assert_eq!(tool.name, "shell");
    let description = tool.description.as_deref().unwrap();
    assert!(
        description.starts_with(&format!(
            "Run a shell command in the active workspace ({}) by default. Use cwd for another directory. Shell: unavailable. ",
            dir.display()
        )),
        "{description}"
    );
    // The registry's denotation suffix, effect byte-exact (registry L546).
    assert!(
        description.ends_with(
            "Source: host/shell. Declared effects: \
             {\"change\":\"unknown\",\"data\":\"unknown\",\"network\":\"possible\",\
             \"reversible\":\"unknown\",\"outbound\":\"model\"}."
        ),
        "{description}"
    );

    // Schema: base properties intact, timeout injected (timeout.ts L31-33).
    assert_eq!(
        tool.parameters["properties"][TOOL_TIMEOUT_FIELD],
        json!({ "type": "integer", "minimum": 1, "maximum": 500 }),
    );
    assert_eq!(tool.parameters["required"], json!(["command"]));
    assert_eq!(tool.parameters["additionalProperties"], json!(false));
    assert!(tool.parameters["properties"]["command"]["description"].is_string());
    assert_eq!(
        tool.parameters["properties"]["cwd"]["description"],
        "Optional working directory. Relative paths are resolved from the session workspace."
    );

    // The field is reserved: a schema carrying it is refused (timeout.ts L34).
    let reserved = ToolDefinition {
        parameters: json!({
            "type": "object",
            "properties": { "_timeoutSeconds": { "type": "string" } }
        }),
        ..create_shell_tool(&dir, None)
    };
    assert_eq!(
        sidecar_tool(&reserved).expect_err("reserved field rejected"),
        "_timeoutSeconds is reserved for host execution control."
    );

    // The effect declaration parses for the ledger as the same five axes.
    assert_eq!(
        definition.effect(),
        json!({ "change": "unknown", "data": "unknown", "network": "possible",
                "reversible": "unknown", "outbound": "model" })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- result bounding ---------------------------------------------------------

#[tokio::test]
async fn results_over_the_inline_budget_spill_to_disk() {
    let dir = temp_data_dir("pipeline-spill");
    let mut ledger = LedgerWriter::open(&dir).expect("writer opens");
    let ctx = context(&dir, PolicyTriple::FULL_ACCESS);

    let serialized_chars =
        json!({ "status": "completed", "exitCode": 0, "text": "x".repeat(16_001), "stdout": "" })
            .to_string()
            .len();
    let outcome = run_tool_call(
        &ToolDefinition {
            execute: big_result,
            ..echo_tool()
        },
        &ctx,
        "req-spill",
        None,
        ApprovalOutcome::Approved,
        &mut ledger,
    )
    .await;

    let result = &outcome.result;
    assert_eq!(result["status"], "truncated");
    assert_eq!(
        result["resultPreview"].as_str().unwrap().len(),
        16_000,
        "the preview is cut at the inline budget"
    );
    assert_eq!(
        result["originalChars"],
        json!(serialized_chars),
        "the declared size is the full serialized result"
    );
    assert!(result["spilledTo"].is_string(), "the rest is on disk");
    let note = result["note"].as_str().unwrap();
    assert!(
        note.starts_with("The full output (")
            && note.contains(result["spilledTo"].as_str().unwrap()),
        "{note}"
    );

    // The ledger keeps the bounded shape, not the megabyte original.
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    let recorded: String = connection
        .query_row(
            "SELECT result_json FROM openbutler_actions WHERE request_id = 'req-spill'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(recorded.contains("\"truncated\""), "{recorded}");

    let _ = std::fs::remove_dir_all(&dir);
}

// --- host selection -------------------------------------------------------------

#[test]
fn the_host_defaults_to_the_workspace_host() {
    let dir = temp_data_dir("host-default");
    let ctx = ToolCallContext::new(
        json!({ "command": "echo hi" }),
        PolicyTriple::WORKSPACE,
        dir.clone(),
        ExecutionHost::Container,
        dir.join("scratch"),
        dir.clone(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .expect("plain input carries no host field");
    assert_eq!(ctx.host, ExecutionHost::Container);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn container_may_override_from_a_client_workspace() {
    let dir = temp_data_dir("host-override");
    let ctx = ToolCallContext::new(
        json!({ "command": "echo hi", "host": "container" }),
        PolicyTriple::WORKSPACE,
        dir.clone(),
        ExecutionHost::Client,
        dir.join("scratch"),
        dir.clone(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .expect("the container override is legal");
    assert_eq!(ctx.host, ExecutionHost::Container);
    assert!(
        ctx.input.get("host").is_none(),
        "the host key is host-owned, like the timeout field"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_cannot_override_a_container_workspace() {
    let dir = temp_data_dir("host-escape");
    let result = ToolCallContext::new(
        json!({ "command": "echo hi", "host": "client" }),
        PolicyTriple::WORKSPACE,
        dir.clone(),
        ExecutionHost::Container,
        dir.join("scratch"),
        dir.clone(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    );
    let error = match result {
        Ok(_) => panic!("a container workspace cannot run on the client host"),
        Err(error) => error,
    };
    assert_eq!(
        error,
        "A container workspace cannot run on the client host."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_host_value_fails_closed() {
    let dir = temp_data_dir("host-unknown");
    let result = ToolCallContext::new(
        json!({ "command": "echo hi", "host": "vm" }),
        PolicyTriple::WORKSPACE,
        dir.clone(),
        ExecutionHost::Client,
        dir.join("scratch"),
        dir.clone(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    );
    let error = match result {
        Ok(_) => panic!("an unknown host fails closed"),
        Err(error) => error,
    };
    assert_eq!(error, "host must be \"client\" or \"container\".");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_tool_schema_carries_the_host_property() {
    let workspace = Path::new(".");
    let names = [
        "shell",
        "question",
        "read",
        "write",
        "edit",
        "glob",
        "grep",
        "session_list",
        "session_read",
        "session_search",
    ];
    for name in names {
        let definition =
            openbutler_daemon::tool_runtime::catalog::native_definition(name, workspace, None)
                .expect("a definition for every registry name");
        let tool = sidecar_tool(&definition).expect("wire shape");
        assert_eq!(
            tool.parameters["properties"]["host"],
            host_property(),
            "{name} carries the host property"
        );
    }
}

// --- the self-protected scope -------------------------------------------------

#[test]
fn a_state_path_is_refused_not_approved() {
    let data = temp_data_dir("pipeline-state");
    let workspace = temp_data_dir("pipeline-state-ws");
    let state_file = data.join("openbutler.db");
    std::fs::write(&state_file, b"x").expect("state file");

    // Even with the state directory itself trusted as a root, the state
    // set is never `Workspace`: a root must not launder the set.
    let roots = vec![workspace.clone(), data.clone()];
    assert_eq!(
        openbutler_daemon::tool_runtime::workspace_scope::classify_trusted_path(
            &state_file,
            &roots,
            &data
        ),
        openbutler_daemon::tool_runtime::workspace_scope::WorkspaceScope::State,
        "the state set is its own answer, ahead of every root"
    );

    let mut tool = echo_tool();
    // The gate's half of the contract: whatever the scope says, `State`
    // refuses. (The classifier's half is the assertion above; the two
    // together pin that a state path is refused, never asked about.)
    tool.scope = |_| WorkspaceScope::State;

    // Workspace mode: a refusal, never an approval prompt - the state
    // set is not approvable.
    let ctx = context(&workspace, PolicyTriple::WORKSPACE);
    match assess(&tool, &ctx) {
        openbutler_daemon::tool_runtime::pipeline::GateDecision::Refused { message } => {
            assert_eq!(
                message,
                openbutler_daemon::self_protected::REFUSAL,
                "the verbatim sentence"
            );
        }
        _ => panic!("a state path must be refused, not asked about"),
    }

    // Auto-review mode refuses the same way: no policy judgement runs
    // on a path the application owns.
    let ctx = context(&workspace, PolicyTriple::AUTO_REVIEW);
    match assess(&tool, &ctx) {
        openbutler_daemon::tool_runtime::pipeline::GateDecision::Refused { .. } => {}
        _ => panic!("auto-review must refuse state too"),
    }

    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&workspace);
}
