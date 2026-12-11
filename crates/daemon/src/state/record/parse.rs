//! Record parsing: legacy repair and whole-record decode.

use std::borrow::Cow;

use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;

use super::SessionRecord;
use super::preview::{entry_preview, first_user_text, is_user_entry, last_assistant_text};

/// Parses a record body — partial or whole. Callers verify the id.
/// The two ways a legacy record carries text that is not valid JSON while
/// the record itself is still worth reading: a raw NUL byte (a write that
/// stopped mid-buffer) and a surrogate escape with no partner (a UTF-16
/// slice that cut an emoji in half). Both are replaced with U+FFFD and
/// nothing else is touched, so a record broken some other way still fails
/// loudly instead of being silently mangled.
pub(super) fn repair_json(text: &str) -> Cow<'_, str> {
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
