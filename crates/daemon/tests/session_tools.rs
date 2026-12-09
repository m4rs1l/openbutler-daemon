//! `session_list` and `session_read`: the picker query and one transcript
//! window. Fixtures are written with the shared record builder, so the
//! on-disk contract these tools read is the real one.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

use common::{canonical_root, pretty_session, session_id, temp_data_dir, write_session};
use openbutler_daemon::settings::ApprovalMode;
use openbutler_daemon::tool_runtime::catalog::native_definition;
use openbutler_daemon::tool_runtime::execution::ExecutionHost;
use openbutler_daemon::tool_runtime::pipeline::{ToolCallContext, ToolDefinition};
use openbutler_daemon::tools::sessions::{create_session_list_tool, create_session_read_tool};
use serde_json::{Value, json};

fn context(root: &Path, input: Value) -> ToolCallContext {
    ToolCallContext::new(
        input,
        ApprovalMode::FullAccess,
        root.to_path_buf(),
        ExecutionHost::Client,
        root.join("scratch"),
        root.to_path_buf(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .unwrap()
}

/// The same context with a workspace that is not the data directory: a
/// root may never overlap the state set, so scoped-list tests keep the
/// two apart exactly as attach refuses the overlap.
fn context_scoped(data: &Path, workspace: &Path, input: Value) -> ToolCallContext {
    ToolCallContext::new(
        input,
        ApprovalMode::FullAccess,
        workspace.to_path_buf(),
        ExecutionHost::Client,
        workspace.join("scratch"),
        data.to_path_buf(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .unwrap()
}

async fn run(definition: &ToolDefinition, context: &ToolCallContext) -> Value {
    (definition.execute)(context).await
}

/// A record with exactly the entries the test names, in the writer's pretty
/// shape (the id is verified against the file's own contents).
fn session_with_entries(id: &str, entries: &str) -> String {
    let template = r#"{
  "version": 1,
  "id": "__ID__",
  "title": "Fixture chat",
  "createdAt": "2026-11-15T20:00:00.000Z",
  "updatedAt": "2026-11-15T20:00:00.000Z",
  "providerId": "test-provider",
  "modelId": "test-model",
  "hasUserMessage": true,
  "entries": [ __ENTRIES__ ],
  "conversation": []
}
"#;
    template
        .replace("__ID__", id)
        .replace("__ENTRIES__", entries)
}

#[tokio::test]
async fn session_list_orders_newest_first_and_honours_the_limit() {
    let root = temp_data_dir("session-list");
    let older = session_id(1);
    let newer = session_id(2);
    write_session(
        &root,
        &older,
        &pretty_session(&older, None, "Older chat", true).replace("20:05:00.000Z", "20:01:00.000Z"),
    );
    write_session(
        &root,
        &newer,
        &pretty_session(&newer, None, "Newer chat", true),
    );
    let tool = create_session_list_tool();

    let all = run(&tool, &context(&root, json!({}))).await;
    assert_eq!(all["status"], "completed");
    assert_eq!(all["scope"], "all");
    assert_eq!(all["count"], 2);
    assert_eq!(all["sessions"][0]["id"], newer);
    assert_eq!(all["sessions"][1]["id"], older);

    let limited = run(&tool, &context(&root, json!({ "limit": 1 }))).await;
    assert_eq!(limited["count"], 1);
    assert_eq!(limited["sessions"][0]["id"], newer);

    let bad = run(&tool, &context(&root, json!({ "scope": "everything" }))).await;
    assert_eq!(bad["status"], "invalid");
    assert_eq!(bad["error"], "scope must be \"workspace\" or \"all\".");
}

#[tokio::test]
async fn session_list_narrows_to_the_calling_workspace() {
    let root = temp_data_dir("session-scope");
    let workspace_dir = temp_data_dir("session-scope-ws");
    let here = session_id(1);
    let elsewhere = session_id(2);
    let workspace = canonical_root(&workspace_dir);
    write_session(
        &root,
        &here,
        &pretty_session(&here, Some(&workspace), "Here", true),
    );
    write_session(
        &root,
        &elsewhere,
        &pretty_session(&elsewhere, Some("/somewhere/else"), "Elsewhere", true),
    );
    let tool = create_session_list_tool();
    let scoped = run(
        &tool,
        &context_scoped(&root, &workspace_dir, json!({ "scope": "workspace" })),
    )
    .await;
    assert_eq!(scoped["scope"], "workspace");
    assert_eq!(scoped["count"], 1);
    assert_eq!(scoped["sessions"][0]["id"], here);
}

#[tokio::test]
async fn session_read_pages_entries_and_omits_reasoning() {
    let root = temp_data_dir("session-read");
    let id = session_id(7);
    let entries = r#"
    { "kind": "user", "text": "start", "source": "terminal" },
    { "kind": "reasoning", "text": "the private thought" },
    { "kind": "tool", "command": "execute_command ls", "result": "a.txt", "tool": "execute_command" },
    { "kind": "assistant", "text": "done" }
"#;
    write_session(&root, &id, &session_with_entries(&id, entries));
    let tool = create_session_read_tool();

    let page = run(
        &tool,
        &context(&root, json!({ "session": id, "offset": 2, "limit": 2 })),
    )
    .await;
    assert_eq!(page["status"], "completed");
    assert_eq!(page["entryCount"], 3);
    assert_eq!(page["offset"], 2);
    assert_eq!(page["endOffset"], 3);
    assert_eq!(page["hasMore"], false);
    assert_eq!(page["truncated"], false);
    let projected = page["entries"].as_array().unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0]["kind"], "tool");
    assert_eq!(projected[0]["command"], "execute_command ls");
    assert_eq!(projected[0]["result"], "a.txt");
    assert_eq!(projected[1]["kind"], "assistant");
    assert_eq!(projected[1]["text"], "done");
    // The hash covers the whole file; both reads report the same one.
    let sha = page["sha256"].as_str().unwrap();
    assert_eq!(sha.len(), 64);
    let full = run(&tool, &context(&root, json!({ "session": id }))).await;
    assert_eq!(full["sha256"], sha);
    assert_eq!(full["entries"][0]["kind"], "user");
    assert_eq!(full["entries"][0]["source"], "terminal");
}

#[tokio::test]
async fn session_read_resolves_a_prefix_and_reports_ambiguity() {
    let root = temp_data_dir("session-prefix");
    let first = session_id(1);
    let second = session_id(2);
    write_session(&root, &first, &pretty_session(&first, None, "One", true));
    write_session(&root, &second, &pretty_session(&second, None, "Two", true));
    let tool = create_session_read_tool();

    let exact = run(&tool, &context(&root, json!({ "session": first }))).await;
    assert_eq!(exact["status"], "completed");
    assert_eq!(exact["session"]["id"], first);

    let ambiguous = run(&tool, &context(&root, json!({ "session": "ses-" }))).await;
    assert_eq!(ambiguous["status"], "ambiguous");
    let candidates = ambiguous["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);

    let missing = run(&tool, &context(&root, json!({ "session": "ses-ZZZZZ" }))).await;
    assert_eq!(missing["status"], "not_found");

    let short = run(&tool, &context(&root, json!({ "session": "ses" }))).await;
    assert_eq!(short["status"], "invalid");
}

#[tokio::test]
async fn session_read_rejects_a_bad_window() {
    let root = temp_data_dir("session-window");
    let id = session_id(3);
    write_session(&root, &id, &pretty_session(&id, None, "Chat", true));
    let tool = create_session_read_tool();
    let both = run(
        &tool,
        &context(&root, json!({ "session": id, "offset": 1, "around": 1 })),
    )
    .await;
    assert_eq!(both["status"], "invalid");
    assert_eq!(both["error"], "Use either offset or around, not both.");

    let beyond = run(
        &tool,
        &context(&root, json!({ "session": id, "offset": 99 })),
    )
    .await;
    assert_eq!(beyond["status"], "invalid");
    assert_eq!(
        beyond["error"],
        "offset is beyond the end of the session transcript."
    );
}

#[test]
fn session_tools_are_read_only_and_catalogued() {
    let root = PathBuf::from(".");
    for name in ["session_list", "session_read"] {
        let definition = native_definition(name, &root, None).expect(name);
        assert!(
            definition.max_result_chars > 0,
            "{name} must carry a result budget"
        );
    }
}
