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

/// The origin every synthetic record carries: this temp dir's own
/// machine id. These tests never assert on it — the origin pins live
/// in their own tests — they only need a stable, non-empty value.
fn origin(dir: &Path) -> String {
    openbutler_daemon::config::machine_id(dir)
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
            origin(&dir),
            true,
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
            origin(&dir),
            true,
            now(),
        )
        .expect("first");
    let second = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Scratch,
            "/work/a",
            origin(&dir),
            true,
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
            origin(&dir),
            true,
            now(),
        )
        .expect("a");
    let b = store
        .upsert(
            "usr-B",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/shared",
            origin(&dir),
            true,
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
            origin(&dir),
            true,
            now(),
        )
        .expect("older");
    store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/newer",
            origin(&dir),
            true,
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
fn migration_skips_scratch_roots_and_records_chosen_ones() {
    let dir = temp_data_dir("ws-migrate-scratch");
    schema_only(&dir);
    let scratch = openbutler_daemon::config::scratch_base()
        .join("2026-12-08")
        .join(session_id(47))
        .display()
        .to_string();
    let chosen = dir.join("chosen").display().to_string();
    seed_session(&dir, &session_id(47), Some("usr-A"), Some(&scratch));
    seed_session(&dir, &session_id(48), Some("usr-A"), Some(&chosen));
    let store = WorkspaceStore::new(&dir);
    let created = store.migrate_owned_session_roots().expect("migrate");
    assert_eq!(created, 1, "only the chosen root gets a record");
    let records = store.list_for_owner("usr-A").expect("list");
    assert_eq!(
        records.len(),
        1,
        "the scratch root is not a workspace: {records:?}"
    );
    assert_eq!(records[0].root, chosen, "a directory the user picked");
    assert_eq!(records[0].kind, WorkspaceKind::Selected);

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
            origin(&dir),
            true,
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

// --- the origin machine ------------------------------------------------------

#[test]
fn upsert_carries_the_origin_and_never_retargets_it() {
    let dir = temp_data_dir("ws-origin");
    let store = WorkspaceStore::new(&dir);
    let first = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/a",
            "/home/u/machine-a",
            false,
            now(),
        )
        .expect("first");
    assert_eq!(
        first.origin, "/home/u/machine-a",
        "the declared origin rides the record"
    );

    // Same pair, a different origin input: the stored origin wins - the
    // selection-lock rule made observable (a record never retargets).
    let again = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/a",
            "/home/u/machine-b",
            false,
            now() + 1,
        )
        .expect("again");
    assert_eq!(
        again.origin, "/home/u/machine-a",
        "a stored origin is never rewritten"
    );

    // A second root leaves the first record's origin alone.
    let second = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/b",
            "/home/u/machine-b",
            false,
            now() + 2,
        )
        .expect("second");
    assert_eq!(
        second.origin, "/home/u/machine-b",
        "a fresh selection stamps its own origin"
    );
    let loaded = store.get(&first.id).expect("get").expect("row");
    assert_eq!(
        loaded.origin, "/home/u/machine-a",
        "the first record kept its origin across the second selection"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn upsert_restamps_locality_but_never_the_origin() {
    let dir = temp_data_dir("ws-restamp");
    let store = WorkspaceStore::new(&dir);
    let first = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/a",
            "/home/u/machine-a",
            true,
            now(),
        )
        .expect("first");
    assert!(first.local_ok, "stamped machine-local at selection");

    // A later attach that resolves foreign: locality flips, identity
    // facts (origin, kind, host, id) do not - the grandfather reset
    // path depends on exactly this one-column update.
    let resealed = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/a",
            "/home/u/machine-b",
            false,
            now() + 1,
        )
        .expect("again");
    assert_eq!(resealed.id, first.id, "same pair, same record");
    assert!(!resealed.local_ok, "locality follows the latest selection");
    assert_eq!(
        resealed.origin, "/home/u/machine-a",
        "the origin is still never rewritten"
    );
    assert_eq!(resealed.kind, WorkspaceKind::Selected);

    // And back: a machine-local attach re-stamps its way in.
    let restored = store
        .upsert(
            "usr-A",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "/work/a",
            "/home/u/machine-a",
            true,
            now() + 2,
        )
        .expect("again");
    assert!(restored.local_ok, "a local attach re-stamps locality");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migration_backfills_the_origin_with_the_install_machine_id() {
    let dir = temp_data_dir("ws-origin-migrate");
    // The old shape: no `origin` column, one row, version left at zero -
    // exactly the file an install carried before this schema.
    {
        let connection = rusqlite::Connection::open(dir.join("openbutler.db")).expect("create");
        connection
            .execute_batch(
                "CREATE TABLE workspaces (
                    id TEXT PRIMARY KEY,
                    owner TEXT NOT NULL,
                    host TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    root TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    UNIQUE(owner, root)
                );
                INSERT INTO workspaces (id, owner, host, kind, root, created_at_ms)
                VALUES ('wsk-000000001', 'usr-A', 'client', 'selected', '/legacy', 1700000000000);",
            )
            .expect("old shape");
    }
    let _ = openbutler_daemon::ledger::open_writable(&dir).expect("migrate runs");
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).expect("reopen");
    let origin: String = connection
        .query_row("SELECT origin FROM workspaces", [], |row| row.get(0))
        .expect("the origin column exists after the migration");
    assert_eq!(
        origin,
        openbutler_daemon::config::machine_id(&dir),
        "an upgraded row is routable the moment it lands: backfilled with this install's id"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn machine_id_is_stable_and_a_corrupt_file_is_preserved_as_backup() {
    let dir = temp_data_dir("machine-id");
    let first = openbutler_daemon::config::machine_id(&dir);
    assert_eq!(first.len(), 32, "32 hex characters: {first}");
    assert!(
        first.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "hex only: {first}"
    );
    assert_eq!(
        openbutler_daemon::config::machine_id(&dir),
        first,
        "stable for the life of the install"
    );
    let text = std::fs::read_to_string(dir.join("machine.json")).expect("file");
    assert!(text.contains(&first), "the file carries the id: {text}");

    // A corrupt file earns a fresh id, but the old bytes survive as
    // `.bak` - never a silent rewrite of the install's identity.
    std::fs::write(dir.join("machine.json"), "not json at all").expect("corrupt");
    let regenerated = openbutler_daemon::config::machine_id(&dir);
    assert_ne!(regenerated, first, "a corrupt file regenerates");
    let backup = std::fs::read_to_string(dir.join("machine.json.bak")).expect(".bak");
    assert_eq!(backup, "not json at all", "the old file survives as .bak");
    assert_eq!(
        openbutler_daemon::config::machine_id(&dir),
        regenerated,
        "the fresh id is now stable"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
