//! `session_search`: the derived index answers keyword searches, numbers
//! hits like `session_read`, joins words with OR, matches prefixes, hides
//! tool output unless asked, and keeps up with changed and deleted files.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{canonical_root, session_id, temp_data_dir, write_session};
use openbutler_daemon::settings::ApprovalMode;
use openbutler_daemon::tool_runtime::catalog::native_definition;
use openbutler_daemon::tool_runtime::pipeline::{ToolCallContext, ToolDefinition};
use openbutler_daemon::tools::sessions::create_session_search_tool;
use serde_json::{Value, json};

fn context(root: &Path, input: Value) -> ToolCallContext {
    ToolCallContext::new(
        input,
        ApprovalMode::FullAccess,
        root.to_path_buf(),
        root.join("scratch"),
        root.to_path_buf(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .unwrap()
}

async fn run(definition: &ToolDefinition, context: &ToolCallContext) -> Value {
    (definition.execute)(context).await
}

/// A record with the given entries; the id is verified against the file's
/// own contents by the state layer.
fn session_body(id: &str, workspace: Option<&str>, entries: &str) -> String {
    let workspace_field = match workspace {
        Some(root) => format!("  \"workspaceRoot\": {root:?},\n"),
        None => String::new(),
    };
    let template = r#"{
  "version": 1,
  "id": "__ID__",
  "title": "Fixture chat",
  "createdAt": "2026-11-15T20:00:00.000Z",
  "updatedAt": "2026-11-15T20:00:00.000Z",
  "providerId": "test-provider",
  "modelId": "test-model",
  "hasUserMessage": true,
__WS__  "entries": [ __ENTRIES__ ],
  "conversation": []
}
"#;
    template
        .replace("__ID__", id)
        .replace("__WS__", &workspace_field)
        .replace("__ENTRIES__", entries)
}

#[tokio::test]
async fn search_finds_an_entry_and_numbers_it_like_session_read() {
    let root = temp_data_dir("search-numbering");
    let id = session_id(1);
    let entries = r#"
    { "kind": "user", "text": "start" },
    { "kind": "reasoning", "text": "the private thought" },
    { "kind": "assistant", "text": "we installed docker with apt" },
    { "kind": "tool", "command": "execute_command apt install docker", "result": "ok", "tool": "execute_command" }
"#;
    write_session(&root, &id, &session_body(&id, None, entries));
    let tool = create_session_search_tool();
    let result = run(&tool, &context(&root, json!({ "query": "docker" }))).await;
    assert_eq!(result["status"], "completed", "{result}");
    let matches = result["matches"].as_array().unwrap();
    assert!(!matches.is_empty());
    // Reasoning is not a display entry, so the assistant text is entry 2 and
    // the tool entry is 3 - the numbering session_read windows use.
    assert_eq!(matches[0]["entry"], 2);
    assert_eq!(matches[0]["kind"], "assistant");
    assert_eq!(matches[0]["sessionId"], id);
    assert!(matches[0]["snippet"].as_str().unwrap().contains("[docker]"));
    assert!(result["indexedSessions"].as_i64().unwrap() >= 1);
    // The same entry number opens in session_read.
    let read = openbutler_daemon::tools::sessions::create_session_read_tool();
    let page = run(
        &read,
        &context(&root, json!({ "session": id, "offset": 2, "limit": 1 })),
    )
    .await;
    assert_eq!(page["entries"][0]["kind"], "assistant");
    assert_eq!(page["entries"][0]["text"], "we installed docker with apt");
}

#[tokio::test]
async fn search_joins_words_with_or_and_matches_prefixes() {
    let root = temp_data_dir("search-or");
    let docker_only = session_id(2);
    let suffix_only = session_id(3);
    write_session(
        &root,
        &docker_only,
        &session_body(
            &docker_only,
            None,
            r#"{ "kind": "assistant", "text": "docker is installed" }"#,
        ),
    );
    write_session(
        &root,
        &suffix_only,
        &session_body(
            &suffix_only,
            None,
            r#"{ "kind": "assistant", "text": "we discussed the installation steps" }"#,
        ),
    );
    let tool = create_session_search_tool();
    // No single row holds both words: AND would return nothing, OR returns
    // both sessions.
    let both = run(&tool, &context(&root, json!({ "query": "docker install" }))).await;
    assert_eq!(both["status"], "completed");
    assert_eq!(both["total"], 2);
    // A prefix on the query side finds the inflected word.
    let prefix = run(&tool, &context(&root, json!({ "query": "install" }))).await;
    assert_eq!(prefix["total"], 1);
    assert_eq!(prefix["matches"][0]["sessionId"], suffix_only);
}

#[tokio::test]
async fn tool_output_is_hidden_unless_requested() {
    let root = temp_data_dir("search-outputs");
    let id = session_id(4);
    let entries = r#"
    { "kind": "tool", "command": "execute_command echo hi", "result": "needleword inside output", "tool": "execute_command" }
"#;
    write_session(&root, &id, &session_body(&id, None, entries));
    let tool = create_session_search_tool();
    let hidden = run(&tool, &context(&root, json!({ "query": "needleword" }))).await;
    assert_eq!(hidden["total"], 0, "{hidden}");
    let shown = run(
        &tool,
        &context(
            &root,
            json!({ "query": "needleword", "includeOutputs": true }),
        ),
    )
    .await;
    assert_eq!(shown["total"], 1);
    assert_eq!(shown["matches"][0]["kind"], "output");
}

#[tokio::test]
async fn a_changed_file_is_reindexed_and_a_deleted_one_disappears() {
    let root = temp_data_dir("search-sync");
    let id = session_id(5);
    write_session(
        &root,
        &id,
        &session_body(&id, None, r#"{ "kind": "assistant", "text": "beta only" }"#),
    );
    let tool = create_session_search_tool();
    let before = run(&tool, &context(&root, json!({ "query": "alpha" }))).await;
    assert_eq!(before["total"], 0);

    // Rewrite the same file with the word; the next search must see it.
    std::thread::sleep(std::time::Duration::from_millis(10));
    write_session(
        &root,
        &id,
        &session_body(
            &id,
            None,
            r#"{ "kind": "assistant", "text": "alpha arrived" }"#,
        ),
    );
    let after = run(&tool, &context(&root, json!({ "query": "alpha" }))).await;
    assert_eq!(after["total"], 1);

    // Remove the file: its rows must go with it.
    std::fs::remove_dir_all(root.join("sessions").join(&id)).unwrap();
    let gone = run(&tool, &context(&root, json!({ "query": "alpha" }))).await;
    assert_eq!(gone["total"], 0);
    assert_eq!(gone["indexedSessions"], 0);
}

#[tokio::test]
async fn scope_narrows_to_the_calling_workspace() {
    let root = temp_data_dir("search-scope");
    let here = session_id(6);
    let elsewhere = session_id(7);
    let workspace = canonical_root(&root);
    write_session(
        &root,
        &here,
        &session_body(
            &here,
            Some(&workspace),
            r#"{ "kind": "assistant", "text": "sharedword here" }"#,
        ),
    );
    write_session(
        &root,
        &elsewhere,
        &session_body(
            &elsewhere,
            Some("/somewhere/else"),
            r#"{ "kind": "assistant", "text": "sharedword there" }"#,
        ),
    );
    let tool = create_session_search_tool();
    let all = run(&tool, &context(&root, json!({ "query": "sharedword" }))).await;
    assert_eq!(all["total"], 2);
    let scoped = run(
        &tool,
        &context(
            &root,
            json!({ "query": "sharedword", "scope": "workspace" }),
        ),
    )
    .await;
    assert_eq!(scoped["total"], 1);
    assert_eq!(scoped["matches"][0]["sessionId"], here);
}

#[test]
fn the_catalog_carries_the_search_tool() {
    let root = std::path::PathBuf::from(".");
    let definition = native_definition("session_search", &root, None).expect("session_search");
    assert_eq!(definition.max_result_chars, 16_000);
    let description = definition.description.to_lowercase();
    assert!(description.contains("keywords"));
    assert!(description.contains("prefix"));
    assert!(description.contains("or"));
    assert!(description.contains("session_read"));
}

#[test]
fn the_fts_query_is_an_or_of_prefix_phrases() {
    let tokens = vec!["docker".to_owned(), "install".to_owned()];
    assert_eq!(
        openbutler_daemon::indexing::fts_query(&tokens),
        "\"docker\"* OR \"install\"*"
    );
    // A quote in a token cannot break out of the phrase.
    let quoted = vec!["a\"b".to_owned()];
    assert_eq!(
        openbutler_daemon::indexing::fts_query(&quoted),
        "\"a\"\"b\"*"
    );
}
