//! The workspace store: per-account records an attachment binds to.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{session_id, temp_data_dir};
use openbutler_daemon::WorkspaceStore;
use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};
use rusqlite::params;

fn now() -> u64 {
    1_700_000_000_000
}

/// The schema without the workspace migration: the guard lives in
/// `openbutler_state` and is stamped by the store, so opening through the
/// ledger first lets a test seed rows and then reconstruct the
/// pre-migration state the production path starts from.
fn schema_only(dir: &Path) {
    let _ = openbutler_daemon::ledger::open_writable(dir).expect("schema");
}

/// A session row with its optional ownership stamp, exactly the pair the
/// migration joins.
fn seed_session(dir: &Path, session: &str, owner: Option<&str>, root: Option<&str>) {
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).expect("open");
    connection
        .execute(
            "INSERT INTO openbutler_sessions (session_id, workspace_root, meta_json)
             VALUES (?1, ?2, '{}')",
            params![session, root],
        )
        .expect("session row");
    if let Some(owner) = owner {
        connection
            .execute(
                "INSERT INTO session_owners (session_id, user_id, created_at_ms)
                 VALUES (?1, ?2, 0)",
                params![session, owner],
            )
            .expect("owner row");
    }
}

#[test]
fn upsert_then_get_roundtrips_the_record() {
    let dir = temp_data_dir("ws-roundtrip");
    let store = WorkspaceStore::new(&dir);
    let record = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/a",
            now(),
        )
        .expect("upsert");
    assert!(
        record.id.starts_with("wsk-"),
        "the registry mints workspace ids: {}",
        record.id
    );
    let loaded = store.get(&record.id).expect("get").expect("row");
    assert_eq!(loaded, record);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn upsert_is_idempotent_for_the_same_owner_and_root() {
    let dir = temp_data_dir("ws-idempotent");
    let store = WorkspaceStore::new(&dir);
    let first = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/a",
            now(),
        )
        .expect("first");
    let second = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Scratch,
            "/work/a",
            now() + 1,
        )
        .expect("second");
    assert_eq!(first, second, "same owner and root, same record");
    assert_eq!(
        store.list_for_owner("usr-A").expect("list").len(),
        1,
        "one row for one (owner, root)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_same_root_for_two_accounts_stays_two_records() {
    let dir = temp_data_dir("ws-two-owners");
    let store = WorkspaceStore::new(&dir);
    let a = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/shared",
            now(),
        )
        .expect("a");
    let b = store
        .upsert(
            "usr-B",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/shared",
            now(),
        )
        .expect("b");
    assert_ne!(a.id, b.id, "one root, two owners, two records");
    let list_a = store.list_for_owner("usr-A").expect("list a");
    let list_b = store.list_for_owner("usr-B").expect("list b");
    assert_eq!(list_a, vec![a], "owner A sees only its record");
    assert_eq!(list_b, vec![b], "owner B sees only its record");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_for_owner_orders_newest_first() {
    let dir = temp_data_dir("ws-order");
    let store = WorkspaceStore::new(&dir);
    store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/older",
            now(),
        )
        .expect("older");
    store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/newer",
            now() + 1_000,
        )
        .expect("newer");
    let list = store.list_for_owner("usr-A").expect("list");
    let roots: Vec<&str> = list.iter().map(|record| record.root.as_str()).collect();
    assert_eq!(roots, vec!["/newer", "/older"], "newest first");

    let _ = std::fs::remove_dir_all(&dir);
}

// --- the one-shot migration -------------------------------------------------

#[test]
fn migration_creates_one_record_per_owned_root() {
    let dir = temp_data_dir("ws-migrate-owned");
    schema_only(&dir);
    let root = dir.join("projects").display().to_string();
    seed_session(&dir, &session_id(41), Some("usr-A"), Some(&root));
    seed_session(&dir, &session_id(42), Some("usr-A"), Some(&root));
    seed_session(&dir, &session_id(43), Some("usr-B"), Some(&root));
    let store = WorkspaceStore::new(&dir);
    let created = store.migrate_owned_session_roots().expect("migrate");
    assert_eq!(created, 2, "one record per distinct (owner, root) pair");
    let a = store.list_for_owner("usr-A").expect("list a");
    let b = store.list_for_owner("usr-B").expect("list b");
    assert_eq!(a.len(), 1, "two sessions, one root, one record for A");
    assert_eq!(b.len(), 1, "the same root is B's own record");
    assert_eq!(a[0].root, root);
    assert_eq!(a[0].kind, WorkspaceKind::Selected, "a chosen directory");
    assert_eq!(
        a[0].host,
        ExecutionHost::Client,
        "existing sessions ran on the local backend"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migration_is_idempotent() {
    let dir = temp_data_dir("ws-migrate-twice");
    schema_only(&dir);
    let root = dir.join("once").display().to_string();
    seed_session(&dir, &session_id(44), Some("usr-A"), Some(&root));
    let store = WorkspaceStore::new(&dir);
    let first = store.migrate_owned_session_roots().expect("first run");
    assert_eq!(first, 1, "the seeded pair lands");
    let before = store.list_for_owner("usr-A").expect("before");
    let second = store.migrate_owned_session_roots().expect("retry");
    assert_eq!(second, 0, "the guard makes the second run insert nothing");
    let after = store.list_for_owner("usr-A").expect("after");
    assert_eq!(before, after, "no ids changed across the retry");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unowned_sessions_are_skipped() {
    let dir = temp_data_dir("ws-migrate-unowned");
    schema_only(&dir);
    let root = dir.join("shared").display().to_string();
    seed_session(&dir, &session_id(45), None, Some(&root));
    seed_session(&dir, &session_id(46), Some("usr-A"), None);
    let store = WorkspaceStore::new(&dir);
    let created = store.migrate_owned_session_roots().expect("migrate");
    assert_eq!(created, 0, "no owner or no root means no record");
    assert!(
        store.list_for_owner("usr-A").expect("list").is_empty(),
        "the rootless session leaves nothing behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migration_labels_a_scratch_root_as_scratch() {
    let dir = temp_data_dir("ws-migrate-scratch");
    schema_only(&dir);
    let scratch = openbutler_daemon::config::session_scratch_root(&session_id(47))
        .display()
        .to_string();
    let chosen = dir.join("chosen").display().to_string();
    seed_session(&dir, &session_id(47), Some("usr-A"), Some(&scratch));
    seed_session(&dir, &session_id(48), Some("usr-A"), Some(&chosen));
    let store = WorkspaceStore::new(&dir);
    let created = store.migrate_owned_session_roots().expect("migrate");
    assert_eq!(created, 2, "both owned roots get a record");
    let records = store.list_for_owner("usr-A").expect("list");
    let kind_of = |root: &str| {
        records
            .iter()
            .find(|record| record.root == root)
            .map(|record| record.kind)
    };
    assert_eq!(
        kind_of(&scratch),
        Some(WorkspaceKind::Scratch),
        "the fallback was never chosen"
    );
    assert_eq!(
        kind_of(&chosen),
        Some(WorkspaceKind::Selected),
        "a directory the user picked"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- the read path ----------------------------------------------------------

#[test]
fn get_on_a_fresh_directory_answers_none_without_creating_the_database() {
    let dir = temp_data_dir("ws-fresh-read");
    let store = WorkspaceStore::new(&dir);
    let found = store.get("wsk-000000000").expect("get");
    assert!(found.is_none(), "nothing to find");
    assert!(
        !dir.join("openbutler.db").exists(),
        "a read must not conjure a database the directory never had"
    );
    let list = store.list_for_owner("usr-A").expect("list");
    assert!(list.is_empty());
    assert!(
        !dir.join("openbutler.db").exists(),
        "listing stays read-only on a fresh directory too"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_first_read_backfills_an_unguarded_database() {
    let dir = temp_data_dir("ws-read-backfill");
    schema_only(&dir);
    let root = dir.join("proj").display().to_string();
    seed_session(&dir, &session_id(49), Some("usr-A"), Some(&root));
    let store = WorkspaceStore::new(&dir);
    // No explicit migration call: the read itself must land the backfill,
    // so an upgraded host shows its workspaces on the first list.
    let list = store.list_for_owner("usr-A").expect("list");
    assert_eq!(list.len(), 1, "the read ran the one-shot backfill");
    assert_eq!(list[0].root, root);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_timestamp_outside_the_range_reports_the_database_path() {
    let dir = temp_data_dir("ws-bad-time");
    let store = WorkspaceStore::new(&dir);
    let error = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/x",
            u64::MAX,
        )
        .expect_err("a timestamp beyond i64 must fail");
    match error {
        openbutler_daemon::auth::AuthError::SessionStoreDatabase { path, message } => {
            assert!(
                path.ends_with("openbutler.db"),
                "the real database path, not a table name: {path}"
            );
            assert!(message.contains("timestamp"), "{message}");
        }
        other => panic!("a store database error was expected: {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
