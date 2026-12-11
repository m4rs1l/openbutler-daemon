//! The one place `openbutler.db`'s shape is stated: every table and index, one
//! schema version, and the only writable open.
//!
//! Before this module the writer created the action tables, `usage` created
//! its own, `prune` and the event retry opened the file themselves, and
//! nothing recorded which shape a database had. Now the DDL lives here, the
//! file carries `PRAGMA user_version`, and `open_writable` is the only way
//! in: it creates the file when absent, sets the durable pragmas, applies
//! every migration the file has not seen, and stamps the version.

mod migrations;
mod sql;

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use rusqlite::Connection;

use super::{LedgerError, db_path};
use migrations::migrate;

/// The shape this build expects. Bump it when a migration is added below;
/// an older file is upgraded on the next open, never by hand.
pub const SCHEMA_VERSION: i64 = 18;

static OPEN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Opens the database for writing: creates it when absent, sets the durable
/// pragmas, and applies the migrations. This is the only writable open in
/// the daemon.
pub fn open_writable(data_dir: &Path) -> Result<Connection, LedgerError> {
    let _guard = OPEN_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let connection = Connection::open(db_path(data_dir))?;
    // The store now carries the transcripts the session files used to
    // carry: they keep their file's contract — private to the owner on
    // unix (applied on every open so a pre-existing store corrects too).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(db_path(data_dir), std::fs::Permissions::from_mode(0o600));
    }
    // Set the timeout before any pragma that can contend with another process.
    connection.busy_timeout(std::time::Duration::from_millis(5_000))?;
    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        connection.pragma_update(None, "journal_mode", "WAL")?;
    }
    connection.pragma_update(None, "synchronous", "FULL")?;
    migrate(&connection, data_dir)?;
    Ok(connection)
}

/// Adds a column to a shipped table that predates it: CREATE IF NOT EXISTS
/// skips an existing table, so a column added to a released schema needs
/// this guarded step. Runs inside migrate() once per version bump; a fresh
/// file already carries the column in its CREATE statement.
pub(super) fn ensure_column(
    connection: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<(), LedgerError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let present = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .any(|name| name == column);
    if !present {
        connection.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
    Ok(())
}

pub use sql::schema_sql;
