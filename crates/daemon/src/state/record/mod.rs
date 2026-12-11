//! Where a saved record lives and how it is read whole.
//!
//! One authority for the single on-disk layout (`sessions/<id>/<id>.json`),
//! for parsing a complete record with its id verified against the file's own
//! contents, and for deriving the denormalised fields a record predating them
//! lacks. The windowed front-of-file read lives in `header`; the picker query
//! in `list`.

mod parse;
mod preview;
mod read;
mod stream;

use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;
use serde_json::Value;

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

/// Bound on a full read; a larger record is treated as unreadable rather
/// than allocated wholesale (the commit-pressure question stays open).
pub const FULL_READ_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) use parse::derive_meta;
pub use parse::parse_record;
pub use preview::session_exists;
pub(crate) use preview::{
    entry_preview, first_user_text, last_assistant_text, slice_chars, slice_utf16,
};
pub(crate) use read::iso_ms;
pub use read::{load_session, read_session_record, read_session_view, record_path};
pub use stream::stream_session_record;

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
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ob-record-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("record.json")
    }

    /// The stream hands over the header once and then every entry, in file
    /// order, without the caller ever holding the record.
    #[test]
    fn the_stream_yields_the_header_then_every_entry() {
        let path = scratch("stream");
        std::fs::write(
            &path,
            record(
                r#"[{"kind":"assistant","text":"one"},{"kind":"reasoning","text":"hidden"},{"kind":"user","text":"two"}]"#,
            ),
        )
        .unwrap();
        let mut title = String::new();
        let mut seen = Vec::new();
        let ok = stream_session_record(
            &path,
            "ses-AAAAAAAAA",
            &mut |meta| title = meta.title.clone(),
            &mut |entry| match entry {
                SessionEntry::Assistant { text, .. } | SessionEntry::User { text, .. } => {
                    seen.push(text.clone());
                }
                _ => {}
            },
        );
        assert!(ok.is_some(), "the record must stream");
        assert_eq!(title, "t");
        assert_eq!(seen, vec!["one".to_owned(), "two".to_owned()]);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// The conversation is the model-facing payload; the stream must not
    /// build it, and a record whose conversation is present still reads.
    #[test]
    fn the_stream_skips_the_conversation() {
        let path = scratch("stream-conversation");
        let big = "x".repeat(200_000);
        let body = format!(
            r#"{{"version":1,"id":"ses-AAAAAAAAA","title":"t","createdAt":"x","updatedAt":"x","providerId":"p","modelId":"m","entries":[{{"kind":"assistant","text":"hello"}}],"conversation":[{{"role":"user","content":"{big}"}}],"conversationArchive":[{{"role":"assistant","content":"{big}"}}]}}"#
        );
        std::fs::write(&path, body).unwrap();
        let mut count = 0usize;
        let ok = stream_session_record(&path, "ses-AAAAAAAAA", &mut |_| {}, &mut |_| count += 1);
        assert!(ok.is_some());
        assert_eq!(count, 1);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// The stream verifies the id, exactly like the whole read does.
    #[test]
    fn the_stream_refuses_another_records_id() {
        let path = scratch("stream-id");
        std::fs::write(&path, record(r#"[{"kind":"assistant","text":"x"}]"#)).unwrap();
        let ok = stream_session_record(&path, "ses-BBBBBBBBB", &mut |_| {}, &mut |_| {});
        assert!(ok.is_none());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// NUL padding is dropped before the parser sees it, so a record whose
    /// write stopped mid-buffer streams too.
    #[test]
    fn the_stream_strips_nul_padding() {
        let path = scratch("stream-nul");
        let body = record(&format!(
            "[{{\"kind\":\"assistant\",\"text\":\"a{}b\"}}]",
            '\u{0}'
        ));
        std::fs::write(&path, body).unwrap();
        let mut text = String::new();
        let ok = stream_session_record(&path, "ses-AAAAAAAAA", &mut |_| {}, &mut |entry| {
            if let SessionEntry::Assistant { text: value, .. } = entry {
                text = value.clone();
            }
        });
        assert!(ok.is_some());
        assert_eq!(text, "ab");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
