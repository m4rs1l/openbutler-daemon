//! `session_search`: the derived index answers keyword searches, numbers
//! hits like `session_read`, runs phrase then all-keyword then any-keyword
//! tiers, drops the keywords that appear everywhere, caps one session's share,
//! hides tool output unless asked, and keeps up with changed and deleted files.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{session_id, temp_data_dir, write_session};
use openbutler_daemon::settings::PolicyTriple;
use openbutler_daemon::tool_runtime::catalog::native_definition;
use openbutler_daemon::tool_runtime::execution::ExecutionHost;
use openbutler_daemon::tool_runtime::pipeline::{ToolCallContext, ToolDefinition};
use openbutler_daemon::tools::sessions::create_session_search_tool;
use serde_json::{Value, json};

fn context(root: &Path, input: Value) -> ToolCallContext {
    ToolCallContext::new(
        input,
        PolicyTriple::FULL_ACCESS,
        root.to_path_buf(),
        ExecutionHost::Client,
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
    { "kind": "tool", "command": "shell apt install docker", "result": "ok", "tool": "shell" }
"#;
    write_session(&root, &id, &session_body(&id, None, entries));
    let tool = create_session_search_tool();
    let result = run(&tool, &context(&root, json!({ "query": "docker" }))).await;
    assert_eq!(result["status"], "completed", "{result}");
    let matches = result["matches"].as_array().unwrap();
    assert!(!matches.is_empty());
    // Reasoning is not a display entry, so the assistant text is entry 2 and
    // the tool entry is 3 - the numbering session_read windows use. The
    // shorter tool command outranks the assistant sentence for `docker`.
    assert_eq!(matches[0]["entry"], 3);
    assert_eq!(matches[0]["kind"], "command");
    assert_eq!(matches[0]["sessionId"], id);
    // A single keyword never runs the phrase tier.
    assert_eq!(matches[0]["tier"], "strict");
    assert!(matches[0]["snippet"].as_str().unwrap().contains("[docker]"));
    assert_eq!(result["terms"], json!(["docker"]));
    assert_eq!(result["dropped"], json!([]));
    assert!(result["indexedSessions"].as_i64().unwrap() >= 1);
    // The same entry number opens in session_read.
    let read = openbutler_daemon::tools::sessions::create_session_read_tool();
    let page = run(
        &read,
        &context(&root, json!({ "session": id, "offset": 3, "limit": 1 })),
    )
    .await;
    assert_eq!(page["entries"][0]["kind"], "tool");
    assert_eq!(page["entries"][0]["command"], "shell apt install docker");
}

#[tokio::test]
async fn a_keyword_that_is_absent_falls_through_to_the_relaxed_tier() {
    let root = temp_data_dir("search-tiers");
    let docker_only = session_id(2);
    let suffix_only = session_id(3);
    write_session(
        &root,
        &docker_only,
        &session_body(
            &docker_only,
            None,
            r#"{ "kind": "assistant", "text": "docker is available" }"#,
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
    // No row holds both words: strict finds nothing, so the relaxed tier is
    // what returns these two rows, and the result says so.
    let both = run(&tool, &context(&root, json!({ "query": "docker install" }))).await;
    assert_eq!(both["status"], "completed");
    assert_eq!(both["total"], 2);
    assert_eq!(both["matches"][0]["tier"], "relaxed");
    // A prefix on the query side finds the inflected word.
    let prefix = run(&tool, &context(&root, json!({ "query": "install" }))).await;
    assert_eq!(prefix["total"], 1);
    assert_eq!(prefix["matches"][0]["sessionId"], suffix_only);
}

#[tokio::test]
async fn a_phrase_outranks_a_session_that_repeats_one_prefix() {
    let root = temp_data_dir("search-phrase");
    let series = session_id(8);
    let other = session_id(9);
    write_session(
        &root,
        &series,
        &session_body(
            &series,
            None,
            r#"{ "kind": "user", "text": "quantum computing final episode" }"#,
        ),
    );
    // The word that used to win by matching `black*` and shouting.
    write_session(
        &root,
        &other,
        &session_body(
            &other,
            None,
            r#"{ "kind": "assistant", "text": "quantumium quantumium quantumium quantumium quantumium was done was done" }"#,
        ),
    );
    let tool = create_session_search_tool();
    let result = run(
        &tool,
        &context(&root, json!({ "query": "quantum computing" })),
    )
    .await;
    assert_eq!(result["status"], "completed", "{result}");
    let matches = result["matches"].as_array().unwrap();
    assert!(!matches.is_empty(), "{result}");
    assert_eq!(
        matches[0]["sessionId"], series,
        "the series chat must outrank the repetition: {result}"
    );
    assert_eq!(matches[0]["tier"], "phrase");
}

#[tokio::test]
async fn very_common_keywords_are_dropped_and_the_result_names_them() {
    let root = temp_data_dir("search-frequency");
    let id = session_id(10);
    let mut entries = String::new();
    for index in 0..60 {
        entries.push_str(&format!(
            "{{ \"kind\": \"assistant\", \"text\": \"the filler {index}\" }},"
        ));
    }
    entries.push_str("{ \"kind\": \"assistant\", \"text\": \"needle here\" }");
    write_session(&root, &id, &session_body(&id, None, &entries));
    let tool = create_session_search_tool();
    let result = run(&tool, &context(&root, json!({ "query": "needle the" }))).await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["terms"], json!(["needle"]), "{result}");
    assert_eq!(result["dropped"], json!(["the"]), "{result}");
    assert_eq!(result["total"], 1, "{result}");
}

#[tokio::test]
async fn a_short_phrase_match_does_not_hide_the_strict_tier() {
    let root = temp_data_dir("search-merge");
    let exact = session_id(11);
    let both_words = session_id(12);
    write_session(
        &root,
        &exact,
        &session_body(
            &exact,
            None,
            r#"{ "kind": "user", "text": "quantum computing notes" }"#,
        ),
    );
    write_session(
        &root,
        &both_words,
        &session_body(
            &both_words,
            None,
            r#"{ "kind": "assistant", "text": "computing terminal for quantum listing" }"#,
        ),
    );
    let tool = create_session_search_tool();
    let result = run(
        &tool,
        &context(&root, json!({ "query": "quantum computing" })),
    )
    .await;
    let matches = result["matches"].as_array().unwrap();
    // The phrase row cannot fill a page of eight, so the strict tier runs too
    // and its row joins the page.
    assert!(matches.len() >= 2, "{result}");
    let mut seen = std::collections::HashSet::new();
    for row in matches {
        let key = (
            row["sessionId"].as_str().unwrap().to_owned(),
            row["entry"].as_i64().unwrap(),
        );
        assert!(seen.insert(key), "a row came back twice: {result}");
    }
    let phrase_row = matches
        .iter()
        .find(|row| row["sessionId"] == json!(exact))
        .unwrap();
    assert_eq!(phrase_row["tier"], "phrase");
}

#[tokio::test]
async fn one_session_cannot_fill_the_page() {
    let root = temp_data_dir("search-cap");
    let id = session_id(13);
    let mut entries = String::new();
    for index in 0..5 {
        entries.push_str(&format!(
            "{{ \"kind\": \"assistant\", \"text\": \"needle number {index}\" }},"
        ));
    }
    entries.push_str("{ \"kind\": \"assistant\", \"text\": \"closing line\" }");
    write_session(&root, &id, &session_body(&id, None, &entries));
    let tool = create_session_search_tool();
    let result = run(
        &tool,
        &context(&root, json!({ "query": "needle", "limit": 10 })),
    )
    .await;
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2, "{result}");
    assert_eq!(result["total"], 2);
}

#[tokio::test]
async fn tool_output_is_hidden_unless_requested() {
    let root = temp_data_dir("search-outputs");
    let id = session_id(4);
    let entries = r#"
    { "kind": "tool", "command": "shell echo hi", "result": "needleword inside output", "tool": "shell" }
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
async fn a_changed_record_is_reindexed_and_a_deleted_one_disappears() {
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

    // The store is the source: saving the changed record is what the
    // next search must see — the import landed the first version.
    let changed = openbutler_daemon::state::parse_record(&session_body(
        &id,
        None,
        r#"{ "kind": "assistant", "text": "alpha arrived" }"#,
    ))
    .expect("record parses");
    openbutler_daemon::state::save_session(&root, &changed, true).expect("the rows land");
    let after = run(&tool, &context(&root, json!({ "query": "alpha" }))).await;
    assert_eq!(after["total"], 1);

    // Remove the rows the way retention's apply does: the index drops
    // what the store no longer holds.
    let connection = rusqlite::Connection::open(root.join("openbutler.db")).unwrap();
    connection
        .execute(
            "DELETE FROM openbutler_session_entries WHERE session_id = ?1",
            [&id],
        )
        .unwrap();
    connection
        .execute(
            "DELETE FROM openbutler_sessions WHERE session_id = ?1",
            [&id],
        )
        .unwrap();
    drop(connection);
    let gone = run(&tool, &context(&root, json!({ "query": "alpha" }))).await;
    assert_eq!(gone["total"], 0);
    assert_eq!(gone["indexedSessions"], 0);
}

#[test]
fn the_catalog_carries_the_search_tool() {
    let root = std::path::PathBuf::from(".");
    let definition = native_definition("session_search", &root, None).expect("session_search");
    assert_eq!(definition.max_result_chars, 16_000);
    let description = definition.description.to_lowercase();
    assert!(description.contains("keywords"));
    assert!(description.contains("tier"));
    assert!(description.contains("session_read"));
    assert!(description.contains("roots of four or more letters"));
    // "workspace" is not a product concept any more: the tool takes no scope.
    assert!(!description.contains("workspace"));
    assert!(definition.parameters["properties"].get("scope").is_none());
    assert_eq!(
        definition.parameters["properties"]["query"]["description"],
        "Two to four distinctive keywords, not a sentence."
    );
}

#[test]
fn the_tiers_pin_the_prefix_rule() {
    // The phrase tier is the words the caller typed, adjacent, with no prefix.
    assert_eq!(
        openbutler_daemon::index::phrase_query(&["quantum".to_owned(), "computing".to_owned()]),
        Some("\"quantum computing\"".to_owned())
    );
    assert_eq!(
        openbutler_daemon::index::phrase_query(&["black".to_owned()]),
        None
    );
    // A root of four or more letters is a prefix; a shorter one is a whole
    // word, because a two-letter prefix would match half the vocabulary.
    assert_eq!(
        openbutler_daemon::index::strict_query(&["black".to_owned(), "ssh".to_owned()]),
        Some("\"black\"* AND \"ssh\"".to_owned())
    );
    assert_eq!(
        openbutler_daemon::index::relaxed_query(&["black".to_owned(), "ssh".to_owned()]),
        Some("\"black\"* OR \"ssh\"".to_owned())
    );
    // A quote in a token cannot break out of the phrase.
    assert_eq!(
        openbutler_daemon::index::relaxed_query(&["a\"b".to_owned()]),
        Some("\"a\"\"b\"".to_owned())
    );
}
