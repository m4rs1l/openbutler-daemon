use super::*;

/// The schemas the summariser sees: the same catalog the turn sends —
/// the engine strips executors for every estimate and sends schemas
/// only (source `createModelTools` with a deny-all approve, L2780).
pub(super) fn compaction_tools(
    data_root: &std::path::Path,
    workspace_root: Option<&str>,
    command_shell: Option<&str>,
) -> Value {
    // The turn's own fallback: its data root (agent/mod.rs L336-339).
    let workspace = workspace_root
        .map(PathBuf::from)
        .unwrap_or_else(|| data_root.to_path_buf());
    let mut tools = serde_json::Map::new();
    for name in ["execute_command", "question"] {
        let Some(definition) = native_definition(name, &workspace, command_shell) else {
            continue;
        };
        let Ok(tool) = sidecar_tool(&definition) else {
            continue;
        };
        let mut shape = serde_json::Map::new();
        if let Some(description) = tool.description {
            shape.insert("description".to_owned(), Value::String(description));
        }
        shape.insert("parameters".to_owned(), tool.parameters);
        tools.insert(tool.name, Value::Object(shape));
    }
    Value::Object(tools)
}
