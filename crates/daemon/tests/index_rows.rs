//! The index must survive the rows era: a session that exists only as
//! rows is searchable, a migrated legacy document keeps its chunks, and
//! retiring a file after indexing never purges what was indexed.
//!
//! The file-era fixtures in `session_search` all index while the
//! document still exists, so those tests cannot see the rows-only
//! production shape; this file builds exactly that shape — record in
//! the store, no live document — and asks search for it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{session_id, temp_data_dir, write_session};
use openbutler_daemon::index::{self as indexing, SearchRequest};
use openbutler_daemon::state;

/// A record body whose single user entry carries `text`.
fn body(id: &str, text: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "id": "{id}",
  "title": "Rows era",
  "createdAt": "2026-11-15T20:00:00.000Z",
  "updatedAt": "2026-11-15T20:05:00.000Z",
  "providerId": "test-provider",
  "modelId": "test-model",
  "hasUserMessage": true,
  "entries": [ {{ "kind": "user", "text": "{text}", "source": "terminal" }} ],
  "conversation": []
}}"#
    )
}

fn request(query: &str) -> SearchRequest {
    SearchRequest {
        query: query.to_owned(),
        limit: 10,
        offset: 0,
        include_outputs: true,
    }
}

/// A session created through the rows-only save path — no document, no
/// directory — must be found by search.
#[test]
fn a_rows_only_session_is_searchable() {
    let root = temp_data_dir("index-rows-only");
    let id = session_id(31);
    let record =
        state::parse_record(&body(&id, "zebracrossing patch")).expect("fixture record parses");
    state::save_session(&root, &record, true).expect("the rows land");
    assert!(
        !root.join("sessions").join(&id).exists(),
        "the save path creates no session directory"
    );

    let result = indexing::search(
        &root,
        &request("zebracrossing"),
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("search runs");
    assert!(
        result.total >= 1,
        "a rows-only session must be indexed: {result:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The one-shot import retires the document; the session it landed as
/// rows must stay searchable.
#[test]
fn a_migrated_legacy_document_stays_searchable() {
    let root = temp_data_dir("index-migrated");
    let id = session_id(32);
    write_session(&root, &id, &body(&id, "migratorytext lands"));
    state::load_session(&root, &id).expect("the import runs");
    assert!(
        !root
            .join("sessions")
            .join(&id)
            .join(format!("{id}.json"))
            .exists(),
        "the document retired with its bytes"
    );

    let result = indexing::search(
        &root,
        &request("migratorytext"),
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("search runs");
    assert!(
        result.total >= 1,
        "retirement must not lose the session: {result:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Indexing from the document, then retiring it, must keep the hit:
/// the stale rule reads the store, not the directory.
#[test]
fn retiring_a_file_after_indexing_keeps_the_hit() {
    let root = temp_data_dir("index-retire");
    let id = session_id(33);
    write_session(&root, &id, &body(&id, "unretired content"));

    let before = indexing::search(
        &root,
        &request("unretired"),
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("search runs");
    assert!(before.total >= 1, "the document indexes first: {before:?}");

    state::load_session(&root, &id).expect("the import runs");
    let after = indexing::search(
        &root,
        &request("unretired"),
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("search runs");
    assert!(
        after.total >= 1,
        "retirement after indexing must not purge the chunk: {after:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A session rooted in the state set is indexed but never returned:
/// the search results drop it before the page is built.
#[test]
fn state_rooted_sessions_never_appear_in_search() {
    let root = temp_data_dir("index-state");
    let id = session_id(33);
    let needle = "quarantineneedle";
    let forward = root.display().to_string().replace('\\', "/");
    let json = body(&id, needle).replace(
        "\"hasUserMessage\": true",
        &format!("\"workspaceRoot\": \"{forward}\", \"hasUserMessage\": true"),
    );
    let record = state::parse_record(&json).expect("fixture record parses");
    state::save_session(&root, &record, true).expect("the rows land");

    let result = indexing::search(
        &root,
        &request(needle),
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("search runs");
    assert_eq!(
        result.total, 0,
        "a state-rooted session never reaches the results: {result:?}"
    );

    // The same text in a normal session still comes back.
    let other = session_id(34);
    let plain = state::parse_record(&body(&other, needle)).expect("fixture record parses");
    state::save_session(&root, &plain, true).expect("the rows land");
    let result = indexing::search(
        &root,
        &request(needle),
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("search runs");
    assert!(
        result.total >= 1,
        "a normal session with the same text is still found: {result:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
