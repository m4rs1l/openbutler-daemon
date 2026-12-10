//! The one place `openbutler.db`'s shape is stated: every table and index, one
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

use rusqlite::{Connection, OptionalExtension};

use super::{LedgerError, OBSERVED_EVENT_STATES, TOOL_ACTION_STATES, db_path};
use openbutler_protocol::Capability;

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

/// Applies every migration the file has not seen and stamps the version.
/// The DDL is idempotent, so a file that already carries some tables is
/// completed rather than rejected.
fn migrate(connection: &Connection, data_dir: &Path) -> Result<(), LedgerError> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    connection.execute_batch(&schema_sql())?;
    ensure_column(
        connection,
        "device_sessions",
        "user_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    // Phase 6: the informed root warning's ack lives on the workspace
    // record itself (one ack per root, never a side channel).
    ensure_column(
        connection,
        "workspaces",
        "root_warning_acknowledged_at",
        "INTEGER",
    )?;
    // v13: a workspace record carries the machine its files live on
    // (spec: remote client executor, faz8a task2). The column lands
    // empty on an upgraded file; the backfill stamps this install's
    // machine id, so every existing row is routable the moment it
    // exists — never an empty origin, never another machine's id.
    ensure_column(
        connection,
        "workspaces",
        "origin",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    let daemon_origin = crate::config::machine_id(data_dir);
    connection.execute(
        "UPDATE workspaces SET origin = ?1 WHERE origin = ''",
        [&daemon_origin],
    )?;
    // v14: whether a record may execute on this daemon machine at all.
    // A record stamped by a machine-local connection (or grandfathered
    // here: every pre-v14 row whose origin is this machine, the
    // same-machine era) carries 1; a record a remote connection
    // selected for this daemon gets 0 and never routes Local.
    ensure_column(
        connection,
        "workspaces",
        "local_ok",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    connection.execute(
        "UPDATE workspaces SET local_ok = 1 WHERE origin = ?1",
        [&daemon_origin],
    )?;
    // v15: a per-account approval-mode preference (NULL = inherit the
    // host mode, which is also the ceiling the preference clamps to).
    ensure_column(connection, "users", "approval_mode", "TEXT")?;
    // v17: auto-review denials and their one-shot approval markers are
    // account-scoped. A denial carries the account whose session was
    // denied ('' = the machine's own, ownerless era); a marker is
    // keyed (fingerprint, user_id) so one account's approval can only
    // be consumed by that account's identical retry. The approvals
    // table rebuilds because SQLite cannot alter its primary key; a
    // fresh file already has the new shape and is left alone.
    ensure_column(
        connection,
        "openbutler_denials",
        "user_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    let approval_columns: Vec<String> = {
        let mut statement =
            connection.prepare("SELECT name FROM pragma_table_info('openbutler_approvals')")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.filter_map(Result::ok).collect()
    };
    if !approval_columns.iter().any(|column| column == "user_id") {
        connection.execute_batch(
            "CREATE TABLE openbutler_approvals_v17 (
                fingerprint TEXT NOT NULL,
                user_id TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (fingerprint, user_id)
            );
            INSERT INTO openbutler_approvals_v17 (fingerprint, user_id)
                SELECT fingerprint, '' FROM openbutler_approvals;
            DROP TABLE openbutler_approvals;
            ALTER TABLE openbutler_approvals_v17 RENAME TO openbutler_approvals;",
        )?;
    }
    // v18: notifications are account-scoped. Each row carries its
    // owner's user_id ('' = the machine/daemon rows of the ownerless
    // era) and dedupe is per account — UNIQUE(user_id, dedupe_key) —
    // so one account cannot squat another's dedupe key or read and
    // mark its inbox. Rebuild because SQLite cannot alter the
    // constraint; legacy rows carry over ownerless.
    let notification_columns: Vec<String> = {
        let mut statement =
            connection.prepare("SELECT name FROM pragma_table_info('openbutler_notifications')")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.filter_map(Result::ok).collect()
    };
    if !notification_columns
        .iter()
        .any(|column| column == "user_id")
    {
        connection.execute_batch(
            "CREATE TABLE openbutler_notifications_v18 (
                notification_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                level TEXT NOT NULL CHECK (level IN ('info', 'warn', 'error')),
                title TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '',
                session TEXT,
                source_client TEXT NOT NULL,
                dedupe_key TEXT,
                extra_json TEXT,
                created_at TEXT NOT NULL,
                read_at TEXT,
                user_id TEXT NOT NULL DEFAULT '',
                UNIQUE (user_id, dedupe_key)
            );
            INSERT INTO openbutler_notifications_v18
                (notification_id, kind, level, title, body, session,
                 source_client, dedupe_key, extra_json, created_at, read_at, user_id)
                SELECT notification_id, kind, level, title, body, session,
                 source_client, dedupe_key, extra_json, created_at, read_at, ''
                FROM openbutler_notifications;
            DROP TABLE openbutler_notifications;
            ALTER TABLE openbutler_notifications_v18 RENAME TO openbutler_notifications;
            CREATE INDEX IF NOT EXISTS openbutler_notifications_created_idx
                ON openbutler_notifications(created_at DESC);",
        )?;
    }
    // v12: the approval timeout earned its own state. SQLite cannot
    // ALTER a CHECK constraint, so a table still carrying the old list
    // is rebuilt around the new one - rows and indexes carry over; a
    // fresh file already has the new list and is left alone.
    let definition: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'table' AND name = 'openbutler_actions'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(definition) = definition
        && !definition.contains("\"timeout\"")
    {
        // Rows carry over column by column: a legacy table may predate a
        // nullable column (`skill`), and SQLite rejects a SELECT that
        // names a column the old table never had.
        let existing: Vec<String> = {
            let mut statement =
                connection.prepare("SELECT name FROM pragma_table_info('openbutler_actions')")?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.filter_map(Result::ok).collect()
        };
        const COLUMNS: [&str; 16] = [
            "request_id",
            "workspace_root",
            "session_id",
            "event_id",
            "provider_id",
            "tool_name",
            "skill",
            "state",
            "effect_json",
            "input_json",
            "input_sha256",
            "result_json",
            "error",
            "created_at",
            "updated_at",
            "completed_at",
        ];
        let shared: Vec<&str> = COLUMNS
            .iter()
            .copied()
            .filter(|column| existing.iter().any(|name| name == column))
            .collect();
        let list = shared.join(", ");
        connection.execute_batch(&format!(
            "CREATE TABLE openbutler_actions_v12 (
                request_id TEXT PRIMARY KEY,
                workspace_root TEXT NOT NULL,
                session_id TEXT NOT NULL,
                event_id TEXT,
                provider_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                skill TEXT,
                state TEXT NOT NULL CHECK (state IN
                    ('proposed', 'reviewed', 'review_unavailable', 'approved',
                     'denied', 'timeout', 'started', 'completed', 'failed', 'cancelled')),
                effect_json TEXT NOT NULL,
                input_json TEXT NOT NULL,
                input_sha256 TEXT NOT NULL,
                result_json TEXT,
                error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                completed_at TEXT
            );
            INSERT INTO openbutler_actions_v12 ({list})
                SELECT {list} FROM openbutler_actions;
            DROP TABLE openbutler_actions;
            ALTER TABLE openbutler_actions_v12 RENAME TO openbutler_actions;
            CREATE INDEX openbutler_actions_session_created_idx
                ON openbutler_actions(session_id, created_at);
            CREATE INDEX openbutler_actions_state_updated_idx
                ON openbutler_actions(state, updated_at);",
        ))?;
    }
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
    // Role data as seed rows: admin holds every declared capability key,
    // member the approved set (identity included — every account signs out
    // of its own sessions). Generated from the catalog, so a key added
    // to the protocol cannot leave the admin bundle behind.
    let mut identity_seeds: Vec<String> = Capability::ALL
        .iter()
        .map(|key| format!("('admin', '{}')", key.as_str()))
        .collect();
    identity_seeds.extend(
        [
            Capability::SessionsRead,
            Capability::SessionsWrite,
            Capability::CatalogRead,
            Capability::StatusRead,
            Capability::Notifications,
            // Every account signs out of its own sessions; without the
            // identity key a member could never call `auth.logout`.
            Capability::Identity,
        ]
        .iter()
        .copied()
        .map(|key| format!("('member', '{}')", key.as_str())),
    );
    let identity_seeds = identity_seeds.join(", ");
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
            dedupe_key TEXT,
            extra_json TEXT,
            created_at TEXT NOT NULL,
            read_at TEXT,
            user_id TEXT NOT NULL DEFAULT '',
            UNIQUE (user_id, dedupe_key)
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
            last_seen_at_ms INTEGER NOT NULL,
            user_id TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS device_sessions_expiry_idx
            ON device_sessions(expires_at_ms);
        CREATE TABLE IF NOT EXISTS workspaces (
            id TEXT PRIMARY KEY,
            owner TEXT NOT NULL,
            host TEXT NOT NULL,
            kind TEXT NOT NULL,
            root TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            UNIQUE(owner, root)
        );
        CREATE TABLE IF NOT EXISTS executor_origins (
            origin TEXT PRIMARY KEY,
            account_id TEXT NOT NULL,
            credential_hash TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
        );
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
        CREATE TABLE IF NOT EXISTS index_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            username TEXT NOT NULL UNIQUE,
            password_hash TEXT NOT NULL,
            role TEXT NOT NULL CHECK (role IN ('admin', 'member')),
            enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS role_capabilities (
            role TEXT NOT NULL,
            capability TEXT NOT NULL,
            PRIMARY KEY (role, capability)
        );
        INSERT OR IGNORE INTO role_capabilities (role, capability) VALUES {identity_seeds};
        CREATE TABLE IF NOT EXISTS session_owners (
            session_id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS session_owners_user_idx ON session_owners(user_id);
        CREATE TABLE IF NOT EXISTS openbutler_schedules (
            schedule_id TEXT PRIMARY KEY,
            position INTEGER NOT NULL,
            name TEXT NOT NULL,
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            workspace_root TEXT NOT NULL,
            origin_session_id TEXT NOT NULL,
            instruction TEXT NOT NULL,
            trigger_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS openbutler_denials (
            id INTEGER PRIMARY KEY,
            fingerprint TEXT NOT NULL,
            tool TEXT NOT NULL,
            input_preview TEXT NOT NULL,
            workspace TEXT NOT NULL,
            reason TEXT NOT NULL,
            denied_at_ms INTEGER NOT NULL,
            user_id TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS openbutler_approvals (
            fingerprint TEXT NOT NULL,
            user_id TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (fingerprint, user_id)
        );
        CREATE TABLE IF NOT EXISTS openbutler_catalog (
            provider_id TEXT PRIMARY KEY,
            line TEXT NOT NULL,
            model_count INTEGER NOT NULL,
            tool_capable_count INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS openbutler_sessions (
            session_id TEXT PRIMARY KEY,
            workspace_root TEXT,
            project_json TEXT,
            title TEXT NOT NULL DEFAULT '',
            preview TEXT NOT NULL DEFAULT '',
            provider_id TEXT NOT NULL DEFAULT '',
            model_id TEXT NOT NULL DEFAULT '',
            has_user_message INTEGER NOT NULL DEFAULT 0 CHECK (has_user_message IN (0, 1)),
            created_at_ms INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL DEFAULT 0,
            last_activity_at_ms INTEGER,
            meta_json TEXT NOT NULL,
            conversation_json TEXT NOT NULL DEFAULT '[]',
            conversation_archive_json TEXT
        );
        CREATE INDEX IF NOT EXISTS openbutler_sessions_updated_idx
            ON openbutler_sessions(updated_at_ms DESC);
        CREATE TABLE IF NOT EXISTS openbutler_session_entries (
            session_id TEXT NOT NULL,
            position INTEGER NOT NULL,
            entry_json TEXT NOT NULL,
            PRIMARY KEY (session_id, position)
        ) WITHOUT ROWID;"
    )
}

/// Adds a column to a shipped table that predates it: CREATE IF NOT EXISTS
/// skips an existing table, so a column added to a released schema needs
/// this guarded step. Runs inside migrate() once per version bump; a fresh
/// file already carries the column in its CREATE statement.
fn ensure_column(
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
