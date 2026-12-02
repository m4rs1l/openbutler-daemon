//! c1a — the session write path: `prepareSessionSave` recompute rules, the
//! header field-order contract, and the atomic `saveSession` write.
//!
//! Source: legacy `src/session-store.ts` L1048-L1141 (`prepareSessionSave`,
//! `saveSession`). The listing reads a header cut from the front of the file,
//! so the denormalised display fields must serialise **before** `entries` and
//! the file is pretty-printed with two-space indent and a trailing newline.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use openbutler_daemon::state::{SaveOutcome, parse_record, save_session};

fn temp_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ob-session-save-{tag}-{}-{nanos:x}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A loaded record with **stale** display fields and both conversation
/// arrays — exactly what a load-then-save round trip hands the writer.
fn record_json(entries: &str, conversation: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "id": "ses-111111111",
  "title": "A session",
  "createdAt": "2026-01-01T00:00:00.000Z",
  "updatedAt": "2026-01-02T00:00:00.000Z",
  "providerId": "prov",
  "modelId": "model",
  "hasUserMessage": false,
  "preview": "stale preview",
  "firstUserMessage": "stale first",
  "lastAssistantMessage": "stale last",
  "entries": {entries},
  "conversation": {conversation}
}}"#
    )
}

const WITH_USER: &str = r#"[
  {"kind":"user","text":"hello world","at":1700000000000,"source":"terminal"},
  {"kind":"assistant","text":"assistant reply","at":1700000001000}
]"#;
const ASSISTANT_ONLY: &str = r#"[{"kind":"assistant","text":"only reply","at":1700000001000}]"#;
const CONVERSATION: &str = r#"[
  {"role":"user","content":"hello world"},
  {"role":"assistant","content":"assistant reply"}
]"#;

#[test]
fn saves_recompute_display_fields_and_reach_the_store_directly() {
    let root = temp_root("order");
    let record = parse_record(&record_json(WITH_USER, CONVERSATION)).expect("record parses");

    let SaveOutcome::Written(id) = save_session(&root, &record, false).expect("save succeeds")
    else {
        panic!("a record with a user entry is written");
    };

    // The display fields the picker reads are columns: reachable without
    // touching the transcript — the header-cut contract's row successor.
    let connection = rusqlite::Connection::open(root.join("openbutler.db")).unwrap();
    let (title, preview, has_user): (String, String, i64) = connection
        .query_row(
            "SELECT title, preview, has_user_message
             FROM openbutler_sessions WHERE session_id = ?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(title, "A session");
    assert_eq!(preview, "hello world", "the preview column is rebuilt");
    assert_eq!(has_user, 1, "the flag column is rebuilt");

    // Recompute: stale values must never survive a save.
    let reloaded = openbutler_daemon::state::load_session(&root, &id).expect("loadable back");
    let meta = &reloaded.meta;
    assert_ne!(meta.preview.as_deref(), Some("stale preview"));
    assert_ne!(meta.first_user_message.as_deref(), Some("stale first"));
    assert_ne!(meta.last_assistant_message.as_deref(), Some("stale last"));
    assert_eq!(meta.preview.as_deref(), Some("hello world"));
    assert_eq!(meta.first_user_message.as_deref(), Some("hello world"));
    assert_eq!(
        meta.last_assistant_message.as_deref(),
        Some("assistant reply")
    );
    assert_eq!(meta.has_user_message, Some(true));
    assert_ne!(
        meta.updated_at, "2026-01-02T00:00:00.000Z",
        "updatedAt is refreshed on every save"
    );
    assert_eq!(reloaded.meta.id, record.meta.id);

    let _ = fs::remove_dir_all(&root);
}

/// A saved session lands in `openbutler.db` — rows in `openbutler_sessions`
/// and `openbutler_session_entries` — and no document beside it.
#[test]
fn a_saved_session_lands_as_rows() {
    let root = temp_root("db-save");
    let record = parse_record(&record_json(WITH_USER, CONVERSATION)).expect("record parses");

    let SaveOutcome::Written(written) = save_session(&root, &record, false).unwrap() else {
        panic!("written");
    };
    let _ = written;

    let sessions = root.join("sessions");
    if sessions.is_dir() {
        let document = std::fs::read_dir(&sessions)
            .unwrap()
            .flatten()
            .flat_map(|entry| std::fs::read_dir(entry.path()).ok().into_iter().flatten())
            .filter_map(|inner| inner.ok())
            .filter(|inner| inner.path().extension().is_some_and(|ext| ext == "json"))
            .count();
        assert_eq!(document, 0, "no session document exists anywhere");
    }

    let connection = rusqlite::Connection::open(root.join("openbutler.db")).expect("store open");
    let sessions: i64 = connection
        .query_row("SELECT COUNT(*) FROM openbutler_sessions", [], |row| {
            row.get(0)
        })
        .expect("openbutler_sessions exists");
    assert_eq!(sessions, 1, "the record is a row now");
    let entries: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM openbutler_session_entries WHERE session_id = ?1",
            [record.meta.id.as_str()],
            |row| row.get(0),
        )
        .expect("entry rows exist");
    assert!(
        entries >= 1,
        "the transcript rides as entry rows: {entries}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_session_without_user_entries_is_skipped_unless_allowed() {
    let root = temp_root("empty");
    let record = parse_record(&record_json(ASSISTANT_ONLY, CONVERSATION)).expect("record parses");

    match save_session(&root, &record, false).expect("save runs") {
        SaveOutcome::Skipped => {}
        SaveOutcome::Written(_) => panic!("legacy returns null and writes nothing"),
    }
    let sessions = root.join("sessions");
    let any_file = fs::read_dir(&sessions)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(any_file, 0, "no session file exists after a skip");

    // allowEmpty writes it (the title/metadata-only save path).
    assert!(matches!(
        save_session(&root, &record, true).expect("allowed save"),
        SaveOutcome::Written(_)
    ));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_invalid_session_is_refused_with_the_source_message() {
    let root = temp_root("invalid");
    let json = record_json(WITH_USER, CONVERSATION).replace("ses-111111111", "not-a-uuid");
    let record = parse_record(&json).expect("record parses");

    let error = save_session(&root, &record, false).expect_err("id is invalid");
    assert_eq!(error.to_string(), "Cannot save an invalid session.");
    assert!(
        !root.join("sessions").exists(),
        "a refused save creates nothing"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn writes_are_atomic_reusable_and_private() {
    let root = temp_root("atomic");
    let record = parse_record(&record_json(WITH_USER, CONVERSATION)).expect("record parses");

    let SaveOutcome::Written(id) = save_session(&root, &record, false).unwrap() else {
        panic!("written");
    };

    // No temporary file survives a successful write: rows land in one
    // transaction and nothing is written beside the store.
    let leftovers: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

    // Overwriting the same record works (the debounced save path).
    let SaveOutcome::Written(second) = save_session(&root, &record, false).unwrap() else {
        panic!("written again");
    };
    assert_eq!(id, second, "one id, one row");
    let connection = rusqlite::Connection::open(root.join("openbutler.db")).unwrap();
    let entries: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM openbutler_session_entries WHERE session_id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        entries as usize,
        record.entries.len(),
        "a repeat save lands the same transcript, never a mixture"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(root.join("openbutler.db"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the store is private (0600)");
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_save_preserves_the_conversation_arrays() {
    let root = temp_root("conversation");
    let archive = r#"[{"role":"user","content":"archived"}]"#;
    let json = record_json(WITH_USER, CONVERSATION).replace(
        "\"conversation\": [",
        &format!("\"conversationArchive\": {archive},\n  \"conversation\": ["),
    );
    let record = parse_record(&json).expect("record parses");

    let SaveOutcome::Written(id) = save_session(&root, &record, false).unwrap() else {
        panic!("written");
    };
    let saved = openbutler_daemon::state::load_session(&root, &id).expect("loadable back");
    let original: serde_json::Value = serde_json::from_str(&json).unwrap();

    assert_eq!(
        serde_json::to_value(&saved.conversation).unwrap(),
        original["conversation"],
        "the model-visible history survives the round trip"
    );
    let saved_archive = serde_json::to_value(saved.conversation_archive.unwrap()).unwrap();
    assert_eq!(
        saved_archive, original["conversationArchive"],
        "the compaction archive survives the round trip"
    );

    let _ = fs::remove_dir_all(&root);
}
