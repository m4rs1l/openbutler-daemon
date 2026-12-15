//! A record the legacy writer left malformed - half an emoji from a UTF-16
//! slice, or a run of NUL bytes from a write that stopped - must still be
//! readable, searchable and openable. The repair is narrow: only those two
//! shapes are mended, so a record broken any other way stays unreadable.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{session_id, temp_data_dir, write_session};
use openbutler_daemon::settings::PolicyTriple;
use openbutler_daemon::tool_runtime::execution::ExecutionHost;
use openbutler_daemon::tool_runtime::pipeline::{ToolCallContext, ToolDefinition};
use openbutler_daemon::tools::sessions::{create_session_read_tool, create_session_search_tool};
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

fn body(id: &str, entries: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "id": "{id}",
  "title": "Repair fixture",
  "createdAt": "2026-11-15T20:00:00.000Z",
  "updatedAt": "2026-11-15T20:00:00.000Z",
  "providerId": "test-provider",
  "modelId": "test-model",
  "hasUserMessage": true,
  "entries": [ {entries} ],
  "conversation": []
}}"#
    )
}

/// The exact shape the legacy writer produced: a UTF-16 slice that stopped
/// between the two halves of an emoji, leaving `\ud83d` on its own.
#[tokio::test]
async fn a_record_with_half_an_emoji_is_searchable_and_readable() {
    let root = temp_data_dir("repair-surrogate");
    let id = session_id(21);
    let entries = r#"{ "kind": "assistant", "text": "the media note ends here \ud83d" }, { "kind": "user", "text": "surrogateprobe" }"#;
    write_session(&root, &id, &body(&id, entries));

    let search = create_session_search_tool();
    let result = run(
        &search,
        &context(&root, json!({ "query": "surrogateprobe" })),
    )
    .await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["total"], 1, "{result}");
    assert_eq!(result["matches"][0]["sessionId"], id);

    let read = create_session_read_tool();
    let page = run(&read, &context(&root, json!({ "session": id }))).await;
    assert_eq!(page["status"], "completed", "{page}");
    let first = &page["entries"][0];
    assert!(
        first["text"].as_str().unwrap().ends_with('\u{fffd}'),
        "the half emoji is replaced, the rest survives: {first}"
    );
}

/// A record whose write stopped mid-buffer carries raw NUL bytes; the rest
/// of the record still counts.
#[tokio::test]
async fn a_record_padded_with_nul_bytes_is_searchable() {
    let root = temp_data_dir("repair-nul");
    let id = session_id(22);
    let entries = format!(
        "{{ \"kind\": \"assistant\", \"text\": \"nulprobe{}tail\" }}",
        "\u{0}\u{0}\u{0}"
    );
    write_session(&root, &id, &body(&id, &entries));

    let search = create_session_search_tool();
    let result = run(&search, &context(&root, json!({ "query": "nulprobe" }))).await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["total"], 1, "{result}");
}
