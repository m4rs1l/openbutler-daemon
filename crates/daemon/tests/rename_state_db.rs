//! The rename adoption pins: `state.db` (the pre-rename name) is moved
//! to `openbutler.db` exactly once, its write-ahead files travel with it,
//! and once the new name exists the legacy file is never touched again.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;

/// Seeds a legacy database the way v0.0.12 left one: the `users` table
/// carrying a row, stamped at the schema this build expects.
fn seed_legacy(dir: &std::path::Path) {
    let connection = rusqlite::Connection::open(dir.join("state.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE users (username TEXT PRIMARY KEY);
             INSERT INTO users (username) VALUES ('owner');
             PRAGMA user_version = 5;",
        )
        .unwrap();
    // A pending write-ahead file must travel with the database: losing it
    // would lose the commit it still carries.
    std::fs::write(dir.join("state.db-wal"), b"pending").unwrap();
}

#[test]
fn the_legacy_database_is_adopted_under_the_new_name() {
    let dir = temp_data_dir("db-rename");
    seed_legacy(&dir);

    let connection = openbutler_daemon::ledger::open_writable(&dir).unwrap();
    let owner: String = connection
        .query_row("SELECT username FROM users LIMIT 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(owner, "owner", "the rows survive the rename");

    assert!(
        dir.join("openbutler.db").is_file(),
        "the database lives under the new name"
    );
    assert!(
        !dir.join("state.db").exists(),
        "the legacy file was moved, not copied"
    );
    assert!(
        dir.join("openbutler.db-wal").is_file(),
        "the write-ahead file travels with it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn once_the_new_name_exists_the_legacy_file_is_never_touched() {
    let dir = temp_data_dir("db-rename-occupied");
    // The new database already exists; a stale `state.db` beside it is a
    // foreign file (a backup, an old copy) and stays exactly as it is.
    seed_legacy(&dir);
    let current = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    current
        .execute_batch("CREATE TABLE users (username TEXT PRIMARY KEY); PRAGMA user_version = 5;")
        .unwrap();
    drop(current);

    let _ = openbutler_daemon::ledger::open_writable(&dir).unwrap();
    assert!(
        dir.join("state.db").is_file(),
        "the legacy file is left alone when the new name already exists"
    );
    let untouched = std::fs::read(dir.join("state.db")).unwrap();
    assert!(!untouched.is_empty(), "still a database file");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_only_open_sees_the_adopted_name() {
    // The query paths open read-only; they must find the renamed file
    // without a writable open having run first.
    let dir = temp_data_dir("db-rename-readonly");
    seed_legacy(&dir);

    let opened = openbutler_daemon::ledger::open_readonly(&dir)
        .unwrap()
        .expect("the adopted file is readable");
    let owner: String = opened
        .query_row("SELECT username FROM users LIMIT 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(owner, "owner");
    let _ = std::fs::remove_dir_all(&dir);
}
