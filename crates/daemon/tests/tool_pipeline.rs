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
use openbutler_daemon::settings::ApprovalMode;
use openbutler_daemon::tool_runtime::catalog::{create_execute_command_tool, sidecar_tool};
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

/// A definition whose scope hook panics: in full-access mode the source never
/// computes scope at all (registry.ts L312), so reaching it is the test.
fn unreachable_scope(_context: &ToolCallContext) -> WorkspaceScope {
    panic!("scope must not be computed in full-access mode");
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
        provider_id: "host",
        name: "execute_command",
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

/// The gate's in-workspace auto-approval for `execute_command` stands
/// only inside a real boundary, so the shared fixture writes the native
/// install shape into the directory it also passes as the data dir.
/// Tests for the approval-gated shape remove the marker again.
fn write_native_shape(dir: &Path) {
    let _ = openbutler_daemon::sandbox::InstallShape::NATIVE.write(dir);
}

fn remove_shape(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(openbutler_daemon::sandbox::InstallShape::FILE));
}

fn context(workspace: &Path, mode: ApprovalMode) -> ToolCallContext {
    write_native_shape(workspace);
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
    let mut ctx = context(&dir, ApprovalMode::FullAccess);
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
fn gate_decisions_follow_the_source_rules() {
    let dir = temp_data_dir("pipeline-gate");

    // Full-access: everything runs, and scope is never consulted (L312).
    let full = context(&dir, ApprovalMode::FullAccess);
    let full_tool = ToolDefinition {
        scope: unreachable_scope,
        ..echo_tool()
    };
    assert!(matches!(
        assess(&full_tool, &full),
        GateDecision::AutoApproved
    ));

    // Workspace auto-approves an in-workspace scope (L341).
    let ctx = context(&dir, ApprovalMode::Workspace);
    assert!(matches!(
        assess(&echo_tool(), &ctx),
        GateDecision::AutoApproved
    ));

    // Auto-review adds the prover (`auto_review/policy.rs`): a proven reader
    // runs unattended, anything else asks the owner. `echo` is not on the
    // read-only list, so the stand-in escalates...
    let ctx = context(&dir, ApprovalMode::AutoReview);
    assert!(matches!(
        assess(&echo_tool(), &ctx),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    ));
    // ...while a bare reader inside the workspace does not.
    let mut reader = context(&dir, ApprovalMode::AutoReview);
    reader.input = json!({ "command": "ls -la" });
    assert!(matches!(
        assess(&echo_tool(), &reader),
        GateDecision::AutoApproved
    ));

    // Outside scope: gateReason is scope-first, mode-agnostic (L349).
    for mode in [ApprovalMode::Workspace, ApprovalMode::AutoReview] {
        let ctx = context(&dir, mode);
        let tool = ToolDefinition {
            scope: outside_scope,
            ..echo_tool()
        };
        assert!(
            matches!(
                assess(&tool, &ctx),
                GateDecision::NeedsApproval {
                    gate_reason: GateReason::OutsideWorkspace
                }
            ),
            "{mode:?}"
        );
        let tool = ToolDefinition {
            scope: unknown_scope,
            ..echo_tool()
        };
        assert!(
            matches!(
                assess(&tool, &ctx),
                GateDecision::NeedsApproval {
                    gate_reason: GateReason::UnknownScope
                }
            ),
            "{mode:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The bound exception: an in-workspace `execute_command` auto-approves
/// only where a real boundary confines the spawn. Without one (the
/// approval-gated shape: no native marker) it asks in either scoped
/// mode — even for a proven reader — the container host is bounded by
/// construction, and other tools keep their scope-only answer.
#[test]
fn an_unbounded_execute_command_asks_in_either_scoped_mode() {
    let dir = temp_data_dir("pipeline-unbounded");

    // Workspace mode, no boundary: asks.
    let ctx = context(&dir, ApprovalMode::Workspace);
    remove_shape(&dir);
    assert_eq!(
        assess(&echo_tool(), &ctx),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );

    // Auto-review mode, proven reader, no boundary: still asks.
    let mut reader = context(&dir, ApprovalMode::AutoReview);
    reader.input = json!({ "command": "ls -la" });
    remove_shape(&dir);
    assert_eq!(
        assess(&echo_tool(), &reader),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );

    // The container backend is bounded by construction: no marker needed.
    let mut container = context(&dir, ApprovalMode::Workspace);
    container.host = ExecutionHost::Container;
    remove_shape(&dir);
    assert_eq!(assess(&echo_tool(), &container), GateDecision::AutoApproved);

    // Other tools keep the scope-only answer without a boundary.
    let mut other = echo_tool();
    other.name = "file_read";
    let ctx = context(&dir, ApprovalMode::Workspace);
    remove_shape(&dir);
    assert_eq!(assess(&other, &ctx), GateDecision::AutoApproved);

    // Full-access is the owner's explicit opt-out: unchanged.
    let ctx = context(&dir, ApprovalMode::FullAccess);
    remove_shape(&dir);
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
    let mut ctx = context(&dir, ApprovalMode::Workspace)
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
    let ctx = context(&dir, ApprovalMode::Workspace);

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
        ApprovalMode::FullAccess,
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
    let ctx = context(&dir, ApprovalMode::FullAccess);
    assert_eq!(ctx.timeout_seconds, DEFAULT_TOOL_TIMEOUT_SECONDS);

    // Invalid values fail closed with the source sentence (timeout.ts L15).
    for bad in [json!(0), json!(501), json!(1.5), json!("30"), json!(true)] {
        let error = ToolCallContext::new(
            json!({ "command": "echo", "_timeoutSeconds": bad }),
            ApprovalMode::FullAccess,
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
    let definition = create_execute_command_tool(&dir, Some("not-a-real-shell-xyz"));
    let tool = sidecar_tool(&definition).expect("reserved field absent");

    assert_eq!(tool.name, "execute_command");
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
            "Source: host/execute_command. Declared effects: \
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
        ..create_execute_command_tool(&dir, None)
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
    let ctx = context(&dir, ApprovalMode::FullAccess);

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
        ApprovalMode::Workspace,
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
        ApprovalMode::Workspace,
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
        ApprovalMode::Workspace,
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
        ApprovalMode::Workspace,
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
        "execute_command",
        "question",
        "file_read",
        "file_write",
        "file_edit",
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
    let ctx = context(&workspace, ApprovalMode::Workspace);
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
    let ctx = context(&workspace, ApprovalMode::AutoReview);
    match assess(&tool, &ctx) {
        openbutler_daemon::tool_runtime::pipeline::GateDecision::Refused { .. } => {}
        _ => panic!("auto-review must refuse state too"),
    }

    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&workspace);
}
