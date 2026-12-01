//! The notification service: one human-facing inbox, produced and read
//! through the daemon.
//!
//! The three planes stay apart on purpose (design decision, 2026-12-01):
//! the operational log is for diagnostics, the audit chain is security
//! evidence, and a notification is one thing only — a person should know
//! or act on something. Producers are daemon subsystems today and any
//! signed-in client through `notifications.emit` tomorrow; the inbox
//! itself lives here with identity, redaction and the read state, and a
//! client renders what this service returns without computing anything.
//!
//! Writes go through the ledger's single writable connection (schema and
//! WAL discipline included); reads open read-only and never create the
//! database. Dedupe is a table constraint: one `dedupeKey`, one
//! notification, ever — the idempotency key a producer needs to say the
//! same thing twice without burying the inbox.

use std::path::Path;

use openbutler_protocol::notifications::{
    BODY_MAX, DEDUPE_KEY_MAX, LEVELS, NotificationView, TITLE_MAX, is_valid_kind,
};
use rusqlite::{Connection, OptionalExtension};

/// What a producer submits. `source` is who produced it: `local`, a
/// session id, or `daemon` for the host's own subsystems.
pub struct Emit {
    /// `category.thing`.
    pub kind: String,
    /// `info`, `warn` or `error`.
    pub level: String,
    /// The short headline.
    pub title: String,
    /// The longer text.
    pub body: String,
    /// The session this points at, when it has one.
    pub session: Option<String>,
    /// One key, one notification — omitted means "always insert".
    pub dedupe_key: Option<String>,
    /// Extra structured detail; credential-shaped values never persist.
    pub extra: Option<serde_json::Map<String, serde_json::Value>>,
    /// Who produced it.
    pub source: String,
}

/// Validates every field against the protocol's contract. The sentences
/// are the host's own (the copy lives here, not in the protocol).
fn validate(emit: &Emit) -> Result<(), String> {
    if !is_valid_kind(&emit.kind) {
        return Err(
            "kind must be category.thing - ascii letters, digits, underscores - up to 64 characters."
                .to_owned(),
        );
    }
    if !LEVELS.contains(&emit.level.as_str()) {
        return Err("level must be info, warn or error.".to_owned());
    }
    if emit.title.is_empty() || emit.title.len() > TITLE_MAX {
        return Err(format!(
            "title must be 1-{TITLE_MAX} characters (UTF-8 bytes)."
        ));
    }
    if emit.body.len() > BODY_MAX {
        return Err(format!(
            "body must be at most {BODY_MAX} characters (UTF-8 bytes)."
        ));
    }
    if let Some(key) = &emit.dedupe_key
        && (key.is_empty() || key.len() > DEDUPE_KEY_MAX)
    {
        return Err(format!(
            "dedupeKey must be 1-{DEDUPE_KEY_MAX} characters (UTF-8 bytes)."
        ));
    }
    if let Some(session) = &emit.session
        && session.len() > 64
    {
        return Err("session must be at most 64 characters.".to_owned());
    }
    Ok(())
}

/// Credential-shaped values never reach the inbox — the same scrub the
/// operational log and the audit chain use.
fn redact(
    extra: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for (key, value) in extra {
        let clean = crate::logging::redact(&value, Some(&key));
        out.insert(key, clean);
    }
    out
}

/// Inserts one notification (redacting `extra` first). With a dedupe key
/// the insert is idempotent: a second emit of the same key returns the
/// existing row and `true`, and the inbox never grows a duplicate.
pub fn emit(data_dir: &Path, emit: Emit) -> Result<(NotificationView, bool), String> {
    validate(&emit)?;
    let id = crate::id::NOTIF.mint();
    let created_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let extra_json = emit
        .extra
        .map(redact)
        .map(|value| serde_json::to_string(&value).map_err(|error| error.to_string()))
        .transpose()?;

    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    if let Some(key) = &emit.dedupe_key {
        let inserted = connection
            .execute(
                "INSERT INTO openbutler_notifications (
                    notification_id, kind, level, title, body, session,
                    source_client, dedupe_key, extra_json, created_at, read_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)
                 ON CONFLICT(dedupe_key) DO NOTHING",
                rusqlite::params![
                    id,
                    emit.kind,
                    emit.level,
                    emit.title,
                    emit.body,
                    emit.session,
                    emit.source,
                    key,
                    extra_json,
                    created_at,
                ],
            )
            .map_err(|error| error.to_string())?;
        if inserted == 0 {
            let existing: (String, Option<String>) = connection
                .query_row(
                    "SELECT notification_id, read_at FROM openbutler_notifications
                     WHERE dedupe_key = ?1",
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|error| error.to_string())?;
            let stored = load_view(&connection, &existing.0)?
                .ok_or_else(|| "the deduplicated notification vanished".to_owned())?;
            return Ok((stored, true));
        }
    } else {
        connection
            .execute(
                "INSERT INTO openbutler_notifications (
                    notification_id, kind, level, title, body, session,
                    source_client, dedupe_key, extra_json, created_at, read_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, NULL)",
                rusqlite::params![
                    id,
                    emit.kind,
                    emit.level,
                    emit.title,
                    emit.body,
                    emit.session,
                    emit.source,
                    extra_json,
                    created_at,
                ],
            )
            .map_err(|error| error.to_string())?;
    }

    Ok((
        NotificationView {
            id,
            kind: emit.kind,
            level: emit.level,
            title: emit.title,
            body: emit.body,
            session: emit.session,
            source: emit.source,
            created_at,
            read: false,
        },
        false,
    ))
}

/// One row by id (the dedupe path's re-read).
fn load_view(connection: &Connection, id: &str) -> Result<Option<NotificationView>, String> {
    connection
        .query_row(
            "SELECT notification_id, kind, level, title, body, session,
                    source_client, created_at, read_at
             FROM openbutler_notifications WHERE notification_id = ?1",
            [id],
            row_to_view,
        )
        .optional()
        .map_err(|error| error.to_string())
}

fn row_to_view(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotificationView> {
    Ok(NotificationView {
        id: row.get(0)?,
        kind: row.get(1)?,
        level: row.get(2)?,
        title: row.get(3)?,
        body: row.get(4)?,
        session: row.get(5)?,
        source: row.get(6)?,
        created_at: row.get(7)?,
        read: row.get::<_, Option<String>>(8)?.is_some(),
    })
}

/// Opens the inbox read-only; a missing database or table is an empty
/// inbox — reading never creates state.
fn read_connection(data_dir: &Path) -> Option<Connection> {
    let path = crate::ledger::db_path(data_dir);
    if !path.exists() {
        return None;
    }
    let connection =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let table: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
             AND name = 'openbutler_notifications'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    (table > 0).then_some(connection)
}

/// The inbox answer: newest first, filtered, plus the live unread count
/// (computed in the same read so the two can never disagree).
pub fn list(
    data_dir: &Path,
    limit: usize,
    unread_only: bool,
    kind: Option<&str>,
) -> (Vec<NotificationView>, usize) {
    let Some(connection) = read_connection(data_dir) else {
        return (Vec::new(), 0);
    };
    let unread = unread_count_with(&connection);
    let mut sql = String::from(
        "SELECT notification_id, kind, level, title, body, session,
                source_client, created_at, read_at
         FROM openbutler_notifications WHERE 1 = 1",
    );
    if unread_only {
        sql.push_str(" AND read_at IS NULL");
    }
    if kind.is_some() {
        sql.push_str(" AND kind = ?1");
    }
    sql.push_str(" ORDER BY created_at DESC, notification_id DESC LIMIT ");
    // Placeholder numbering follows binding order: ?2 when kind holds ?1,
    // ?1 when it does not, so both paths bind positionally.
    let bounded = limit.clamp(1, 200) as i64;
    let (sql, params) = match kind {
        Some(_) => {
            sql.push_str("?2");
            // Borrow the outer parameter, not the arm binding: params must
            // outlive the match, and in this arm the Option is Some, so
            // Option's ToSql binds the inner str unchanged.
            (sql, vec![&kind as &dyn rusqlite::ToSql, &bounded])
        }
        None => {
            sql.push_str("?1");
            (sql, vec![&bounded as &dyn rusqlite::ToSql])
        }
    };
    let collected: Vec<NotificationView> = connection
        .prepare(&sql)
        .and_then(|mut statement| {
            statement
                .query_map(params.as_slice(), row_to_view)?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();
    (collected, unread)
}

fn unread_count_with(connection: &Connection) -> usize {
    connection
        .query_row(
            "SELECT COUNT(*) FROM openbutler_notifications WHERE read_at IS NULL",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count.max(0) as usize)
        .unwrap_or(0)
}

/// The unread count alone — what `status` reports. A missing inbox is
/// zero, never an error.
pub fn unread_count(data_dir: &Path) -> usize {
    read_connection(data_dir)
        .map(|connection| unread_count_with(&connection))
        .unwrap_or(0)
}

/// Marks one notification read (`Some(id)`) or the whole inbox
/// (`None`). Returns how many rows actually changed: already-read rows
/// and unknown ids count as nothing.
pub fn mark_read(data_dir: &Path, id: Option<&str>) -> Result<usize, String> {
    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let changed = match id {
        Some(id) => connection
            .execute(
                "UPDATE openbutler_notifications SET read_at = ?1
                 WHERE notification_id = ?2 AND read_at IS NULL",
                rusqlite::params![now, id],
            )
            .map_err(|error| error.to_string())?,
        None => connection
            .execute(
                "UPDATE openbutler_notifications SET read_at = ?1 WHERE read_at IS NULL",
                [&now],
            )
            .map_err(|error| error.to_string())?,
    };
    Ok(changed)
}
