//! The sync engine: fingerprinting, planning and chunk writing.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use openbutler_protocol::entry::SessionEntry;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{CHUNK_CHARS, Counts, IndexError, MAX_OUTPUT_CHARS, SESSIONS_SPEC};
use crate::ledger;

/// Imports any legacy session document still beside the store before the
/// plan reads rows. One-shot per document: rows win afterwards, the
/// file retires (or quarantines) exactly as every other reader does.
pub(super) fn import_legacy_documents(data_dir: &Path, logger: &crate::logging::Logger) {
    let Ok(entries) = fs::read_dir(crate::records::paths::sessions_directory(data_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        if !crate::records::paths::is_session_id(&id) {
            continue;
        }
        if entry.path().join(format!("{id}.json")).is_file()
            && crate::records::load_session(data_dir, &id).is_none()
        {
            logger.error(
                "store.legacy_import_failed",
                serde_json::json!({"session": id})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }
}

/// What a sync would have to do: `(id, updated_at_ms, entry bytes)` per
/// changed stored session, plus the indexed ids the store no longer
/// holds.
pub(super) struct Plan {
    pub(super) changed: Vec<(String, i64, i64)>,
    pub(super) stale: Vec<String>,
}

/// Compares the stored sessions with the recorded `(updated, bytes)`
/// fingerprint; `None` when the database has no index tables yet, which
/// sends the caller to the writable path that creates them.
pub(super) fn plan_changes(connection: &rusqlite::Connection) -> Result<Option<Plan>, IndexError> {
    let table: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'index_sources'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.is_none() {
        return Ok(None);
    }
    let mut statement = connection.prepare(
        "SELECT s.session_id, s.updated_at_ms,
                COALESCE((SELECT SUM(LENGTH(e.entry_json))
                          FROM openbutler_session_entries e
                          WHERE e.session_id = s.session_id), 0)
         FROM openbutler_sessions s",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut present: HashSet<String> = HashSet::new();
    let mut changed = Vec::new();
    for row in rows {
        let (id, updated_ms, bytes) = row?;
        let known: Option<(i64, i64)> = connection
            .query_row(
                "SELECT mtime_ms, size_bytes FROM index_sources WHERE spec = ?1 AND source_id = ?2",
                params![SESSIONS_SPEC, id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        present.insert(id.clone());
        if known != Some((updated_ms, bytes)) {
            changed.push((id, updated_ms, bytes));
        }
    }
    let stale: Vec<String> = {
        let mut statement =
            connection.prepare("SELECT source_id FROM index_sources WHERE spec = ?1")?;
        let rows = statement.query_map(params![SESSIONS_SPEC], |row| row.get::<_, String>(0))?;
        rows.filter_map(Result::ok)
            .filter(|id| !present.contains(id))
            .collect()
    };
    Ok(Some(Plan { changed, stale }))
}

/// The slow path: open for writing (creating and migrating when needed),
/// re-plan against the fresh connection, and apply. Re-planning keeps the
/// decision in one place even if a file changed between the two opens.
pub(super) fn sync_writable(data_dir: &Path) -> Result<Counts, IndexError> {
    let mut connection = ledger::open_writable(data_dir)?;
    let Some(plan) = plan_changes(&connection)? else {
        return counts(&connection);
    };
    for (id, updated_ms, bytes) in &plan.changed {
        index_record(data_dir, &mut connection, id, *updated_ms, *bytes)?;
    }
    for id in &plan.stale {
        delete_source(&mut connection, id)?;
    }
    counts(&connection)
}
pub(super) fn counts(connection: &rusqlite::Connection) -> Result<Counts, IndexError> {
    let sessions: i64 = connection.query_row(
        "SELECT COUNT(*) FROM index_sources WHERE spec = ?1",
        params![SESSIONS_SPEC],
        |row| row.get(0),
    )?;
    let entries: i64 = connection.query_row(
        "SELECT COUNT(*) FROM index_chunks WHERE spec = ?1",
        params![SESSIONS_SPEC],
        |row| row.get(0),
    )?;
    Ok(Counts { sessions, entries })
}

fn delete_source(connection: &mut rusqlite::Connection, id: &str) -> Result<(), IndexError> {
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM index_chunks_fts WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_chunks WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_sources WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Records a source whose record could not be read, so the next sync skips
/// it instead of paying the parse again.
fn record_unreadable(
    connection: &mut rusqlite::Connection,
    id: &str,
    mtime_ms: i64,
    size_bytes: i64,
) -> Result<(), IndexError> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM index_chunks_fts WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_chunks WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "INSERT INTO index_sources
            (spec, source_id, title, workspace_root, updated_at, mtime_ms, size_bytes, indexed_at)
         VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?4)
         ON CONFLICT(spec, source_id) DO UPDATE SET
            title = excluded.title,
            workspace_root = NULL,
            updated_at = excluded.updated_at,
            mtime_ms = excluded.mtime_ms,
            size_bytes = excluded.size_bytes,
            indexed_at = excluded.indexed_at",
        params![SESSIONS_SPEC, id, "(unreadable)", now, mtime_ms, size_bytes],
    )?;
    transaction.commit()?;
    Ok(())
}
/// Indexes one stored record: the store is the source, so the entries
/// come from the rows and a record the read path refuses is marked
/// `(unreadable)` instead of guessed at.
fn index_record(
    data_dir: &Path,
    connection: &mut rusqlite::Connection,
    id: &str,
    updated_ms: i64,
    size_bytes: i64,
) -> Result<(), IndexError> {
    let Some(record) = crate::records::load_session(data_dir, id) else {
        return record_unreadable(connection, id, updated_ms, size_bytes);
    };
    let transaction = connection.transaction()?;
    clear_source(&transaction, id)?;
    let mut display = 0i64;
    for entry in &record.entries {
        write_entry(&transaction, id, entry, &mut display)?;
    }
    write_source(
        &transaction,
        id,
        &record.meta.title,
        record.meta.workspace_root.as_deref(),
        &record.meta.updated_at,
        updated_ms,
        size_bytes,
    )?;
    transaction.commit()?;
    Ok(())
}

/// Rewrites the source row: what the record says about itself plus the
/// `(mtime, size)` the sync compares next time.
fn write_source(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    title: &str,
    workspace_root: Option<&str>,
    updated_at: &str,
    mtime_ms: i64,
    size_bytes: i64,
) -> Result<(), IndexError> {
    transaction.execute(
        "INSERT INTO index_sources
            (spec, source_id, title, workspace_root, updated_at, mtime_ms, size_bytes, indexed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(spec, source_id) DO UPDATE SET
            title = excluded.title,
            workspace_root = excluded.workspace_root,
            updated_at = excluded.updated_at,
            mtime_ms = excluded.mtime_ms,
            size_bytes = excluded.size_bytes,
            indexed_at = excluded.indexed_at",
        params![
            SESSIONS_SPEC,
            id,
            title,
            workspace_root,
            updated_at,
            mtime_ms,
            size_bytes,
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        ],
    )?;
    Ok(())
}

/// Removes every indexed chunk of one source, leaving its row for the
/// caller to rewrite.
fn clear_source(transaction: &rusqlite::Transaction<'_>, id: &str) -> Result<(), IndexError> {
    transaction.execute(
        "DELETE FROM index_chunks_fts WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_chunks WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    Ok(())
}

/// Chunks one display entry into the index. Reasoning is not displayed, so
/// it is not numbered either: a hit's `entry` must open in session_read.
fn write_entry(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    entry: &SessionEntry,
    display: &mut i64,
) -> Result<(), IndexError> {
    if matches!(entry, SessionEntry::Reasoning { .. }) {
        return Ok(());
    }
    *display += 1;
    let mut ordinal = 0i64;
    for (kind, text) in entry_chunks(entry) {
        for piece in split_chunks(&text) {
            let mut hasher = Sha256::new();
            hasher.update(piece.as_bytes());
            let text_sha = hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            transaction.execute(
                "INSERT INTO index_chunks (spec, source_id, entry, chunk, kind, text, text_sha)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![SESSIONS_SPEC, id, *display, ordinal, kind, piece, text_sha],
            )?;
            let rowid = transaction.last_insert_rowid();
            transaction.execute(
                "INSERT INTO index_chunks_fts (rowid, text, spec, source_id, entry, chunk)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![rowid, piece, SESSIONS_SPEC, id, *display, ordinal],
            )?;
            ordinal += 1;
        }
    }
    Ok(())
}

/// The searchable pieces of one display entry: a command and its output are
/// separate pieces, so a hit names the one that matched.
fn entry_chunks(entry: &SessionEntry) -> Vec<(&'static str, String)> {
    match entry {
        SessionEntry::User { text, .. } => vec![("user", text.clone())],
        SessionEntry::Assistant { text, .. } => vec![("assistant", text.clone())],
        SessionEntry::Notice { text, .. } => vec![("notice", text.clone())],
        SessionEntry::Divider { text, .. } => {
            vec![("divider", text.clone().unwrap_or_else(|| "Turn".to_owned()))]
        }
        SessionEntry::Compaction { .. } => Vec::new(),
        SessionEntry::Tool {
            command,
            input,
            result,
            tool,
            ..
        } => {
            let command_text = command.clone().unwrap_or_else(|| {
                let name = tool.clone().unwrap_or_else(|| "tool".to_owned());
                match input {
                    Some(input) => format!("{name} {}", Value::Object(input.clone())),
                    None => name,
                }
            });
            let output = crate::shape::slice_chars(result, MAX_OUTPUT_CHARS);
            vec![("command", command_text), ("output", output)]
        }
        // Reasoning is filtered before this point; the arm keeps the match
        // total.
        SessionEntry::Reasoning { text, .. } => vec![("reasoning", text.clone())],
    }
}

/// Splits a long text into pieces no longer than `CHUNK_CHARS`, preferring a
/// line break near the limit so a snippet rarely starts mid-line.
fn split_chunks(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        if rest.chars().count() <= CHUNK_CHARS {
            pieces.push(rest.to_owned());
            break;
        }
        let cut_char = rest
            .char_indices()
            .nth(CHUNK_CHARS)
            .map(|(byte, _)| byte)
            .unwrap_or(rest.len());
        let window = &rest[..cut_char];
        let cut = window
            .rfind('\n')
            .filter(|index| *index > 0)
            .unwrap_or(cut_char);
        let piece = rest[..cut].trim_end();
        if !piece.is_empty() {
            pieces.push(piece.to_owned());
        }
        rest = rest[cut..].trim_start();
    }
    pieces
}
