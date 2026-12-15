//! Versioned upgrades applied on open, oldest concern first.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use super::super::LedgerError;
use super::{SCHEMA_VERSION, ensure_column, schema_sql};

/// Applies every migration the file has not seen and stamps the version.
/// The DDL is idempotent, so a file that already carries some tables is
/// completed rather than rejected.
pub(super) fn migrate(connection: &Connection, data_dir: &Path) -> Result<(), LedgerError> {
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
    // v19: an executor enrollment remembers the machine's label and
    // platform (packaging spec section 6), claimed at subscribe time
    // and shown in the origin listing. Existing rows read empty.
    ensure_column(
        connection,
        "executor_origins",
        "label",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        connection,
        "executor_origins",
        "platform",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    // v20: a schedule carries the provider/model pair its firing
    // session runs on — explicit per schedule, never a default.
    // Existing rows stay pair-less until their schedule is next saved
    // with one; their firings then refuse with the naming sentence.
    ensure_column(connection, "openbutler_schedules", "provider_id", "TEXT")?;
    ensure_column(connection, "openbutler_schedules", "model_id", "TEXT")?;
    // v21: the sandbox/approval policy axes. Sessions carry them as
    // denormalized mirrors of the stamp inside `meta_json` (the
    // truth); users carry the account seed axes, each nullable. The
    // legacy `approval_mode` column stays for the read-time
    // fallback. Existing rows read absent on every axis.
    ensure_column(connection, "openbutler_sessions", "sandbox_mode", "TEXT")?;
    ensure_column(connection, "openbutler_sessions", "approval_policy", "TEXT")?;
    ensure_column(
        connection,
        "openbutler_sessions",
        "approvals_reviewer",
        "TEXT",
    )?;
    ensure_column(connection, "users", "sandbox_mode", "TEXT")?;
    ensure_column(connection, "users", "approval_policy", "TEXT")?;
    ensure_column(connection, "users", "approvals_reviewer", "TEXT")?;
    // v22: per-account command-prefix rules for the approval gate
    // (`command_rules`, created by the schema batch above like every
    // table). The empty account id is the host scope a machine
    // session's calls evaluate against; a named account's rows are
    // that account's own.
    connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}
