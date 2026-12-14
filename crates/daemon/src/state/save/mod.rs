//! The single write path for session records.
//!
//! Source: legacy `src/session-store.ts` `prepareSessionSave` (L1048) and
//! `saveSession` (L1101). Two contracts live here and nowhere else:
//!
//! - **Recompute, never trust:** `hasUserMessage` and the three preview
//!   fields are rebuilt from `entries` on every save — a stale value on a
//!   loaded record must not survive a write. `updatedAt` is refreshed on
//!   every save; `lastActivityAt` is content-stamped by the caller and is   never touched here (opening a chat must not rewrite it).
//! - **Header order:** the listing cuts a header from the front of the   file at the structural `entries` boundary, so the flattened meta (which   carries the display fields) must serialise before `entries`, in   pretty two-space JSON with the legacy trailing newline.
//!
//! A record without a user entry is **skipped**, not an error (the
//! title-only save path); `allow_empty` opts in.

use std::fs;
use std::path::{Path, PathBuf};

use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;
use serde_json::{Map, Value};

use super::StateError;
use super::durable::with_file_lock;
use super::paths::{is_session_id, session_directory};
use super::record::{
    SessionRecord, entry_preview, first_user_text, last_assistant_text, read_session_record,
    record_path,
};

/// What a save did: written under this session id, or skipped (no user
/// message).
#[derive(Debug)]
pub enum SaveOutcome {
    Written(String),
    Skipped,
}

/// Writes `sessions/<id>/<id>.json` atomically under the session's lock.
pub fn save_session(
    data_root: &Path,
    record: &SessionRecord,
    allow_empty: bool,
) -> Result<SaveOutcome, StateError> {
    validate_record(record)?;
    if !has_user_message(&record.entries) && !allow_empty {
        return Ok(SaveOutcome::Skipped);
    }
    let lock = session_lock_path(data_root, &record.meta.id)?;
    with_file_lock(&lock, || {
        save_session_unlocked(data_root, record, allow_empty)
    })
}

/// Reads, mutates, and writes the latest record in one critical section.
/// `None` means the record was missing or unreadable, matching dispatch's
/// fixed chat-not-found behaviour.
pub fn update_session<F>(
    data_root: &Path,
    session_id: &str,
    allow_empty: bool,
    update: F,
) -> Result<Option<SaveOutcome>, StateError>
where
    F: FnOnce(&mut SessionRecord) -> Result<bool, StateError>,
{
    let lock = session_lock_path(data_root, session_id)?;
    with_file_lock(&lock, || {
        let path = record_path(data_root, session_id).ok_or(StateError::InvalidSessionId)?;
        let Some(mut record) = read_session_record(&path, session_id) else {
            return Ok(None);
        };
        if !update(&mut record)? {
            return Ok(Some(SaveOutcome::Skipped));
        }
        save_session_unlocked(data_root, &record, allow_empty).map(Some)
    })
}

/// Saves a runner's stale record after merging it with the latest disk state.
pub(crate) fn save_session_with_baseline(
    data_root: &Path,
    baseline: &SessionRecord,
    record: &mut SessionRecord,
    allow_empty: bool,
) -> Result<SaveOutcome, StateError> {
    validate_record(record)?;
    let lock = session_lock_path(data_root, &record.meta.id)?;
    with_file_lock(&lock, || {
        let path = record_path(data_root, &record.meta.id).ok_or(StateError::InvalidSessionId)?;
        let latest =
            read_session_record(&path, &record.meta.id).ok_or(StateError::InvalidRecord)?;
        let merged = merge_record(baseline, record, &latest);
        let outcome = save_session_unlocked(data_root, &merged, allow_empty)?;
        if matches!(outcome, SaveOutcome::Written(_)) {
            *record = merged;
        }
        Ok(outcome)
    })
}

fn session_lock_path(data_root: &Path, session_id: &str) -> Result<PathBuf, StateError> {
    if !is_session_id(session_id) {
        return Err(StateError::InvalidSessionId);
    }
    Ok(data_root.join(".locks").join(format!("{session_id}.lock")))
}

fn validate_record(record: &SessionRecord) -> Result<(), StateError> {
    if record.meta.version != 1 || !is_session_id(&record.meta.id) {
        return Err(StateError::InvalidRecord);
    }
    Ok(())
}

fn has_user_message(entries: &[SessionEntry]) -> bool {
    entries
        .iter()
        .any(|entry| matches!(entry, SessionEntry::User { .. }))
}

fn save_session_unlocked(
    data_root: &Path,
    record: &SessionRecord,
    allow_empty: bool,
) -> Result<SaveOutcome, StateError> {
    validate_record(record)?;
    let has_user_message = has_user_message(&record.entries);
    if !has_user_message && !allow_empty {
        return Ok(SaveOutcome::Skipped);
    }

    let mut meta = record.meta.clone();
    meta.updated_at = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    meta.has_user_message = Some(has_user_message);
    meta.preview = Some(entry_preview(&record.entries));
    meta.first_user_message = Some(first_user_text(&record.entries));
    meta.last_assistant_message = Some(last_assistant_text(&record.entries));
    let recomputed = SessionRecord {
        meta,
        entries: record.entries.clone(),
        conversation: record.conversation.clone(),
        conversation_archive: record.conversation_archive.clone(),
    };

    // An unimported legacy document beside this id is superseded by this
    // write: retire it first so no later read re-imports stale data.
    if let Ok(directory) = session_directory(data_root, &recomputed.meta.id) {
        let stale = directory.join(format!("{}.json", recomputed.meta.id));
        if stale.is_file() {
            let retired = stale.with_file_name(format!("{}.json.migrated", recomputed.meta.id));
            let _ = fs::remove_file(&retired);
            let _ = fs::rename(&stale, retired);
        }
    }

    // Rows replace rows inside one transaction: entries delete + insert
    // can never land half a transcript.
    let rows = crate::records::rows_for(&recomputed)
        .map_err(|error| StateError::Io(std::io::Error::other(error)))?;
    crate::store::sessions::replace(data_root, &rows)
        .map_err(|error| StateError::Io(std::io::Error::other(error)))?;
    Ok(SaveOutcome::Written(recomputed.meta.id))
}

fn merge_record(
    baseline: &SessionRecord,
    local: &SessionRecord,
    latest: &SessionRecord,
) -> SessionRecord {
    let mut merged = local.clone();
    merged.meta = merge_meta(&baseline.meta, &local.meta, &latest.meta);
    merged.entries = merge_entries(&baseline.entries, &local.entries, &latest.entries);
    merged.conversation = merge_appended(
        &baseline.conversation,
        &local.conversation,
        &latest.conversation,
    );
    merged.conversation_archive = if local.conversation_archive == baseline.conversation_archive {
        latest.conversation_archive.clone()
    } else {
        local.conversation_archive.clone()
    };
    merged
}

fn merge_meta(baseline: &SessionMeta, local: &SessionMeta, latest: &SessionMeta) -> SessionMeta {
    let fallback = local.clone();
    let baseline = serde_json::to_value(baseline).unwrap_or(Value::Null);
    let local = serde_json::to_value(local).unwrap_or(Value::Null);
    let latest = serde_json::to_value(latest).unwrap_or(Value::Null);
    let baseline = baseline.as_object();
    let local_object = local.as_object();
    let latest = latest.as_object();
    let mut keys = Vec::new();
    for object in [local_object, baseline, latest].into_iter().flatten() {
        for key in object.keys() {
            if !keys.contains(&key.as_str()) {
                keys.push(key.as_str());
            }
        }
    }
    let mut merged = Map::new();
    for key in keys {
        let base = baseline.and_then(|object| object.get(key));
        let ours = local_object.and_then(|object| object.get(key));
        let theirs = latest.and_then(|object| object.get(key));
        let chosen = if ours == base { theirs } else { ours };
        if let Some(value) = chosen {
            merged.insert(key.to_owned(), value.clone());
        }
    }
    serde_json::from_value(Value::Object(merged)).unwrap_or(fallback)
}

fn merge_appended<T: PartialEq + Clone>(baseline: &[T], local: &[T], latest: &[T]) -> Vec<T> {
    if local == baseline {
        return latest.to_vec();
    }
    if latest == baseline {
        return local.to_vec();
    }
    // Both sides changed the list. Only when both are pure appends
    // over the baseline (the baseline is a prefix of each — an
    // empty baseline qualifies) can they be unioned; anything else
    // keeps the local copy whole.
    let (Some(ours), Some(theirs)) = (local.strip_prefix(baseline), latest.strip_prefix(baseline))
    else {
        return local.to_vec();
    };
    let mut merged = local.to_vec();
    for item in theirs {
        if !ours.contains(item) {
            merged.push(item.clone());
        }
    }
    merged
}

struct Alignment {
    matches: Vec<Option<usize>>,
    insertions: Vec<Vec<usize>>,
}

fn align_entries(baseline: &[SessionEntry], side: &[SessionEntry]) -> Alignment {
    let mut alignment = Alignment {
        matches: vec![None; baseline.len()],
        insertions: vec![Vec::new(); baseline.len() + 1],
    };
    let mut base = 0;
    let mut index = 0;
    while index < side.len() {
        if base < baseline.len() && side[index] == baseline[base] {
            alignment.matches[base] = Some(index);
            base += 1;
            index += 1;
            continue;
        }
        if base < baseline.len()
            && (same_entry_slot(&baseline[base], &side[index])
                || side.get(index + 1).is_some_and(|next| {
                    baseline
                        .get(base + 1)
                        .is_some_and(|expected| expected == next)
                })
                || (base + 1 == baseline.len() && index + 1 == side.len()))
        {
            alignment.matches[base] = Some(index);
            base += 1;
            index += 1;
            continue;
        }
        alignment.insertions[base].push(index);
        index += 1;
    }
    alignment
}

fn same_entry_slot(left: &SessionEntry, right: &SessionEntry) -> bool {
    std::mem::discriminant(left) == std::mem::discriminant(right)
        && left.meta().turn_id.is_some()
        && left.meta().turn_id == right.meta().turn_id
        && left.meta().at == right.meta().at
}

fn merge_entries(
    baseline: &[SessionEntry],
    local: &[SessionEntry],
    latest: &[SessionEntry],
) -> Vec<SessionEntry> {
    let ours = align_entries(baseline, local);
    let theirs = align_entries(baseline, latest);
    let mut merged = Vec::new();
    for boundary in 0..=baseline.len() {
        merged.extend(
            ours.insertions[boundary]
                .iter()
                .map(|&index| local[index].clone()),
        );
        merged.extend(
            theirs.insertions[boundary]
                .iter()
                .map(|&index| latest[index].clone()),
        );
        let Some(base) = baseline.get(boundary) else {
            continue;
        };
        match (ours.matches[boundary], theirs.matches[boundary]) {
            (Some(our_index), Some(their_index)) => {
                let our_entry = &local[our_index];
                let their_entry = &latest[their_index];
                if our_entry == base {
                    merged.push(their_entry.clone());
                } else {
                    merged.push(our_entry.clone());
                }
            }
            (Some(our_index), None) => {
                if &local[our_index] != base {
                    merged.push(local[our_index].clone());
                }
            }
            (None, Some(their_index)) => {
                if &latest[their_index] != base {
                    merged.push(latest[their_index].clone());
                }
            }
            (None, None) => {}
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use openbutler_protocol::SessionEntryMeta;

    fn notice(text: &str, turn_id: Option<&str>, at: i64) -> SessionEntry {
        SessionEntry::Notice {
            meta: SessionEntryMeta {
                at: Some(at),
                turn_id: turn_id.map(str::to_owned),
                ..SessionEntryMeta::default()
            },
            text: text.to_owned(),
            detail: None,
            tone: None,
            cause: None,
        }
    }

    #[test]
    fn three_way_entries_adopt_disk_edits_and_keep_new_entries_from_both_sides() {
        let baseline = vec![notice("original", Some("old-turn"), 1)];
        let local = vec![
            baseline[0].clone(),
            notice("local new", Some("local-turn"), 2),
        ];
        let latest = vec![
            notice("edited on disk", Some("old-turn"), 1),
            notice("disk new", Some("disk-turn"), 3),
        ];
        assert_eq!(
            merge_entries(&baseline, &local, &latest),
            vec![latest[0].clone(), local[1].clone(), latest[1].clone()]
        );
    }

    #[test]
    fn an_insertion_before_a_baseline_entry_does_not_hide_a_disk_edit() {
        let baseline = vec![notice("original", Some("old-turn"), 1)];
        let local = vec![
            notice("local insertion", Some("local-turn"), 2),
            baseline[0].clone(),
        ];
        let latest = vec![notice("edited on disk", Some("old-turn"), 1)];
        assert_eq!(
            merge_entries(&baseline, &local, &latest),
            vec![local[0].clone(), latest[0].clone()]
        );
    }

    #[test]
    fn three_way_entries_keep_a_local_edit_when_both_sides_change_one_slot() {
        let baseline = vec![notice("original", Some("turn"), 1)];
        let local = vec![notice("local edit", Some("turn"), 1)];
        let latest = vec![notice("disk edit", Some("turn"), 1)];
        assert_eq!(merge_entries(&baseline, &local, &latest), local);
    }

    #[test]
    fn appended_merge_keeps_both_sides_from_an_empty_baseline() {
        // A fresh session: the loaded baseline is empty, this writer
        // appended one line, and the disk copy appended another.
        // Neither side may lose the other's line.
        assert_eq!(merge_appended(&[], &[1], &[2]), vec![1, 2]);
    }

    #[test]
    fn appended_merge_does_not_duplicate_an_identical_append() {
        // Both sides appended the same line (e.g. the same notice
        // fanned into both copies): it lands once.
        assert_eq!(merge_appended(&[0], &[0, 1], &[0, 1, 2]), vec![0, 1, 2]);
    }
}
