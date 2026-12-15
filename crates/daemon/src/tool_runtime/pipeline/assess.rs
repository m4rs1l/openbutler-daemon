//! The gate: scope answers and the boundary condition on auto-approval.

use openbutler_protocol::session::ExecutionHost;

use super::{GateDecision, GateReason, ToolCallContext, ToolDefinition};
use crate::settings::{ApprovalPolicy, ApprovalsReviewer, SandboxMode};
use crate::tool_runtime::workspace_scope::WorkspaceScope;

/// The read-only layer's refusal: one pinned sentence for every
/// write-capable call a read-only session attempts.
const READ_ONLY_REFUSAL: &str =
    "This session runs read-only: this call would change files and is refused.";
/// The granular `sandbox_approval=false` refusal for scope
/// escalations the policy will not surface.
const GRANULAR_SANDBOX_REFUSAL: &str =
    "Refused by this session's approval policy: sandbox approvals are off.";
/// The granular `mcp=false` refusal for MCP calls.
const GRANULAR_MCP_REFUSAL: &str =
    "Refused by this session's approval policy: MCP approvals are off.";

/// The gate. Scope is computed first, always: the state set refuses
/// in every policy combination (danger + never included). Then the
/// read-only layer, then the approval policy over the scope answer:
/// `never` runs inside its boundary, `on-request` asks (through the
/// reviewer axis), and `granular` surfaces or auto-rejects per
/// category. The sandbox axis carries the unbounded-shell exception
/// and the read-only layer; it never widens a hard refusal.
pub fn assess(definition: &ToolDefinition, context: &ToolCallContext) -> GateDecision {
    assess_scoped(definition, context, (definition.scope)(context))
}

/// The gate over an already-known scope: the origin's classify answer
/// for a remote call, or the definition's own hook through [`assess`]
/// (spec: remote client executor, faz8a task 5).
pub fn assess_scoped(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
) -> GateDecision {
    assess_scoped_inner(definition, context, scope, true, None)
}

pub(super) fn assess_scoped_inner(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
    local_execution: bool,
    remote_bounded: Option<bool>,
) -> GateDecision {
    // Hard refusal first, in every combination: the state set is
    // never approvable and never a policy category.
    if scope == WorkspaceScope::State {
        return GateDecision::Refused {
            message: crate::self_protected::REFUSAL.to_owned(),
        };
    }
    // The read-only layer: write-capable calls refuse before any
    // approval routing, whatever the approval policy says.
    if let Some(refusal) = read_only_refusal(definition, context) {
        return refusal;
    }
    // Command rules, for `shell` only, before the scope answer: the
    // effective account's prefix rules (see `tool_runtime::rules`).
    // `forbidden` refuses here, in the hard-refusal position;
    // `prompt` surfaces in the rules category — refused outright
    // when granular turns that category off, run under `never`
    // (no prompt ever surfaces there), and otherwise asked as a
    // manual review so the reviewer routing downstream is exactly
    // the unbounded-shell prompt's; `allow` skips the prompt for
    // this call without widening the sandbox boundary the spawn
    // still runs under.
    if definition.name == "shell"
        && let Some(decision) = rules_decision(context)
    {
        return decision;
    }
    // `shell` is the one tool whose effect text alone cannot
    // prove: shell grammar and interpreter code can reach past any
    // literal path the classifier saw. Its in-workspace auto-approval
    // therefore stands only where a real boundary confines the spawn
    // (a native layer on this host, or the container backend); without
    // one the owner decides. The exception applies only under
    // `workspace-write`: under `danger-full-access` the user chose
    // no boundary, and under `read-only` the layer above refused.
    // A routed call spawns on its origin machine, whose boundary is
    // the origin's own fact — the daemon's marker describes this host
    // only, so the requirement applies to local execution
    // (`local_execution`). A routed call carries the origin's own
    // declared boundary (`remote_bounded`): an origin that declared
    // no boundary is unbounded exactly like a local host without one.
    let unbounded = match remote_bounded {
        Some(bounded) => !bounded,
        None => local_execution && !execution_is_bounded(context),
    };
    let unbounded_shell = context.policy.sandbox_mode == SandboxMode::WorkspaceWrite
        && unbounded
        && scope == WorkspaceScope::Workspace
        && definition.name == "shell";
    match context.policy.approval_policy {
        ApprovalPolicy::Never => GateDecision::AutoApproved,
        ApprovalPolicy::OnRequest => scoped_answer(
            definition,
            context,
            scope,
            local_execution,
            remote_bounded,
            unbounded_shell,
        ),
        ApprovalPolicy::Granular(granular) => {
            if !granular.mcp && context.mcp.is_some() {
                return GateDecision::Refused {
                    message: GRANULAR_MCP_REFUSAL.to_owned(),
                };
            }
            let answer = scoped_answer(
                definition,
                context,
                scope,
                local_execution,
                remote_bounded,
                unbounded_shell,
            );
            // `sandbox_approval=false` auto-rejects the scope
            // escalations it names — outside-workspace calls and the
            // unbounded-shell exception — with no prompt and no run.
            if !granular.sandbox_approval
                && matches!(answer, GateDecision::NeedsApproval { .. })
                && (scope == WorkspaceScope::Outside || unbounded_shell)
            {
                return GateDecision::Refused {
                    message: GRANULAR_SANDBOX_REFUSAL.to_owned(),
                };
            }
            answer
        }
    }
}

/// The scope answer both prompt-surfacing policies share: the
/// unbounded-shell exception asks first (the prover never judged
/// the shell's reach on an unbounded spawn); then the reviewer
/// axis routes — `auto-review` runs the deterministic prover
/// (`auto_review::gate_scoped`, exactly the old mode's stricter
/// answer), `user` reads the scope gate with its whitelist.
/// ManualReview stays the only reason the model reviewer is ever
/// eligible for, downstream.
#[allow(clippy::too_many_arguments)]
fn scoped_answer(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
    local_execution: bool,
    remote_bounded: Option<bool>,
    unbounded_shell: bool,
) -> GateDecision {
    if unbounded_shell {
        return GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview,
        };
    }
    if context.policy.approvals_reviewer == ApprovalsReviewer::AutoReview {
        crate::auto_review::gate_scoped(definition, context, scope)
    } else {
        scope_gate_scoped(definition, context, scope, local_execution, remote_bounded)
    }
}

/// The read-only layer: under `read-only`, write/edit tools
/// (their effect says `modify`) refuse, `shell` runs only proven
/// readers (the auto-review policy judge's reader set), and an
/// MCP call of unknown effect refuses. Everything else — readers,
/// the question channel — passes to the scope answer.
fn read_only_refusal(
    definition: &ToolDefinition,
    context: &ToolCallContext,
) -> Option<GateDecision> {
    if context.policy.sandbox_mode != SandboxMode::ReadOnly {
        return None;
    }
    let refused = || GateDecision::Refused {
        message: READ_ONLY_REFUSAL.to_owned(),
    };
    let change = effect_change(definition);
    if context.mcp.is_some() && change == Some("unknown") {
        return Some(refused());
    }
    if definition.name == "shell" {
        return match crate::auto_review::policy::judge(&definition.name, &context.input) {
            crate::auto_review::policy::Judgement::Proven => None,
            crate::auto_review::policy::Judgement::Escalate => Some(refused()),
        };
    }
    (change == Some("modify")).then(refused)
}

/// The tool's declared change axis (`effect().change`), parsed from
/// its exact wire string.
fn effect_change(definition: &ToolDefinition) -> Option<&'static str> {
    let effect: serde_json::Value = serde_json::from_str(definition.effect_json).ok()?;
    match effect.get("change")?.as_str()? {
        "none" => Some("none"),
        "modify" => Some("modify"),
        "unknown" => Some("unknown"),
        _ => None,
    }
}

/// The command-rule layer's gate answer for one `shell` call, or
/// `None` when no rule matches and the ordinary flow decides. Rules
/// load for the call's effective account (the context's account, or
/// the host scope for a machine session) from the store.
fn rules_decision(context: &ToolCallContext) -> Option<GateDecision> {
    use crate::tool_runtime::rules::RulesOutcome;
    let command = context.input.get("command")?.as_str().unwrap_or("");
    let rules = crate::tool_runtime::rules::load_for(context);
    if rules.is_empty() {
        return None;
    }
    match crate::tool_runtime::rules::evaluate(&rules, command) {
        RulesOutcome::NoMatch => None,
        RulesOutcome::Allow => Some(GateDecision::AutoApproved),
        RulesOutcome::Prompt => match context.policy.approval_policy {
            ApprovalPolicy::Never => Some(GateDecision::AutoApproved),
            ApprovalPolicy::OnRequest => Some(GateDecision::NeedsApproval {
                gate_reason: GateReason::ManualReview,
            }),
            ApprovalPolicy::Granular(granular) if granular.rules => {
                Some(GateDecision::NeedsApproval {
                    gate_reason: GateReason::ManualReview,
                })
            }
            ApprovalPolicy::Granular(_) => Some(GateDecision::Refused {
                message: crate::tool_runtime::rules::GRANULAR_RULES_REFUSAL.to_owned(),
            }),
        },
        RulesOutcome::Forbidden { message } => Some(GateDecision::Refused { message }),
    }
}

/// Whether this call executes inside a real boundary: the container
/// backend confines by construction, and the OS-native layer wraps
/// the spawn wherever this machine probes one (the spawner's own
/// capability, cached per process — never a recorded install fact).
/// No backend on this machine: no boundary stands, and the gate is
/// the only layer.
fn execution_is_bounded(context: &ToolCallContext) -> bool {
    context.host == ExecutionHost::Container || context.native_boundary
}

/// The scope-only answer both non-full modes share, over the scope
/// the caller already knows (the origin's classify answer or the
/// definition's own hook).
fn scope_gate_scoped(
    definition: &ToolDefinition,
    context: &ToolCallContext,
    scope: WorkspaceScope,
    local_execution: bool,
    remote_bounded: Option<bool>,
) -> GateDecision {
    match scope {
        WorkspaceScope::Workspace => GateDecision::AutoApproved,
        WorkspaceScope::Outside => {
            // The outside whitelist skips only this prompt, and only
            // when every path the call would touch sits on it (spec:
            // the exception list never carries the boundary - State
            // and Unknown never reach this arm), and only inside a
            // real boundary: an unbounded shell could reach past the
            // listed paths through code the token walk cannot see.
            // Candidates: the shell's outside path tokens, or a file
            // tool's one `path` argument resolved the way the tool
            // resolves it - any other shape yields no candidates and
            // the prompt stands (fail closed, never a guess).
            let boundary_ok = match remote_bounded {
                Some(bounded) => bounded,
                None => !local_execution || execution_is_bounded(context),
            };
            if !context.trusted_paths.is_empty() && boundary_ok {
                let candidates: Vec<std::path::PathBuf> = if definition.name == "shell" {
                    let command = context
                        .input
                        .get("command")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let env = crate::tools::shell::ShellEnvironment {
                        workspace_root: context.workspace_root.clone(),
                        scratch_root: context.scratch_root.clone(),
                        command_shell: context.command_shell.clone(),
                        session_id: Some(context.session_id.clone()),
                        data_dir: context.data_dir.clone(),
                        stop: context.stop.clone(),
                        output_sink: None,
                        sandbox_mode: context.policy.sandbox_mode,
                    };
                    let cwd = crate::tools::shell::resolve_command_directory(
                        context.input.get("cwd"),
                        &context.workspace_root,
                    );
                    crate::tools::shell::outside_candidates(command, &cwd, &env)
                } else {
                    match context.input.get("path").and_then(|value| value.as_str()) {
                        Some(source) if !source.trim().is_empty() => {
                            vec![crate::tools::file_text::resolve_file_path(
                                source,
                                &context.workspace_root,
                            )]
                        }
                        _ => Vec::new(),
                    }
                };
                if !candidates.is_empty()
                    && candidates.iter().all(|path| {
                        crate::outside_whitelist::is_whitelisted(path, &context.trusted_paths)
                    })
                {
                    return GateDecision::AutoApproved;
                }
            }
            GateDecision::NeedsApproval {
                gate_reason: GateReason::OutsideWorkspace,
            }
        }
        WorkspaceScope::Unknown => GateDecision::NeedsApproval {
            gate_reason: GateReason::UnknownScope,
        },
        WorkspaceScope::State => GateDecision::Refused {
            message: crate::self_protected::REFUSAL.to_owned(),
        },
    }
}
