//! The session repository: every statement against `openbutler_sessions`
//! and `openbutler_session_entries`. The domain keeps parsing, the
//! one-shot document import and presentation; this module answers rows.

use std::path::Path;

use rusqlite::{Connection, params};

/// Bound on a whole-record read, measured across the transcript rows
/// before any entry is materialised (the file-era bound; it lives here
/// because the row read enforces it).
pub const FULL_READ_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// One record, decomposed into the primitives its rows carry: picker
/// columns, the round-trip JSON documents and the entry rows in order.
/// The caller (the records door) derives and serialises; this module
/// only writes rows, so it never names the domain record type.
pub struct SessionWrite {
    pub(crate) session_id: String,
    pub(crate) workspace_root: Option<String>,
    pub(crate) project_json: Option<String>,
    pub(crate) title: String,
    pub(crate) preview: String,
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) has_user_message: bool,
    pub(crate) sandbox_mode: Option<String>,
    pub(crate) approval_policy: Option<String>,
    pub(crate) approvals_reviewer: Option<String>,
    pub(crate) created_at_ms: i64,
    pub(crate) updated_at_ms: i64,
    pub(crate) last_activity_at_ms: Option<i64>,
    pub(crate) meta_json: String,
    pub(crate) conversation_json: String,
    pub(crate) conversation_archive_json: Option<String>,
    pub(crate) entry_jsons: Vec<String>,
}

/// Writes one decomposed record: the session row upserted, its entry
/// rows replaced in order.
pub(crate) fn insert_rows(connection: &Connection, write: &SessionWrite) -> Result<(), String> {
    connection
        .execute(
            "INSERT INTO openbutler_sessions
             (session_id, workspace_root, project_json, title, preview, provider_id, model_id,
              has_user_message, sandbox_mode, approval_policy, approvals_reviewer,
              created_at_ms, updated_at_ms, last_activity_at_ms,
              meta_json, conversation_json, conversation_archive_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(session_id) DO UPDATE SET
                workspace_root = excluded.workspace_root,
                project_json = excluded.project_json,
                title = excluded.title,
                preview = excluded.preview,
                provider_id = excluded.provider_id,
                model_id = excluded.model_id,
                has_user_message = excluded.has_user_message,
                sandbox_mode = excluded.sandbox_mode,
                approval_policy = excluded.approval_policy,
                approvals_reviewer = excluded.approvals_reviewer,
                created_at_ms = excluded.created_at_ms,
                updated_at_ms = excluded.updated_at_ms,
                last_activity_at_ms = excluded.last_activity_at_ms,
                meta_json = excluded.meta_json,
                conversation_json = excluded.conversation_json,
                conversation_archive_json = excluded.conversation_archive_json",
            params![
                write.session_id,
                write.workspace_root,
                write.project_json,
                write.title,
                write.preview,
                write.provider_id,
                write.model_id,
                write.has_user_message,
                write.sandbox_mode,
                write.approval_policy,
                write.approvals_reviewer,
                write.created_at_ms,
                write.updated_at_ms,
                write.last_activity_at_ms,
                write.meta_json,
                write.conversation_json,
                write.conversation_archive_json,
            ],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "DELETE FROM openbutler_session_entries WHERE session_id = ?1",
            [&write.session_id],
        )
        .map_err(|error| error.to_string())?;
    for (position, json) in write.entry_jsons.iter().enumerate() {
        connection
            .execute(
                "INSERT INTO openbutler_session_entries (session_id, position, entry_json)
                 VALUES (?1, ?2, ?3)",
                params![write.session_id, position as i64, json],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The stored pieces of one record, before any parsing decision. `None`
/// when there is no row, the transcript exceeds the file-era read bound,
/// or a query fails — the file-era meanings of an absent record.
pub(crate) struct StoredRecord {
    pub(crate) meta_json: String,
    pub(crate) conversation_json: String,
    pub(crate) conversation_archive_json: Option<String>,
    pub(crate) entry_jsons: Vec<String>,
}

/// Reads one record's rows in transcript order, enforcing the read bound
/// before any entry is materialised.
pub(crate) fn fetch(data_root: &Path, id: &str) -> Option<StoredRecord> {
    let connection = crate::ledger::open_readonly(data_root).ok().flatten()?;
    let (meta_json, conversation_json, conversation_archive_json): (
        String,
        String,
        Option<String>,
    ) = connection
        .query_row(
            "SELECT meta_json, conversation_json, conversation_archive_json
                 FROM openbutler_sessions WHERE session_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok()?;
    // The file-era bound, measured across the transcript rows.
    let bytes: i64 = connection
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(entry_json)), 0) FROM openbutler_session_entries
             WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .ok()?;
    if u64::try_from(bytes).unwrap_or(u64::MAX) > FULL_READ_LIMIT_BYTES {
        return None;
    }
    let mut statement = connection
        .prepare(
            "SELECT entry_json FROM openbutler_session_entries
             WHERE session_id = ?1 ORDER BY position",
        )
        .ok()?;
    let rows = statement
        .query_map([id], |row| row.get::<_, String>(0))
        .ok()?;
    let mut entry_jsons = Vec::new();
    for row in rows {
        entry_jsons.push(row.ok()?);
    }
    Some(StoredRecord {
        meta_json,
        conversation_json,
        conversation_archive_json,
        entry_jsons,
    })
}

/// Whether a row carries this id.
pub(crate) fn row_exists(data_root: &Path, id: &str) -> bool {
    crate::ledger::open_readonly(data_root)
        .ok()
        .flatten()
        .is_some_and(|connection| {
            connection
                .query_row(
                    "SELECT 1 FROM openbutler_sessions WHERE session_id = ?1",
                    [id],
                    |row| row.get::<_, i64>(0),
                )
                .is_ok()
        })
}

/// How many rows carry this id — `0` without a store, so an import can
/// ask before one exists.
pub(crate) fn count_rows(data_root: &Path, id: &str) -> i64 {
    let Some(connection) = crate::ledger::open_readonly(data_root).ok().flatten() else {
        return 0;
    };
    connection
        .query_row(
            "SELECT COUNT(*) FROM openbutler_sessions WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap_or(0)
}

/// The import's write half: rows land in one transaction and the store
/// is created if this is what needs it. `false` means the document must
/// stay where it is (nothing to retire).
pub(crate) fn import_tx(data_root: &Path, write: &SessionWrite) -> bool {
    let Ok(connection) = crate::ledger::open_writable(data_root) else {
        return false;
    };
    let Ok(transaction) = connection.unchecked_transaction() else {
        return false;
    };
    if insert_rows(&transaction, write).is_err() {
        return false;
    }
    transaction.commit().is_ok()
}

/// The save path's write: entries delete + insert inside one transaction,
/// so a transcript can never land half a record.
pub(crate) fn replace(data_root: &Path, write: &SessionWrite) -> Result<(), String> {
    let connection = crate::ledger::open_writable(data_root).map_err(|error| error.to_string())?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    insert_rows(&transaction, write)?;
    transaction.commit().map_err(|error| error.to_string())
}

/// The ownership stamp: one ignored-failure insert — a stamp that cannot
/// be written leaves the chat unowned (admin-only visibility), never
/// wrongly visible.
pub(crate) fn stamp_owner(data_root: &Path, session_id: &str, user_id: &str) {
    if let Ok(connection) = crate::ledger::open_writable(data_root) {
        let _ = connection.execute(
            "INSERT OR IGNORE INTO session_owners (session_id, user_id, created_at_ms)
             VALUES (?1, ?2, ?3)",
            params![session_id, user_id, crate::ledger::now_ms()],
        );
    }
}

/// The session ids stamped for one account. A store failure answers no
/// ids: fail closed, never open.
pub(crate) fn owned_session_ids(data_root: &Path, user: &str) -> Vec<String> {
    let Some(connection) = crate::ledger::open_readonly(data_root).ok().flatten() else {
        return Vec::new();
    };
    let Ok(mut statement) =
        connection.prepare("SELECT session_id FROM session_owners WHERE user_id = ?1")
    else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([user], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

/// The account a session belongs to; empty when the stamp is missing
/// or unreadable - the caller decides what an unowned session may not
/// do (fail closed, never a guessed owner).
pub(crate) fn owner_of(data_root: &Path, session_id: &str) -> String {
    let Some(connection) = crate::ledger::open_readonly(data_root).ok().flatten() else {
        return String::new();
    };
    connection
        .query_row(
            "SELECT user_id FROM session_owners WHERE session_id = ?1",
            [session_id],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default()
}

/// One listing row exactly as the table holds it: raw columns, no
/// shaping, no filter — the domain turns rows into summaries.
pub(crate) struct SessionRow {
    pub(crate) id: String,
    pub(crate) project_json: Option<String>,
    pub(crate) title: String,
    pub(crate) preview: String,
    pub(crate) updated_at_ms: i64,
    pub(crate) last_activity_at_ms: Option<i64>,
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) workspace_root: Option<String>,
    pub(crate) has_user: bool,
}

/// Every stored session row. A missing or unopenable store answers an
/// empty listing; a broken query is an error the caller maps.
pub(crate) fn list_rows(data_root: &Path) -> Result<Vec<SessionRow>, rusqlite::Error> {
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_root) else {
        return Ok(Vec::new());
    };
    let mut statement = connection.prepare(
        "SELECT session_id, project_json, title, preview, updated_at_ms,
                last_activity_at_ms, provider_id, model_id, workspace_root, has_user_message
         FROM openbutler_sessions",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(SessionRow {
            id: row.get(0)?,
            project_json: row.get(1)?,
            title: row.get(2)?,
            preview: row.get(3)?,
            updated_at_ms: row.get(4)?,
            last_activity_at_ms: row.get(5)?,
            provider_id: row.get(6)?,
            model_id: row.get(7)?,
            workspace_root: row.get(8)?,
            has_user: row.get::<_, i64>(9).unwrap_or(0) != 0,
        })
    })?;
    rows.collect()
}

/// Every stored session id — the enumeration a directory walk can no
/// longer provide on its own: a rows-era chat may have no directory at
/// all.
pub(crate) fn row_ids(data_root: &Path) -> Vec<String> {
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_root) else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare("SELECT session_id FROM openbutler_sessions") else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

/// The `(updated_at_ms, entry bytes)` a rows-backed session presents —
/// retention's re-check fingerprint, measured the same way the index
/// measures its own. `None` when the row is gone.
pub(crate) fn fingerprint(data_root: &Path, id: &str) -> Option<(i64, i64)> {
    let connection = crate::ledger::open_readonly(data_root).ok().flatten()?;
    connection
        .query_row(
            "SELECT s.updated_at_ms,
                    COALESCE((SELECT SUM(LENGTH(e.entry_json))
                              FROM openbutler_session_entries e
                              WHERE e.session_id = s.session_id), 0)
             FROM openbutler_sessions s WHERE s.session_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
}

/// Removes a session and everything joined to it: the transcript rows
/// and the ownership stamp. `false` means there were no rows to delete
/// (a document-only legacy record lives on disk alone).
pub(crate) fn delete(data_root: &Path, id: &str) -> Result<bool, String> {
    let connection = crate::ledger::open_writable(data_root).map_err(|error| error.to_string())?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM openbutler_session_entries WHERE session_id = ?1",
            [id],
        )
        .map_err(|error| error.to_string())?;
    transaction
        .execute("DELETE FROM session_owners WHERE session_id = ?1", [id])
        .map_err(|error| error.to_string())?;
    let removed = transaction
        .execute(
            "DELETE FROM openbutler_sessions WHERE session_id = ?1",
            [id],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(removed > 0)
}
