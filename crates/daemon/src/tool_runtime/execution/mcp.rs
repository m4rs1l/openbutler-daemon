//! MCP tool execution: discovery registration and the door call.
//!
//! MCP tools are not workspace tools: they register per turn from
//! the account's discovered set, carry an unknown-effect declaration
//! (outside scope, always gated below FullAccess), and execute
//! through the sidecar pool — the daemon decides, the sidecar only
//! connects and calls.

use std::collections::HashSet;

use openbutler_protocol::sidecar::McpListedServer;
use serde_json::json;

use crate::tool_runtime::pipeline::{
    MAX_TOOL_RESULT_CHARS, ToolCallContext, ToolDefinition, ToolFuture,
};
use crate::tool_runtime::workspace_scope::WorkspaceScope;

/// The declared effect every MCP tool carries: nothing is vouched
/// for, so the gate treats every call as outside and unknown.
pub const UNKNOWN_EFFECT_JSON: &str = "{\"change\":\"unknown\",\"data\":\"unknown\",\"network\":\"unknown\",\"reversible\":\"unknown\",\"outbound\":\"unknown\"}";

/// MCP tools never claim workspace scope.
pub fn scope_outside(_context: &ToolCallContext) -> WorkspaceScope {
    WorkspaceScope::Outside
}

/// One discovered MCP tool, bound for one turn.
pub struct RegisteredMcpTool {
    /// The registered (namespaced) tool name the model calls.
    pub namespaced: String,
    /// The pipeline definition for this tool.
    pub definition: ToolDefinition,
    /// The server/this-tool identity the kernel turns into the
    /// call context at dispatch time.
    pub server_id: String,
    pub tool_name: String,
    /// The model-facing description (server prefix + source suffix).
    pub sidecar_description: String,
}

/// The execution home a listed server runs in: daemon-local
/// definitions carry no prefix; origin definitions ride the relay
/// under a `client:` id prefix. The home is part of the registered
/// name, so a wrong-home call is unrepresentable — the model picks
/// a name, never a host.
fn home_of(server_id: &str) -> (&'static str, &str) {
    match server_id.strip_prefix("client:") {
        Some(rest) => ("client", rest),
        None => ("daemon", server_id),
    }
}

/// `<home>__<server>__<tool>` with every unsafe character folded
/// to `_` and a hash suffix past the cap, so provider tool names
/// stay valid and distinct.
pub fn register_name(server_id: &str, tool: &str) -> String {
    let (home, bare_server) = home_of(server_id);
    let raw = format!("{home}__{bare_server}__{tool}");
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.len() <= 128 {
        return cleaned;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in raw.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}-{hash:016x}", &cleaned[..111])
}

/// Builds one turn's registrations from a discovery answer. Servers
/// that failed to connect are logged and skipped; a tool whose
/// schema is not an object or whose registered name collides is
/// skipped the same way — one bad server never fails the turn.
pub fn register(
    listed: Vec<McpListedServer>,
    logger: &crate::logging::Logger,
) -> Vec<RegisteredMcpTool> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for server in listed {
        if let Some(error) = &server.error {
            logger.warn(
                "mcp.server_unavailable",
                serde_json::json!({"server": server.id, "error": error})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            continue;
        }
        for tool in server.tools {
            if !tool.input_schema.is_object() {
                logger.warn(
                    "mcp.tool_skipped",
                    serde_json::json!({"server": server.id, "tool": tool.name, "reason": "schema-not-object"}).as_object().cloned().unwrap_or_default(),
                );
                continue;
            }
            let namespaced = register_name(&server.id, &tool.name);
            if !seen.insert(namespaced.clone()) {
                logger.warn(
                    "mcp.tool_skipped",
                    serde_json::json!({"tool": namespaced, "reason": "name-collision"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                continue;
            }
            let description = match tool.description.as_deref().map(str::trim) {
                Some(text) if !text.is_empty() => format!("[MCP server {}] {}", server.id, text),
                _ => format!("[MCP server {}] {}", server.id, tool.name),
            };
            let definition = ToolDefinition {
                provider_id: "mcp".into(),
                name: std::borrow::Cow::Owned(namespaced.clone()),
                description: description.clone(),
                parameters: tool.input_schema,
                effect_json: UNKNOWN_EFFECT_JSON,
                max_result_chars: MAX_TOOL_RESULT_CHARS,
                scope: scope_outside,
                execute: execute_mcp,
            };
            let sidecar_description = format!(
                "{description}\nSource: mcp/{}. Declared effects: {UNKNOWN_EFFECT_JSON}.",
                server.id
            );
            out.push(RegisteredMcpTool {
                namespaced,
                definition,
                server_id: server.id.clone(),
                tool_name: tool.name,
                sidecar_description,
            });
        }
    }
    out
}

/// Runs one MCP call through the sidecar pool. The context carries
/// the call state (door, resolved definitions, server, tool) —
/// attached by the kernel for registered tools only.
pub fn execute_mcp(context: &ToolCallContext) -> ToolFuture {
    let Some(mcp) = context.mcp.clone() else {
        return Box::pin(async {
            json!({ "status": "error", "error": "MCP tool has no call context." })
        });
    };
    let arguments = context.input.clone();
    let timeout = std::time::Duration::from_secs(context.timeout_seconds.max(1));
    Box::pin(async move {
        match mcp
            .door
            .mcp_call(
                &mcp.account_key,
                (*mcp.servers).clone(),
                &mcp.server_id,
                &mcp.tool_name,
                arguments,
                timeout,
            )
            .await
        {
            Ok(result) => result,
            Err(error) => {
                let message = match &error {
                    crate::sidecar::DoorError::Io(inner) => inner.clone(),
                    other => other.to_string(),
                };
                json!({ "status": "error", "error": message })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use openbutler_protocol::sidecar::McpToolDef;

    fn listed(id: &str, tools: Vec<McpToolDef>) -> McpListedServer {
        McpListedServer {
            id: id.to_owned(),
            tools,
            error: None,
        }
    }

    fn tool(name: &str) -> McpToolDef {
        McpToolDef {
            name: name.to_owned(),
            description: None,
            input_schema: json!({ "type": "object", "properties": {} }),
        }
    }

    #[test]
    fn register_name_folds_and_caps() {
        assert_eq!(register_name("echo", "say hi"), "daemon__echo__say_hi");
        assert_eq!(
            register_name("client:echo", "say hi"),
            "client__echo__say_hi"
        );
        assert_eq!(register_name("a/b", "c.d"), "daemon__a_b__c_d");
        let long = register_name(&"s".repeat(80), &"t".repeat(80));
        assert!(long.len() <= 128, "capped: {}", long.len());
        assert!(
            long.starts_with("daemon__"),
            "home prefix survives the cap: {long}"
        );
        assert!(long.contains('-'), "hash suffix present: {long}");
    }

    #[test]
    fn register_skips_failures_collisions_and_bad_schemas() {
        let mut bad_schema = tool("broken");
        bad_schema.input_schema = json!("not-an-object");
        let registered = register(
            vec![
                McpListedServer {
                    id: "dead".to_owned(),
                    tools: vec![],
                    error: Some("spawn failed".to_owned()),
                },
                listed("echo", vec![tool("echo"), tool("echo"), bad_schema]),
            ],
            &crate::logging::Logger::discarded(),
        );
        assert_eq!(registered.len(), 1, "one clean registration survives");
        assert_eq!(registered[0].namespaced, "daemon__echo__echo");
        assert_eq!(registered[0].definition.provider_id, "mcp");
        assert_eq!(registered[0].definition.effect_json, UNKNOWN_EFFECT_JSON);
        assert!(
            registered[0]
                .sidecar_description
                .contains("Source: mcp/echo."),
            "{}",
            registered[0].sidecar_description
        );
    }
}
