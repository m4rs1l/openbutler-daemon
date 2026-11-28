//! Where a saved record lives and how it is read whole.
//!
//! One authority for the single on-disk layout (`sessions/<id>/<id>.json`),
//! for parsing a complete record with its id verified against the file's own
//! contents, and for deriving the denormalised fields a record predating them
//! lacks. The windowed front-of-file read lives in `header`; the picker query
//! in `list`.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use openbutler_protocol::SessionView;
use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::paths::session_directory;

/// A record on disk: header fields plus the transcript. The `conversation`
/// arrays are part of the record — a load-then-save round trip must carry   /// them through untouched, so they are parsed (and only parsed; the door   /// treats their contents as an opaque AI-SDK payload).
#[derive(Debug, serde::Deserialize)]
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

/// Bound on a full read; a larger record is treated as unreadable rather
/// than allocated wholesale (the commit-pressure question stays open).
const FULL_READ_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// Parses a record body — partial or whole. Callers verify the id.
/// The two ways a legacy record carries text that is not valid JSON while
/// the record itself is still worth reading: a raw NUL byte (a write that
/// stopped mid-buffer) and a surrogate escape with no partner (a UTF-16
/// slice that cut an emoji in half). Both are replaced with U+FFFD and
/// nothing else is touched, so a record broken some other way still fails
/// loudly instead of being silently mangled.
fn repair_json(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    // A NUL is padding and is deleted; a lone surrogate is a broken
    // character and is replaced. The two are not interchangeable.
    let mut repairs: Vec<(usize, usize, &str)> = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == 0 {
            repairs.push((index, index + 1, ""));
        }
    }
    let mut index = 0usize;
    while index + 6 <= bytes.len() {
        if bytes[index] != b'\\' {
            index += 1;
            continue;
        }
        // A backslash preceded by an odd run of backslashes is itself escaped.
        let mut before = 0usize;
        while index > before && bytes[index - before - 1] == b'\\' {
            before += 1;
        }
        if before % 2 == 1 || bytes.get(index + 1) != Some(&b'u') {
            index += 1;
            continue;
        }
        let Some(code) = hex4(&bytes[index + 2..index + 6]) else {
            index += 1;
            continue;
        };
        if (0xD800..=0xDBFF).contains(&code) {
            let paired = index + 12 <= bytes.len()
                && bytes.get(index + 6) == Some(&b'\\')
                && bytes.get(index + 7) == Some(&b'u')
                && hex4(&bytes[index + 8..index + 12])
                    .is_some_and(|low| (0xDC00..=0xDFFF).contains(&low));
            if paired {
                index += 12;
            } else {
                repairs.push((index, index + 6, "\u{fffd}"));
                index += 6;
            }
        } else if (0xDC00..=0xDFFF).contains(&code) {
            repairs.push((index, index + 6, "\u{fffd}"));
            index += 6;
        } else {
            index += 6;
        }
    }
    if repairs.is_empty() {
        return Cow::Borrowed(text);
    }
    repairs.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end, replacement) in repairs {
        if start < cursor {
            continue;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(replacement);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    Cow::Owned(out)
}

/// Four hex digits as a code unit, or `None` when the escape is not one.
fn hex4(bytes: &[u8]) -> Option<u32> {
    let mut value = 0u32;
    for byte in bytes {
        let digit = (*byte as char).to_digit(16)?;
        value = (value << 4) | digit;
    }
    Some(value)
}

pub fn parse_record(text: &str) -> Option<SessionRecord> {
    serde_json::from_str(&repair_json(text)).ok()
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

/// Reads one record whole: bounded read, parse, verify the id against the
/// file's own contents. `None` means unreadable, oversized, malformed, or
/// belonging to another id — the agent loop's load path, which needs the
/// conversation arrays the view drops.
pub fn read_session_record(path: &Path, id: &str) -> Option<SessionRecord> {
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
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() > FULL_READ_LIMIT_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let record = parse_record(&text)?;
    if record.meta.id != id {
        return None;
    }
    let SessionRecord { meta, entries, .. } = record;
    Some(SessionView {
        meta: derive_meta(meta, &entries),
        entries,
    })
}

/// The record's file for an id — `None` for an invalid id, a missing file,
/// or a symlink (the escape rule). One layout, one rule: the record lives at
/// `sessions/<id>/<id>.json` and nowhere else.
pub fn record_path(data_root: &Path, id: &str) -> Option<PathBuf> {
    let current = session_directory(data_root, id)
        .ok()?
        .join(format!("{id}.json"));
    is_regular_file(&current).then_some(current)
}

/// Regular files only: symlinks are refused (the escape rule).
fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

// --- Denormalised-field derivation (the preview helpers) ---------------------

fn is_user_entry(entry: &SessionEntry) -> bool {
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
fn normalize_preview(raw: &str, limit: usize) -> String {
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
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const HEAD: &str = r#"{"version":1,"id":"ses-AAAAAAAAA","title":"t","createdAt":"2026-11-15T20:00:00.000Z","updatedAt":"2026-11-15T20:00:00.000Z","providerId":"p","modelId":"m","hasUserMessage":true,"entries":"#;
    const TAIL: &str = r#","conversation":[]}"#;

    fn record(entries: &str) -> String {
        format!("{HEAD}{entries}{TAIL}")
    }

    fn only_text(record: SessionRecord) -> String {
        match record.entries.into_iter().next() {
            Some(SessionEntry::Assistant { text, .. }) => text,
            other => panic!("expected one assistant entry, got {other:?}"),
        }
    }

    /// The shape a legacy UTF-16 slice produces: half an emoji, unpaired.
    #[test]
    fn a_lone_surrogate_is_replaced_and_the_record_still_reads() {
        let text = only_text(
            parse_record(&record(r#"[{"kind":"assistant","text":"before \ud83d"}]"#)).unwrap(),
        );
        assert!(text.ends_with('\u{fffd}'), "{text:?}");
        assert!(text.starts_with("before "), "{text:?}");
    }

    /// A well-formed pair must survive untouched - the repair only touches
    /// escapes that cannot stand alone.
    #[test]
    fn a_valid_surrogate_pair_is_left_alone() {
        let text = only_text(
            parse_record(&record(
                r#"[{"kind":"assistant","text":"tv \ud83d\udcfa"}]"#,
            ))
            .unwrap(),
        );
        assert_eq!(text, "tv \u{1f4fa}");
    }

    /// `\\ud83d` is an escaped backslash followed by literal text, not an
    /// escape: repairing it would change the record's meaning.
    #[test]
    fn an_escaped_backslash_before_u_is_not_repaired() {
        let text = only_text(
            parse_record(&record(
                r#"[{"kind":"assistant","text":"literal \\ud83d here"}]"#,
            ))
            .unwrap(),
        );
        assert_eq!(text, r"literal \ud83d here");
    }

    /// A record whose write stopped mid-buffer carries raw NUL bytes.
    #[test]
    fn raw_nul_bytes_are_removed() {
        let entries = format!("[{{\"kind\":\"assistant\",\"text\":\"a{}b\"}}]", '\u{0}');
        let text = only_text(parse_record(&record(&entries)).unwrap());
        assert_eq!(text, "ab");
    }

    /// The repair is narrow: a record broken in any other way still fails.
    #[test]
    fn a_genuinely_broken_record_still_fails() {
        assert!(parse_record(&record(r#"[{"kind":"assistant","text":"x"}"#)).is_none());
    }

    /// A flag is two code points and one grapheme: the cut must not take it
    /// apart, even when the budget is smaller than the grapheme.
    #[test]
    fn a_cut_never_splits_a_flag() {
        assert_eq!(
            slice_utf16("\u{1f1f9}\u{1f1f7}\u{1f1f9}\u{1f1f7}", 3),
            "\u{1f1f9}\u{1f1f7}"
        );
        assert_eq!(slice_utf16("\u{1f1f9}\u{1f1f7}", 1), "\u{1f1f9}\u{1f1f7}");
    }

    /// A joined family is one grapheme made of many code points.
    #[test]
    fn a_cut_never_splits_a_joined_emoji() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
        assert_eq!(slice_utf16(family, 2), family);
        assert_eq!(slice_chars(family, 1), family);
    }

    #[test]
    fn ascii_cuts_are_exact() {
        assert_eq!(slice_utf16("abcdef", 3), "abc");
        assert_eq!(slice_utf16("abcdef", 0), "");
        assert_eq!(slice_chars("abcdef", 4), "abcd");
        assert_eq!(slice_chars("abcdef", 6), "abcdef");
    }
}
