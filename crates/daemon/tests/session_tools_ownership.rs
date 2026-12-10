//! Ownership scoping on the agent-facing `session_*` tools: a member
//! turn reaches only the sessions `session_owners` stamps with its
//! own id — the same rule the dispatch picker enforces. The tools
//! are auto-approved by scope, so without this filter a member's
//! agent could list, read and search every other account's
//! transcripts on the machine, secrets included. An unowned session
//! belongs to nobody; the `sessions.any` holder (admin) keeps the
//! whole machine; an empty account (the machine's own caller) is
//! unrestricted, as before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{session_id, temp_data_dir, write_session};
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::settings::ApprovalMode;
use openbutler_daemon::tool_runtime::execution::ExecutionHost;
use openbutler_daemon::tool_runtime::pipeline::{ToolCallContext, ToolDefinition};
use openbutler_daemon::tools::sessions::{
    create_session_list_tool, create_session_read_tool, create_session_search_tool,
};
use serde_json::{Value, json};

const MEMBER: &str = "usr-MEMBER0001";

fn context(root: &Path, input: Value, account: &str) -> ToolCallContext {
    ToolCallContext::new(
        input,
        ApprovalMode::Workspace,
        root.to_path_buf(),
        ExecutionHost::Client,
        root.join("scratch"),
        root.to_path_buf(),
        "ses-AAAAAAAAA".to_owned(),
        None,
    )
    .unwrap()
    .with_account(account.to_owned())
}

async fn run(definition: &ToolDefinition, context: &ToolCallContext) -> Value {
    (definition.execute)(context).await
}

fn body(id: &str, text: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "id": "{id}",
  "title": "Fixture chat",
  "createdAt": "2026-11-15T20:00:00.000Z",
  "updatedAt": "2026-11-15T20:00:00.000Z",
  "providerId": "test-provider",
  "modelId": "test-model",
  "hasUserMessage": true,
  "entries": [
    {{ "kind": "user", "text": "start", "source": "terminal" }},
    {{ "kind": "assistant", "text": "{text}" }}
  ],
  "conversation": []
}}
"#
    )
}

/// The fixture: the bootstrap admin, a member row, and three
/// sessions — the member's own, the admin's, and one nobody owns.
fn fixture(root: &Path) -> (String, String, String, String) {
    let store = UserStore::new(root);
    store.create("owner", "correct horse battery").unwrap();
    let admin_id = store
        .verify("owner", "correct horse battery")
        .unwrap()
        .expect("the admin account");
    let connection = rusqlite::Connection::open(root.join("openbutler.db")).unwrap();
    connection
        .execute(
            "INSERT INTO users
             (id, username, password_hash, role, enabled, created_at, updated_at)
             VALUES ('usr-MEMBER0001', 'guest', 'placeholder-not-a-verifier', 'member', 1,
                     '2026-12-02T00:00:00.000Z', '2026-12-02T00:00:00.000Z')",
            [],
        )
        .unwrap();

    let own = session_id(1);
    let theirs = session_id(2);
    let unowned = session_id(3);
    write_session(root, &own, &body(&own, "member own zebra fact"));
    write_session(root, &theirs, &body(&theirs, "admin quokka launch notes"));
    write_session(root, &unowned, &body(&unowned, "unowned wombat notes"));
    connection
        .execute(
            "INSERT INTO session_owners (session_id, user_id, created_at_ms)
             VALUES (?1, 'usr-MEMBER0001', 0)",
            [&own],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_owners (session_id, user_id, created_at_ms)
             VALUES (?1, ?2, 0)",
            rusqlite::params![theirs, admin_id],
        )
        .unwrap();
    drop(connection);

    (admin_id, own, theirs, unowned)
}

fn listed_ids(result: &Value) -> Vec<String> {
    result["sessions"]
        .as_array()
        .expect("the answer carries rows")
        .iter()
        .map(|row| row["id"].as_str().expect("an id").to_owned())
        .collect()
}

#[tokio::test]
async fn a_member_turn_lists_only_its_own_sessions() {
    let root = temp_data_dir("tool-scope-list");
    let (_admin, own, theirs, unowned) = fixture(&root);
    let tool = create_session_list_tool();

    let listed = run(&tool, &context(&root, json!({}), MEMBER)).await;
    assert_eq!(listed["status"], "completed", "{listed}");
    let ids = listed_ids(&listed);
    assert_eq!(ids, vec![own.clone()], "the member lists only its own");
    assert!(!ids.contains(&theirs), "the admin's session stays hidden");
    assert!(
        !ids.contains(&unowned),
        "an unowned session belongs to nobody"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_member_turn_cannot_read_another_accounts_transcript() {
    let root = temp_data_dir("tool-scope-read");
    let (_admin, own, theirs, _unowned) = fixture(&root);
    let tool = create_session_read_tool();

    // Control: the member's own session reads fine.
    let own_read = run(&tool, &context(&root, json!({ "session": own }), MEMBER)).await;
    assert_eq!(own_read["status"], "completed", "{own_read}");
    assert!(own_read.to_string().contains("zebra"), "{own_read}");

    // A foreign full id answers exactly like a missing one.
    let foreign = run(&tool, &context(&root, json!({ "session": theirs }), MEMBER)).await;
    assert_eq!(foreign["status"], "not_found", "{foreign}");
    assert!(!foreign.to_string().contains("quokka"), "{foreign}");

    // A shared prefix resolves inside the caller's scope only: the
    // foreign id is not a candidate, so no ambiguous list names it.
    let prefix = run(
        &tool,
        &context(&root, json!({ "session": "ses-0000" }), MEMBER),
    )
    .await;
    assert_eq!(prefix["status"], "completed", "{prefix}");
    assert_eq!(prefix["session"]["id"], own, "{prefix}");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_member_turn_searches_only_its_own_sessions() {
    let root = temp_data_dir("tool-scope-search");
    let (_admin, own, theirs, _unowned) = fixture(&root);
    let tool = create_session_search_tool();

    let foreign = run(&tool, &context(&root, json!({ "query": "quokka" }), MEMBER)).await;
    assert_eq!(foreign["status"], "completed", "{foreign}");
    assert_eq!(foreign["total"], 0, "{foreign}");
    assert_eq!(foreign["matches"], json!([]), "{foreign}");
    // The machine-wide index counts do not ride a scoped answer.
    assert!(foreign.get("indexedSessions").is_none(), "{foreign}");

    let own_hit = run(&tool, &context(&root, json!({ "query": "zebra" }), MEMBER)).await;
    assert_eq!(own_hit["status"], "completed", "{own_hit}");
    assert_eq!(own_hit["matches"][0]["sessionId"], own, "{own_hit}");
    assert_ne!(own_hit["matches"][0]["sessionId"], theirs);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_sessions_any_holder_keeps_the_whole_machine() {
    let root = temp_data_dir("tool-scope-admin");
    let (admin, own, theirs, unowned) = fixture(&root);
    let list = create_session_list_tool();
    let read = create_session_read_tool();
    let search = create_session_search_tool();

    // The turn loop resolves the admin's `sessions.any` into the
    // snapshot flag; the test context sets it the same way.
    let listed = run(
        &list,
        &context(&root, json!({}), &admin).with_sessions_unrestricted(true),
    )
    .await;
    let ids = listed_ids(&listed);
    assert!(ids.contains(&own), "{ids:?}");
    assert!(ids.contains(&theirs), "{ids:?}");
    assert!(ids.contains(&unowned), "{ids:?}");

    let foreign = run(
        &read,
        &context(&root, json!({ "session": theirs }), &admin).with_sessions_unrestricted(true),
    )
    .await;
    assert_eq!(foreign["status"], "completed", "{foreign}");
    assert!(foreign.to_string().contains("quokka"), "{foreign}");

    let hit = run(
        &search,
        &context(&root, json!({ "query": "quokka" }), &admin).with_sessions_unrestricted(true),
    )
    .await;
    assert_eq!(hit["matches"][0]["sessionId"], theirs, "{hit}");
    assert!(hit.get("indexedSessions").is_some(), "{hit}");

    let _ = std::fs::remove_dir_all(&root);
}
