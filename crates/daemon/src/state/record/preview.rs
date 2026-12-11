//! Derived preview fields for records predating them.

use std::path::Path;

use openbutler_protocol::entry::SessionEntry;
use unicode_segmentation::UnicodeSegmentation;

use super::read::is_regular_file;
use crate::state::paths::session_directory;

/// Whether a session exists behind this id: a row, or the legacy file the
/// store has not imported yet.
pub fn session_exists(data_root: &Path, id: &str) -> bool {
    if let Ok(dir) = session_directory(data_root, id)
        && is_regular_file(&dir.join(format!("{id}.json")))
    {
        return true;
    }
    crate::store::sessions::row_exists(data_root, id)
}

// --- Denormalised-field derivation (the preview helpers) ---------------------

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
    slice_utf16(&collapsed, limit)
}

/// Cuts text to a UTF-16 budget on a grapheme boundary.
///
/// The unit is UTF-16 because the budget it mirrors counts JavaScript string
/// length, but the cut lands between user-perceived characters: cutting per
/// `char` keeps an astral character whole while still splitting a flag, a
/// skin-tone modifier or a joined emoji family into pieces that render as
/// garbage. The first grapheme is always kept, even when it alone exceeds the
/// budget, so a cut never returns nothing where something was asked for.
pub(crate) fn slice_utf16(value: &str, units: usize) -> String {
    if units == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in value.graphemes(true) {
        let width: usize = grapheme.chars().map(char::len_utf16).sum();
        if used + width > units && !out.is_empty() {
            break;
        }
        out.push_str(grapheme);
        used += width;
        if used >= units {
            break;
        }
    }
    out
}

/// The same cut counted in characters rather than UTF-16 units, still on a
/// grapheme boundary.
pub(crate) fn slice_chars(value: &str, chars: usize) -> String {
    if chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in value.graphemes(true) {
        let width = grapheme.chars().count();
        if used + width > chars && !out.is_empty() {
            break;
        }
        out.push_str(grapheme);
        used += width;
        if used >= chars {
            break;
        }
    }
    out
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
