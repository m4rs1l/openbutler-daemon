//! The workspace store: per-account records an attachment binds to.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::WorkspaceStore;
use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};

fn now() -> u64 {
    1_700_000_000_000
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
