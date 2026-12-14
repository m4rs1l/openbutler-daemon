//! The gate: scope answers and the boundary condition on auto-approval.

use openbutler_protocol::session::ExecutionHost;

use super::{GateDecision, GateReason, ToolCallContext, ToolDefinition};
use crate::settings::ApprovalMode;
use crate::tool_runtime::workspace_scope::WorkspaceScope;

/// The gate. `full-access` runs everything without consulting scope at all
/// (the source computed scope only for workspace/auto-review, L312);
/// `workspace` auto-approves exactly the in-workspace calls (L341) and asks for
/// the rest — with one bound exception: `execute_command` auto-approves only
/// where a real boundary confines the spawn (see `assess_scoped`);
/// `auto-review` adds the prover in `crate::auto_review` on top of the
/// same scope answer, so it can only ever be stricter than `workspace`.
pub fn assess(definition: &ToolDefinition, context: &ToolCallContext) -> GateDecision {
    // Full-access never consults scope — the hook must not run for it
    // (the source computes scope only for workspace/auto-review), so
    // the scope answer is built lazily, on the paths that need it.
    if context.approval_mode == ApprovalMode::FullAccess {
        return GateDecision::AutoApproved;
    }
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
    // `execute_command` is the one tool whose effect text alone cannot
    // prove: shell grammar and interpreter code can reach past any
    // literal path the classifier saw. Its in-workspace auto-approval
    // therefore stands only where a real boundary confines the spawn
    // (a native layer on this host, or the container backend); without
    // one the owner decides, in either scoped mode. Full-access is the
    // owner's explicit opt-out and keeps its meaning. A routed call
    // spawns on its origin machine, whose boundary is the origin's own
    // fact — the daemon's marker describes this host only, so the
    // requirement applies to local execution (`local_execution`).
    // A routed call carries the origin's own declared boundary
    // (`remote_bounded`): an origin that declared no boundary is
    // unbounded exactly like a local host without one.
    let unbounded = match remote_bounded {
        Some(bounded) => !bounded,
        None => local_execution && !execution_is_bounded(context),
    };
    if unbounded
        && scope == WorkspaceScope::Workspace
        && definition.name == "execute_command"
        && context.approval_mode != ApprovalMode::FullAccess
    {
        return GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview,
        };
    }
    match context.approval_mode {
        ApprovalMode::FullAccess => GateDecision::AutoApproved,
        ApprovalMode::Workspace => {
            scope_gate_scoped(definition, context, scope, local_execution, remote_bounded)
        }
        ApprovalMode::AutoReview => crate::auto_review::gate_scoped(definition, context, scope),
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
                let candidates: Vec<std::path::PathBuf> = if definition.name == "execute_command" {
                    let command = context
                        .input
                        .get("command")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let env = crate::tools::execute_command::ExecuteEnvironment {
                        workspace_root: context.workspace_root.clone(),
                        scratch_root: context.scratch_root.clone(),
                        command_shell: context.command_shell.clone(),
                        session_id: Some(context.session_id.clone()),
                        data_dir: context.data_dir.clone(),
                        stop: context.stop.clone(),
                        output_sink: None,
                    };
                    let cwd = crate::tools::execute_command::resolve_command_directory(
                        context.input.get("cwd"),
                        &context.workspace_root,
                    );
                    crate::tools::execute_command::outside_candidates(command, &cwd, &env)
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
