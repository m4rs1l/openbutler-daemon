//! The record DTOs both durable layers share.
//!
//! The file door (`state`) and the row store (`store`) pass these
//! types across their boundary: a saved session record, the
//! schedules row and its refusal error, and the paging bound a
//! whole read may allocate. They live here, below both layers,
//! so neither imports the other for a type; `state` re-exports
//! them at their established paths. The row door at the bottom
//! (`load_session`, the legacy import, `rows_for`) reads and
//! writes through the store's primitive row API, so the store
//! itself never names the domain record.

pub mod parse;
pub mod paths;
pub mod preview;

use std::fs;
use std::path::Path;

use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;
use serde_json::Value;

pub(crate) use preview::derive_meta;

/// A record on disk: header fields plus the transcript. The `conversation`
/// arrays are part of the record — a load-then-save round trip must carry   /// them through untouched, so they are parsed (and only parsed; the door   /// treats their contents as an opaque AI-SDK payload).
#[derive(Debug, Clone, serde::Deserialize)]
/// One saved session: meta, transcript entries, and conversation.
pub struct SessionRecord {
    #[serde(flatten)]
    pub meta: SessionMeta,
    #[serde(default)]
    pub entries: Vec<SessionEntry>,
    #[serde(default)]
    pub conversation: Vec<Value>,
    #[serde(default, rename = "conversationArchive")]
    pub conversation_archive: Option<Vec<Value>>,
}

// Bound on a full read; a larger record is treated as unreadable rather
// than allocated wholesale (the commit-pressure question stays open).
// The row read enforces it, so the constant lives with the store's
// sessions module and is re-exported here for the file door.
pub use crate::store::sessions::FULL_READ_LIMIT_BYTES;

/// The row the repository reads and writes: the trigger already
/// serialised, so the document half's refusal happens before storage.
#[derive(Debug)]
pub(crate) struct ScheduleRow {
    pub(crate) position: i64,
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) workspace_root: String,
    pub(crate) origin_session_id: String,
    pub(crate) instruction: String,
    pub(crate) provider_id: Option<String>,
    pub(crate) model_id: Option<String>,
    pub(crate) trigger_json: String,
}

/// A store refusal. The message *is* the contract.
#[derive(Debug, thiserror::Error)]
/// Why a schedules document was refused.
pub enum ScheduleError {
    #[error("{0}")]
    Refusal(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// A store failure — not a refusal, never dressed up as one.
    #[error("{0}")]
    Database(#[from] rusqlite::Error),
    /// The one writable/read-only open failing (schema, path, pragmas).
    #[error("{0}")]
    Ledger(#[from] crate::ledger::LedgerError),
}

// --- The row door -------------------------------------------------------
//
// A record by id, rows first and the legacy file only as its one-shot
// import; and the decomposition a save owes the row store. This door
// sits below `state` (which re-exports it) and above `store::sessions`
// (which only ever sees decomposed primitives), so the index reads
// sessions through here without either layer importing the other.

/// RFC3339 stamp → epoch millis; `0` when absent or unparseable (an
/// ordering value, not a claim about the moment).
fn stamp_ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|moment| moment.timestamp_millis())
        .unwrap_or(0)
}

/// Decomposes one record into the primitives its rows carry: the meta
/// columns the picker reads (derived once, through `derive_meta`), the
/// full meta as JSON (the round-trip carrier), the conversation
/// arrays, and the entry rows in order.
pub fn rows_for(record: &SessionRecord) -> Result<crate::store::sessions::SessionWrite, String> {
    let meta = &derive_meta(record.meta.clone(), &record.entries);
    let meta_json = serde_json::to_string(meta).map_err(|error| error.to_string())?;
    let conversation =
        serde_json::to_string(&record.conversation).map_err(|error| error.to_string())?;
    let archive = record
        .conversation_archive
        .as_ref()
        .map(|archive| serde_json::to_string(archive).map_err(|error| error.to_string()))
        .transpose()?;
    let project = meta
        .project
        .as_ref()
        .map(|project| serde_json::to_string(project).map_err(|error| error.to_string()))
        .transpose()?;
    let mut entry_jsons = Vec::with_capacity(record.entries.len());
    for entry in &record.entries {
        entry_jsons.push(serde_json::to_string(entry).map_err(|error| error.to_string())?);
    }
    Ok(crate::store::sessions::SessionWrite {
        session_id: meta.id.clone(),
        workspace_root: meta.workspace_root.clone(),
        project_json: project,
        title: meta.title.clone(),
        preview: meta.preview.clone().unwrap_or_default(),
        provider_id: meta.provider_id.clone(),
        model_id: meta.model_id.clone(),
        has_user_message: meta.has_user_message.unwrap_or_default(),
        created_at_ms: stamp_ms(&meta.created_at),
        updated_at_ms: stamp_ms(&meta.updated_at),
        last_activity_at_ms: meta.last_activity_at.as_deref().map(stamp_ms),
        meta_json,
        conversation_json: conversation,
        conversation_archive_json: archive,
        entry_jsons,
    })
}

/// A record by id: a legacy file beside the store imports once first
/// (rows win after that), then the rows answer. `None` means no
/// session, a malformed row, or an oversized transcript — the
/// file-era meanings.
pub fn load_session(data_root: &Path, id: &str) -> Option<SessionRecord> {
    let file = paths::session_directory(data_root, id)?.join(format!("{id}.json"));
    import_legacy_session(data_root, id, &file);
    let stored = crate::store::sessions::fetch(data_root, id)?;
    let meta: SessionMeta = serde_json::from_str(&stored.meta_json).ok()?;
    if meta.id != id {
        return None;
    }
    let conversation: Vec<Value> = serde_json::from_str(&stored.conversation_json).ok()?;
    let conversation_archive = stored
        .conversation_archive_json
        .map(|text| serde_json::from_str::<Vec<Value>>(&text))
        .transpose()
        .ok()?;
    let mut entries = Vec::new();
    for json in stored.entry_jsons {
        entries.push(serde_json::from_str(&json).ok()?);
    }
    Some(SessionRecord {
        meta,
        entries,
        conversation,
        conversation_archive,
    })
}

/// Regular files only: symlinks are refused (the escape rule).
pub(crate) fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

/// The one-shot file → rows import: parse with the id check and the
/// legacy repairs, land the rows, retire the document with its bytes.
/// A document beside imported rows retires without an import (rows
/// win); a document that will not parse quarantines to `.corrupt`
/// instead of being trusted or retried forever.
fn import_legacy_session(data_root: &Path, id: &str, file: &Path) {
    if !is_regular_file(file) {
        return;
    }
    // The count answers zero without a store; the import below creates
    // it (one-shot, only because a legacy document is present).
    if crate::store::sessions::count_rows(data_root, id) > 0 {
        let _ = fs::rename(file, file.with_file_name(format!("{id}.json.migrated")));
        return;
    }
    let Ok(metadata) = fs::metadata(file) else {
        return;
    };
    if metadata.len() > FULL_READ_LIMIT_BYTES {
        let mut aside = file.to_path_buf();
        aside.set_extension("corrupt");
        let _ = fs::rename(file, aside);
        return;
    }
    let Ok(text) = fs::read_to_string(file) else {
        return;
    };
    let Some(record) = parse::parse_record(&text) else {
        let mut aside = file.to_path_buf();
        aside.set_extension("corrupt");
        let _ = fs::rename(file, aside);
        return;
    };
    if record.meta.id != id {
        let mut aside = file.to_path_buf();
        aside.set_extension("corrupt");
        let _ = fs::rename(file, aside);
        return;
    }
    let Ok(write) = rows_for(&record) else {
        return;
    };
    if !crate::store::sessions::import_tx(data_root, &write) {
        return;
    }
    let retired = file.with_file_name(format!("{id}.json.migrated"));
    let _ = fs::remove_file(&retired);
    let _ = fs::rename(file, retired);
}
