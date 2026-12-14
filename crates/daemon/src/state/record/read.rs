//! Read entry points: whole record, view, legacy import.

use std::fs;
use std::path::{Path, PathBuf};

use openbutler_protocol::SessionView;

use super::preview::session_exists;
use super::{FULL_READ_LIMIT_BYTES, SessionRecord, parse::parse_record};
use crate::records::{derive_meta, is_regular_file, load_session};
use crate::state::paths::session_directory;

/// Reads one record whole: bounded read, parse, verify the id against the
/// file's own contents. `None` means unreadable, oversized, malformed, or
/// belonging to another id - the agent loop's load path, which needs the
/// conversation arrays the view drops.
pub fn read_session_record(path: &Path, id: &str) -> Option<SessionRecord> {
    // The store behind the one layout answers first; the path itself is a
    // hint the layout already fixes.
    if let Some(data_root) = data_root_of(path)
        && let Some(record) = load_session(data_root, id)
    {
        return Some(record);
    }
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() > FULL_READ_LIMIT_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let record = parse_record(&text)?;
    (record.meta.id == id).then_some(record)
}

/// Reads one record whole: bounded read, parse, verify the id against the
/// file's own contents, derive what the record predates. `None` means
/// unreadable, oversized, malformed, or belonging to another id.
pub fn read_session_view(path: &Path, id: &str) -> Option<SessionView> {
    let record = read_session_record(path, id)?;
    let SessionRecord { meta, entries, .. } = record;
    Some(SessionView {
        meta: derive_meta(meta, &entries),
        entries,
    })
}

/// The record's path for an id — `None` for an invalid id or a session
/// that exists in neither store (a row, or the legacy file). The path is
/// the one layout's own; a row-backed session answers with it too, and
/// readers go through the doors above rather than the filesystem.
pub fn record_path(data_root: &Path, id: &str) -> Option<PathBuf> {
    let current = session_directory(data_root, id)
        .ok()?
        .join(format!("{id}.json"));
    if is_regular_file(&current) {
        return Some(current);
    }
    session_exists(data_root, id).then_some(current)
}

// --- the row store ---------------------------------------------------------
//
// The record lives in `openbutler_db` as `openbutler_sessions` + the entry
// rows; the file at the one layout path is a legacy document that imports
// once. Callers keep their `(path, id)` doors: the path derives the store
// behind it, so every read answers rows first and the legacy file only as
// its own one-shot import.

/// The data root behind the one layout (`data_root/sessions/<id>/<id>.json`).
fn data_root_of(path: &Path) -> Option<&Path> {
    path.parent()?.parent()?.parent()
}

/// Epoch millis → the legacy stamp shape (`2026-01-02T00:00:00.000Z`).
pub(crate) fn iso_ms(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|moment| moment.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}
