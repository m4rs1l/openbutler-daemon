//! Classify probes answered where the files are.

use std::path::{Path, PathBuf};

use openbutler_protocol::job::{ClassifyAnswer, ClassifyRequest, JOB_CLASSIFY, ScopeAnswer};

use crate::settings::ApprovalMode;
use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::pipeline::ToolCallContext;
use crate::tool_runtime::workspace_scope::WorkspaceScope;
use openbutler_protocol::session::ExecutionHost;

/// Answers one classify probe with this machine's own catalog scope
/// hooks — classification is computed where the files are (spec).
/// An unknown tool or an unbuildable context answers `Unknown`
/// (fail closed: the gate asks).
pub(super) fn classify_probe(probe: &ClassifyRequest, data_dir: &Path) -> ScopeAnswer {
    let root = std::fs::canonicalize(&probe.workspace_root)
        .unwrap_or_else(|_| PathBuf::from(&probe.workspace_root));
    let Some(definition) = native_definition(&probe.tool, &root, None) else {
        return ScopeAnswer::Unknown;
    };
    let scratch = crate::config::session_scratch_root(&probe.account, &probe.session_id);
    let Ok(context) = ToolCallContext::new(
        probe.input.clone(),
        ApprovalMode::Workspace,
        root,
        ExecutionHost::Client,
        scratch,
        data_dir.to_path_buf(),
        probe.session_id.clone(),
        None,
    ) else {
        return ScopeAnswer::Unknown;
    };
    let context = context.with_account(probe.account.clone());
    match (definition.scope)(&context) {
        WorkspaceScope::Workspace => ScopeAnswer::Workspace,
        WorkspaceScope::Outside => ScopeAnswer::Outside,
        WorkspaceScope::State => ScopeAnswer::State,
        WorkspaceScope::Unknown => ScopeAnswer::Unknown,
    }
}

/// The classify answer frame, id echoed from the probe it answers.
pub(super) fn classify_frame(id: &str, answer: ScopeAnswer) -> Option<Vec<u8>> {
    let mut frame = openbutler_protocol::envelope::DaemonRequest::new(id, JOB_CLASSIFY);
    frame.payload = serde_json::to_value(ClassifyAnswer { scope: answer })
        .ok()?
        .as_object()?
        .clone();
    let mut bytes = serde_json::to_vec(&frame).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}
