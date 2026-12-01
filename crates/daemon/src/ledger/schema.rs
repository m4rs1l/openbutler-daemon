//! The one place `state.db`'s shape is stated: every table and index, one
//! schema version, and the only writable open.
//!
//! Before this module the writer created the action tables, `usage` created
//! its own, `prune` and the event retry opened the file themselves, and
//! nothing recorded which shape a database had. Now the DDL lives here, the
//! file carries `PRAGMA user_version`, and `open_writable` is the only way
//! in: it creates the file when absent, sets the durable pragmas, applies
//! every migration the file has not seen, and stamps the version.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use rusqlite::Connection;

use super::{LedgerError, OBSERVED_EVENT_STATES, TOOL_ACTION_STATES, db_path};

/// The shape this build expects. Bump it when a migration is added below;
/// an older file is upgraded on the next open, never by hand.
pub const SCHEMA_VERSION: i64 = 3;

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
    // Set the timeout before any pragma that can contend with another process.
    connection.busy_timeout(std::time::Duration::from_millis(5_000))?;
    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        connection.pragma_update(None, "journal_mode", "WAL")?;
    }
    connection.pragma_update(None, "synchronous", "FULL")?;
    migrate(&connection)?;
    Ok(connection)
}

/// Applies every migration the file has not seen and stamps the version.
/// The DDL is idempotent, so a file that already carries some tables is
/// completed rather than rejected.
fn migrate(connection: &Connection) -> Result<(), LedgerError> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    connection.execute_batch(&schema_sql())?;
    connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

/// The whole schema in one batch. The CHECK lists are generated from the
/// state arrays, so a state added there cannot drift out of the schema.
pub fn schema_sql() -> String {
    let states = TOOL_ACTION_STATES
        .iter()
        .map(|state| format!("'{state}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let event_states = OBSERVED_EVENT_STATES
        .iter()
        .map(|state| format!("'{state}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE TABLE IF NOT EXISTS openbutler_events (
            event_id TEXT PRIMARY KEY,
            source TEXT NOT NULL,
            kind TEXT NOT NULL,
            dedupe_key TEXT NOT NULL UNIQUE,
            workspace_root TEXT,
            occurred_at TEXT NOT NULL,
            received_at TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ({event_states})),
            attempts INTEGER NOT NULL DEFAULT 0,
            payload_json TEXT NOT NULL,
            error TEXT,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS openbutler_events_status_received_idx ON openbutler_events(status, received_at);
        CREATE TABLE IF NOT EXISTS openbutler_notifications (
            notification_id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            level TEXT NOT NULL CHECK (level IN ('info', 'warn', 'error')),
            title TEXT NOT NULL,
            body TEXT NOT NULL DEFAULT '',
            session TEXT,
            source_client TEXT NOT NULL,
            dedupe_key TEXT UNIQUE,
            extra_json TEXT,
            created_at TEXT NOT NULL,
            read_at TEXT
        );
        CREATE INDEX IF NOT EXISTS openbutler_notifications_created_idx
            ON openbutler_notifications(created_at DESC);
        CREATE TABLE IF NOT EXISTS openbutler_actions (
            request_id TEXT PRIMARY KEY,
            workspace_root TEXT NOT NULL,
            session_id TEXT NOT NULL,
            event_id TEXT,
            provider_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            skill TEXT,
            state TEXT NOT NULL CHECK (state IN ({states})),
            effect_json TEXT NOT NULL,
            input_json TEXT NOT NULL,
            input_sha256 TEXT NOT NULL,
            result_json TEXT,
            error TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            completed_at TEXT
        );
        CREATE INDEX IF NOT EXISTS openbutler_actions_session_created_idx
            ON openbutler_actions(session_id, created_at);
        CREATE INDEX IF NOT EXISTS openbutler_actions_state_updated_idx
            ON openbutler_actions(state, updated_at);
        CREATE TABLE IF NOT EXISTS openbutler_action_transitions (
            id INTEGER PRIMARY KEY,
            request_id TEXT NOT NULL,
            state TEXT NOT NULL,
            detail_json TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS openbutler_action_transitions_request_idx
            ON openbutler_action_transitions(request_id, id);
        CREATE TABLE IF NOT EXISTS openbutler_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS device_sessions (
            id TEXT PRIMARY KEY,
            device TEXT NOT NULL,
            salt BLOB NOT NULL,
            hash BLOB NOT NULL,
            created_at_ms INTEGER NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            last_seen_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS device_sessions_expiry_idx
            ON device_sessions(expires_at_ms);
        CREATE TABLE IF NOT EXISTS openbutler_usage (
            id TEXT PRIMARY KEY,
            at_ms INTEGER NOT NULL,
            ended_ms INTEGER,
            duration_ms INTEGER,
            tz_offset_min INTEGER NOT NULL,
            session_id TEXT NOT NULL,
            turn_id TEXT,
            event_id TEXT,
            run_kind TEXT NOT NULL,
            workspace_root TEXT,
            provider_id TEXT NOT NULL,
            model_id TEXT NOT NULL,
            attempt INTEGER NOT NULL DEFAULT 1,
            status TEXT NOT NULL,
            input_tokens INTEGER,
            no_cache_tokens INTEGER,
            cache_read_tokens INTEGER,
            cache_write_tokens INTEGER,
            output_tokens INTEGER,
            text_tokens INTEGER,
            reasoning_tokens INTEGER,
            total_tokens INTEGER,
            usage_source TEXT NOT NULL,
            context_tokens INTEGER,
            price_input REAL,
            price_output REAL,
            price_reasoning REAL,
            price_cache_read REAL,
            price_cache_write REAL,
            price_version TEXT,
            cost_usd REAL,
            cost_source TEXT,
            upstream_provider TEXT,
            generation_id TEXT
        );
        CREATE INDEX IF NOT EXISTS openbutler_usage_at_idx ON openbutler_usage(at_ms);
        CREATE INDEX IF NOT EXISTS openbutler_usage_session_at_idx ON openbutler_usage(session_id, at_ms);
        CREATE INDEX IF NOT EXISTS openbutler_usage_model_at_idx ON openbutler_usage(provider_id, model_id, at_ms);
        CREATE TABLE IF NOT EXISTS index_sources (
            spec TEXT NOT NULL,
            source_id TEXT NOT NULL,
            title TEXT NOT NULL,
            workspace_root TEXT,
            updated_at TEXT NOT NULL,
            mtime_ms INTEGER NOT NULL,
            size_bytes INTEGER NOT NULL,
            indexed_at TEXT NOT NULL,
            PRIMARY KEY (spec, source_id)
        );
        CREATE TABLE IF NOT EXISTS index_chunks (
            spec TEXT NOT NULL,
            source_id TEXT NOT NULL,
            entry INTEGER NOT NULL,
            chunk INTEGER NOT NULL,
            kind TEXT NOT NULL,
            text TEXT NOT NULL,
            text_sha TEXT NOT NULL,
            PRIMARY KEY (spec, source_id, entry, chunk)
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS index_chunks_fts USING fts5(
            text,
            spec UNINDEXED,
            source_id UNINDEXED,
            entry UNINDEXED,
            chunk UNINDEXED,
            tokenize = 'unicode61 remove_diacritics 2'
        );
        CREATE TABLE IF NOT EXISTS index_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);"
    )
}
