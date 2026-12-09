//! The one schema authority: a database is created with every table, an
//! older one is upgraded and stamped, and a second open changes nothing.
//!
//! Fail-before: before the schema module, the writer's DDL lived in
//! `writer.rs`, the usage DDL in `usage.rs`, prune and the event retry
//! opened the file themselves, and no version was recorded — so an
//! unstamped file could not be told apart from a current one.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use openbutler_daemon::ledger::{self, SCHEMA_VERSION};

mod common;

use common::temp_data_dir;

fn user_version(connection: &rusqlite::Connection) -> i64 {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

fn table_exists(connection: &rusqlite::Connection, name: &str) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |row| row.get::<_, i64>(0),
        )
        .is_ok()
}

fn all_tables(connection: &rusqlite::Connection) -> Vec<String> {
    let mut statement = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .filter_map(Result::ok)
        .collect()
}

#[test]
fn a_missing_database_is_created_with_every_table() {
    let root = temp_data_dir("schema-new");
    assert!(!root.join("openbutler.db").exists());
    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    let tables = all_tables(&connection);
    for expected in [
        "openbutler_events",
        "openbutler_actions",
        "openbutler_action_transitions",
        "openbutler_state",
        "device_sessions",
        "openbutler_usage",
        "workspaces",
    ] {
        assert!(
            tables.iter().any(|name| name == expected),
            "{expected} must exist, got {tables:?}"
        );
    }
}

#[test]
fn an_unstamped_database_is_upgraded_and_keeps_its_rows() {
    let root = temp_data_dir("schema-upgrade");
    let path = root.join("openbutler.db");
    {
        // An old file: one table, one row, no version stamp.
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE openbutler_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO openbutler_state (key, value) VALUES ('kept', 'yes');",
            )
            .unwrap();
        assert_eq!(user_version(&connection), 0);
    }
    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    assert!(table_exists(&connection, "openbutler_usage"));
    assert!(table_exists(&connection, "openbutler_actions"));
    let kept: String = connection
        .query_row(
            "SELECT value FROM openbutler_state WHERE key = 'kept'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, "yes");
}

#[test]
fn a_second_open_is_a_no_op() {
    let root = temp_data_dir("schema-second");
    {
        let connection = ledger::open_writable(&root).unwrap();
        connection
            .execute(
                "INSERT INTO openbutler_state (key, value) VALUES ('run', '1')",
                [],
            )
            .unwrap();
    }
    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM openbutler_state", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn retry_event_never_creates_a_database() {
    let root = temp_data_dir("schema-retry");
    let result = ledger::retry_event(&root, "evt-AAAAAAAAA").unwrap();
    assert!(!result);
    assert!(
        !Path::new(&root).join("openbutler.db").exists(),
        "a retry on a directory with no ledger must not create one"
    );
}

#[test]
fn prune_on_a_missing_database_creates_nothing() {
    let root = temp_data_dir("schema-prune");
    let request = openbutler_protocol::DaemonRequest::new("1", "ledger.prune")
        .with("kind", "events")
        .with("olderThan", "30d")
        .with("apply", true);
    let _ = ledger::prune(&root, &request);
    assert!(
        !Path::new(&root).join("openbutler.db").exists(),
        "prune must not create a ledger just to find nothing"
    );
}

#[test]
fn a_database_stamped_at_the_previous_version_gains_the_notifications_table() {
    // The upgrade shape the release caught in production (2026-12-01):
    // an existing file stamped at the schema version of the previous release,
    // without the notifications table. migrate() short-circuits on the stamp,
    // so a new table only lands when the version moves with it.
    let root = temp_data_dir("schema-notifications-upgrade");
    let path = root.join("openbutler.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE openbutler_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        assert_eq!(user_version(&connection), 3);
        assert!(!table_exists(&connection, "openbutler_notifications"));
    }

    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    assert!(
        table_exists(&connection, "openbutler_notifications"),
        "a file stamped at the previous version must gain the new table"
    );
}

#[test]
fn a_database_stamped_at_version_four_gains_the_identity_tables() {
    // The multi-account slice's upgrade shape: a file stamped at the previous
    // release's version, with that release's tables, must gain users,
    // role_capabilities (seeded) and session_owners when SCHEMA_VERSION moves —
    // and the shipped device_sessions table gains its user_id column.
    let root = temp_data_dir("schema-identity-upgrade");
    let path = root.join("openbutler.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE openbutler_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE device_sessions (
                   id TEXT PRIMARY KEY,
                   device TEXT NOT NULL,
                   salt BLOB NOT NULL,
                   hash BLOB NOT NULL,
                   created_at_ms INTEGER NOT NULL,
                   expires_at_ms INTEGER NOT NULL,
                   last_seen_at_ms INTEGER NOT NULL
                 );
                 PRAGMA user_version = 4;",
            )
            .unwrap();
        assert_eq!(user_version(&connection), 4);
        assert!(!table_exists(&connection, "users"));
        assert!(!has_column(&connection, "device_sessions", "user_id"));
    }

    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    assert!(table_exists(&connection, "users"));
    assert!(table_exists(&connection, "role_capabilities"));
    assert!(table_exists(&connection, "session_owners"));
    assert!(
        has_column(&connection, "device_sessions", "user_id"),
        "the shipped device_sessions table gains its user_id column"
    );
    let admin: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM role_capabilities WHERE role = 'admin'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let member: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM role_capabilities WHERE role = 'member'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        admin as usize,
        openbutler_protocol::Capability::ALL.len(),
        "the admin bundle seeds every capability key"
    );
    assert_eq!(
        member, 6,
        "the member bundle seeds the safe five plus identity for sign-out"
    );
}

fn has_column(connection: &rusqlite::Connection, table: &str, column: &str) -> bool {
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    let names: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    names.iter().any(|name| name == column)
}

#[test]
fn a_database_stamped_at_the_previous_version_gains_the_workspaces_table() {
    // The execution-seam review's catch (2026-12-06): an existing file
    // stamped at the version the previous release shipped, without the
    // workspaces table. migrate() short-circuits on the stamp, so the
    // table only lands when the version moves with it — otherwise the
    // first attach fails with "no such table" on every upgraded host.
    let root = temp_data_dir("schema-workspaces-upgrade");
    let path = root.join("openbutler.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE openbutler_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 PRAGMA user_version = 9;",
            )
            .unwrap();
        assert_eq!(user_version(&connection), 9);
        assert!(!table_exists(&connection, "workspaces"));
    }

    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    assert!(
        table_exists(&connection, "workspaces"),
        "an upgraded file must gain the workspaces table"
    );
}
