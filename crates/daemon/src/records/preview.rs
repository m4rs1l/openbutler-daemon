//! Derived preview fields for records predating them: the pure
//! entry-to-text derivations both the state door and the store's
//! row writer need, stated once. `session_exists` stays with the
//! state door (it reads rows).

use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;

pub(super) fn is_user_entry(entry: &SessionEntry) -> bool {
    matches!(entry, SessionEntry::User { .. })
}

fn user_parts(entry: &SessionEntry) -> Option<(&str, u32)> {
    match entry {
        SessionEntry::User {
            text, image_count, ..
        } => Some((text, image_count.unwrap_or(0))),
        _ => None,
    }
}

/// Collapse whitespace, trim, slice — the one preview normalisation rule.
pub(super) fn normalize_preview(raw: &str, limit: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::shape::slice_utf16(&collapsed, limit)
}

pub(crate) fn entry_preview(entries: &[SessionEntry]) -> String {
    let last_user = entries.iter().rev().find_map(user_parts);
    let Some((text, image_count)) = last_user else {
        return String::new();
    };
    let normalized = normalize_preview(text, 120);
    if normalized.is_empty() && image_count > 0 {
        "[Image attached #1]".into()
    } else {
        normalized
    }
}

pub(crate) fn first_user_text(entries: &[SessionEntry]) -> String {
    let Some((text, image_count)) = entries.iter().find_map(user_parts) else {
        return String::new();
    };
    let normalized = normalize_preview(text, 240);
    if normalized.is_empty() && image_count > 0 {
        "[Image attached]".into()
    } else {
        normalized
    }
}

pub(crate) fn last_assistant_text(entries: &[SessionEntry]) -> String {
    entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SessionEntry::Assistant { text, .. } => Some(normalize_preview(text, 240)),
            _ => None,
        })
        .unwrap_or_default()
}

/// Fills the four denormalised fields from `entries` when the record
/// predates them — the preview derivation, in one place for the header
/// read and the full view alike.
pub(crate) fn derive_meta(meta: SessionMeta, entries: &[SessionEntry]) -> SessionMeta {
    let has_user_message = meta
        .has_user_message
        .unwrap_or_else(|| entries.iter().any(is_user_entry));
    let preview = meta
        .preview
        .clone()
        .unwrap_or_else(|| entry_preview(entries));
    let first_user_message = meta
        .first_user_message
        .clone()
        .unwrap_or_else(|| first_user_text(entries));
    let last_assistant_message = meta
        .last_assistant_message
        .clone()
        .unwrap_or_else(|| last_assistant_text(entries));
    SessionMeta {
        has_user_message: Some(has_user_message),
        preview: Some(preview),
        first_user_message: Some(first_user_message),
        last_assistant_message: Some(last_assistant_message),
        ..meta
    }
}
