//! The notification repository: every statement against
//! `openbutler_notifications`. The service keeps identity, validation
//! and redaction; this module owns the rows, the dedupe insert and the
//! inbox reads.

use std::path::Path;

use openbutler_protocol::notifications::NotificationView;
use rusqlite::{Connection, OptionalExtension};

/// One notification as it lands: id, identity fields, the redacted
/// extra and the dedupe key — already validated and minted by the
/// service.
pub(crate) struct NewRow {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) level: String,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) session: Option<String>,
    pub(crate) source: String,
    pub(crate) dedupe_key: Option<String>,
    pub(crate) extra_json: Option<String>,
    pub(crate) created_at: String,
}

/// Inserts one notification, deduplicating on `dedupe_key`: a second
/// emit of the same key returns the existing row and `true`, and the
/// inbox never grows a duplicate.
pub(crate) fn upsert(data_dir: &Path, row: NewRow) -> Result<(NotificationView, bool), String> {
    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    if let Some(key) = &row.dedupe_key {
        let inserted = connection
            .execute(
                "INSERT INTO openbutler_notifications (
                    notification_id, kind, level, title, body, session,
                    source_client, dedupe_key, extra_json, created_at, read_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)
                 ON CONFLICT(dedupe_key) DO NOTHING",
                rusqlite::params![
                    row.id,
                    row.kind,
                    row.level,
                    row.title,
                    row.body,
                    row.session,
                    row.source,
                    key,
                    row.extra_json,
                    row.created_at,
                ],
            )
            .map_err(|error| error.to_string())?;
        if inserted == 0 {
            let existing: String = connection
                .query_row(
                    "SELECT notification_id FROM openbutler_notifications
                     WHERE dedupe_key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let stored = load_view(&connection, &existing)?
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
                    row.id,
                    row.kind,
                    row.level,
                    row.title,
                    row.body,
                    row.session,
                    row.source,
                    row.extra_json,
                    row.created_at,
                ],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok((
        NotificationView {
            id: row.id,
            kind: row.kind,
            level: row.level,
            title: row.title,
            body: row.body,
            session: row.session,
            source: row.source,
            created_at: row.created_at,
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
pub(crate) fn list(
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
pub(crate) fn unread_count(data_dir: &Path) -> usize {
    read_connection(data_dir)
        .map(|connection| unread_count_with(&connection))
        .unwrap_or(0)
}

/// Marks one notification read (`Some(id)`) or the whole inbox
/// (`None`). Returns how many rows actually changed: already-read rows
/// and unknown ids count as nothing.
pub(crate) fn mark_read(data_dir: &Path, id: Option<&str>) -> Result<usize, String> {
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
