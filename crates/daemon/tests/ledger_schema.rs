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
        "command_rules",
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

#[test]
fn a_v16_database_gains_account_scoped_review_rows() {
    // v17: denials gain user_id; approvals rebuild from
    // PRIMARY KEY(fingerprint) to (fingerprint, user_id) with legacy
    // markers preserved under the empty (machine) account.
    let root = temp_data_dir("schema-review-scope-upgrade");
    let path = root.join("openbutler.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE openbutler_denials (
                    id INTEGER PRIMARY KEY,
                    fingerprint TEXT NOT NULL,
                    tool TEXT NOT NULL,
                    input_preview TEXT NOT NULL,
                    workspace TEXT NOT NULL,
                    reason TEXT NOT NULL,
                    denied_at_ms INTEGER NOT NULL
                );
                CREATE TABLE openbutler_approvals (fingerprint TEXT PRIMARY KEY);
                INSERT INTO openbutler_denials
                    (fingerprint, tool, input_preview, workspace, reason, denied_at_ms)
                VALUES ('fp1', 'shell', 'echo x', '/w', 'no', 1000);
                INSERT INTO openbutler_approvals (fingerprint) VALUES ('fp1');
                PRAGMA user_version = 16;",
            )
            .unwrap();
        assert!(!has_column(&connection, "openbutler_denials", "user_id"));
    }

    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    assert!(
        has_column(&connection, "openbutler_denials", "user_id"),
        "denials gain the owner column"
    );
    assert!(
        has_column(&connection, "openbutler_approvals", "user_id"),
        "approvals gain the owner column"
    );
    let denial_user: String = connection
        .query_row("SELECT user_id FROM openbutler_denials", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(denial_user, "", "a legacy denial is ownerless");
    let marker_user: String = connection
        .query_row("SELECT user_id FROM openbutler_approvals", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        marker_user, "",
        "a legacy marker stays consumable by the machine account"
    );
    // The rebuilt key admits the same fingerprint under two accounts.
    connection
        .execute(
            "INSERT INTO openbutler_approvals (fingerprint, user_id) VALUES ('fp1', 'usr-A')",
            [],
        )
        .unwrap();
}

#[test]
fn a_v17_database_gains_account_scoped_notifications() {
    // v18: notifications gain user_id and per-account dedupe; legacy
    // rows carry over ownerless (the machine inbox).
    let root = temp_data_dir("schema-notifications-upgrade");
    let path = root.join("openbutler.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE openbutler_notifications (
                    notification_id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    level TEXT NOT NULL,
                    title TEXT NOT NULL,
                    body TEXT NOT NULL DEFAULT '',
                    session TEXT,
                    source_client TEXT NOT NULL,
                    dedupe_key TEXT UNIQUE,
                    extra_json TEXT,
                    created_at TEXT NOT NULL,
                    read_at TEXT
                );
                INSERT INTO openbutler_notifications
                    (notification_id, kind, level, title, body, session,
                     source_client, dedupe_key, extra_json, created_at, read_at)
                VALUES ('notif-1', 'schedule.done', 'info', 'Old', '', NULL,
                        'daemon', 'key-1', NULL, '2026-01-01T00:00:00.000Z', NULL);
                PRAGMA user_version = 17;",
            )
            .unwrap();
        assert!(!has_column(
            &connection,
            "openbutler_notifications",
            "user_id"
        ));
    }

    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    assert!(
        has_column(&connection, "openbutler_notifications", "user_id"),
        "notifications gain the owner column"
    );
    let owner: String = connection
        .query_row("SELECT user_id FROM openbutler_notifications", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(owner, "", "a legacy row is ownerless");
    // The same dedupe key now admits one row per account.
    connection
        .execute(
            "INSERT INTO openbutler_notifications
                (notification_id, kind, level, title, body, source_client,
                 dedupe_key, created_at, user_id)
             VALUES ('notif-2', 'schedule.done', 'info', 'New', '', 'daemon',
                     'key-1', '2026-01-02T00:00:00.000Z', 'usr-A')",
            [],
        )
        .unwrap();
}

#[test]
fn a_v20_database_gains_the_policy_axis_columns() {
    // v21: sessions and users gain the sandbox/approval axis columns
    // (nullable mirrors / account seed); a legacy `approval_mode`
    // preference still resolves through the seed fallback.
    use openbutler_daemon::settings::{PolicySeed, PolicyTriple};

    let root = temp_data_dir("schema-policy-upgrade");
    let path = root.join("openbutler.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE users (
                    id TEXT PRIMARY KEY,
                    username TEXT NOT NULL UNIQUE,
                    password_hash TEXT NOT NULL,
                    role TEXT NOT NULL CHECK (role IN ('admin', 'member')),
                    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    approval_mode TEXT
                );
                INSERT INTO users (id, username, password_hash, role, enabled,
                                   created_at, updated_at, approval_mode)
                VALUES ('usr-legacy', 'legacy', 'hash', 'member', 1,
                        '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z',
                        'full-access');
                CREATE TABLE openbutler_sessions (
                    session_id TEXT PRIMARY KEY,
                    meta_json TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO openbutler_sessions (session_id, meta_json)
                VALUES ('ses-legacy', '{}');
                PRAGMA user_version = 20;",
            )
            .unwrap();
        assert!(!has_column(&connection, "users", "sandbox_mode"));
        assert!(!has_column(
            &connection,
            "openbutler_sessions",
            "approval_policy"
        ));
    }

    let connection = ledger::open_writable(&root).unwrap();
    assert_eq!(user_version(&connection), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 22);
    for (table, column) in [
        ("users", "sandbox_mode"),
        ("users", "approval_policy"),
        ("users", "approvals_reviewer"),
        ("openbutler_sessions", "sandbox_mode"),
        ("openbutler_sessions", "approval_policy"),
        ("openbutler_sessions", "approvals_reviewer"),
    ] {
        assert!(has_column(&connection, table, column), "{table}.{column}");
    }
    drop(connection);

    // The legacy preference row maps through the read-time fallback.
    let seed = openbutler_daemon::auth::UserStore::new(&root)
        .policy_seed("usr-legacy")
        .unwrap();
    assert_eq!(
        seed,
        PolicySeed {
            sandbox_mode: Some(PolicyTriple::FULL_ACCESS.sandbox_mode),
            approval_policy: Some(PolicyTriple::FULL_ACCESS.approval_policy),
            approvals_reviewer: Some(PolicyTriple::FULL_ACCESS.approvals_reviewer),
        }
    );
}
