//! Where a saved record lives and how it is read whole.
//!
//! One authority for the single on-disk layout (`sessions/<id>/<id>.json`),
//! for parsing a complete record with its id verified against the file's own
//! contents, and for deriving the denormalised fields a record predating them
//! lacks. The windowed front-of-file read lives in `header`; the picker query
//! in `list`.

use std::borrow::Cow;
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use openbutler_protocol::SessionView;
use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::paths::session_directory;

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

/// How much the streaming read takes from disk at a time.
const STREAM_BUFFER_BYTES: usize = 256 * 1024;

/// A reader that drops NUL bytes, the padding a write that stopped
/// mid-buffer leaves behind. It is the one repair the streaming path can do
/// without buffering the file, because it needs no lookahead.
struct NulStripReader<R: Read> {
    inner: R,
}

impl<R: Read> NulStripReader<R> {
    fn new(inner: R) -> Self {
        Self { inner }
    }
}

impl<R: Read> Read for NulStripReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let read = self.inner.read(buf)?;
            if read == 0 {
                return Ok(0);
            }
            let mut kept = 0usize;
            for index in 0..read {
                if buf[index] != 0 {
                    buf[kept] = buf[index];
                    kept += 1;
                }
            }
            if kept > 0 {
                return Ok(kept);
            }
        }
    }
}

/// Streams one record instead of materialising it: the header arrives
/// through `on_meta`, then every entry through `on_entry`, one at a time.
/// The conversation arrays are skipped without allocating, so a 130 MB
/// transcript is read with a flat footprint instead of 363 MB.
///
/// A record with a lone surrogate escape cannot be repaired here - the
/// repair needs the whole text - so it fails this path; the whole-record
/// read below, bounded by `FULL_READ_LIMIT_BYTES`, still handles those.
pub fn stream_session_record<F, G>(
    path: &Path,
    id: &str,
    on_meta: &mut F,
    on_entry: &mut G,
) -> Option<()>
where
    F: FnMut(&SessionMeta),
    G: FnMut(&SessionEntry),
{
    let file = fs::File::open(path).ok()?;
    // A record can be hundreds of megabytes; the default 8 KiB buffer turns
    // the stream into tens of thousands of small reads.
    let reader = NulStripReader::new(BufReader::with_capacity(STREAM_BUFFER_BYTES, file));
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    RecordSeed {
        id,
        on_meta,
        on_entry,
    }
    .deserialize(&mut deserializer)
    .ok()?;
    deserializer.end().ok()?;
    Some(())
}

struct RecordSeed<'a, F, G> {
    id: &'a str,
    on_meta: &'a mut F,
    on_entry: &'a mut G,
}

impl<'de, F, G> DeserializeSeed<'de> for RecordSeed<'_, F, G>
where
    F: FnMut(&SessionMeta),
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de, F, G> Visitor<'de> for RecordSeed<'_, F, G>
where
    F: FnMut(&SessionMeta),
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a session record")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "entries" => map.next_value_seed(EntriesSeed {
                    on_entry: self.on_entry,
                })?,
                // The conversation and its archive are the model-facing
                // payload: the index never reads them, so they are skipped
                // without building a value.
                "conversation" | "conversationArchive" => {
                    map.next_value::<IgnoredAny>()?;
                }
                _ => {
                    fields.insert(key, map.next_value::<Value>()?);
                }
            }
        }
        let meta: SessionMeta =
            serde_json::from_value(Value::Object(fields)).map_err(de::Error::custom)?;
        if meta.id != self.id {
            return Err(de::Error::custom("the record belongs to another id"));
        }
        (self.on_meta)(&meta);
        Ok(())
    }
}

struct EntriesSeed<'a, G> {
    on_entry: &'a mut G,
}

impl<'de, G> DeserializeSeed<'de> for EntriesSeed<'_, G>
where
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, G> Visitor<'de> for EntriesSeed<'_, G>
where
    G: FnMut(&SessionEntry),
{
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a list of entries")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(entry) = seq.next_element::<SessionEntry>()? {
            (self.on_entry)(&entry);
        }
        Ok(())
    }
}

/// Reads one record whole: bounded read, parse, verify the id against the
/// file's own contents. `None` means unreadable, oversized, malformed, or
/// belonging to another id — the agent loop's load path, which needs the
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

/// Regular files only: symlinks are refused (the escape rule).
fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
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

/// RFC3339 stamp → epoch millis; `0` when absent or unparseable (an
/// ordering value, not a claim about the moment).
fn stamp_ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|moment| moment.timestamp_millis())
        .unwrap_or(0)
}

/// Epoch millis → the legacy stamp shape (`2026-01-02T00:00:00.000Z`).
pub(crate) fn iso_ms(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|moment| moment.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}

/// One record's rows: the meta columns the picker reads, the full meta as
/// JSON (the round-trip carrier), the conversation arrays, and the entry
/// rows in order. Used by the save path and the legacy import alike —
/// the recompute contract stays with the save path, an import carries the
/// fields the old writer already recomputed.
pub(crate) fn insert_session_rows(
    connection: &rusqlite::Connection,
    record: &SessionRecord,
) -> Result<(), String> {
    // The denormalised contract lives in one place: `derive_meta` trusts
    // the record's own fields and derives only what the record predates
    // — the header read and the rows alike. A header that says "draft"
    // stays a draft even when its entries carry a user turn.
    let meta = &derive_meta(record.meta.clone(), &record.entries);
    let has_user = meta.has_user_message.unwrap_or_default();
    let preview = meta.preview.clone().unwrap_or_default();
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
    connection
        .execute(
            "INSERT INTO openbutler_sessions
             (session_id, workspace_root, project_json, title, preview, provider_id, model_id,
              has_user_message, created_at_ms, updated_at_ms, last_activity_at_ms,
              meta_json, conversation_json, conversation_archive_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(session_id) DO UPDATE SET
                workspace_root = excluded.workspace_root,
                project_json = excluded.project_json,
                title = excluded.title,
                preview = excluded.preview,
                provider_id = excluded.provider_id,
                model_id = excluded.model_id,
                has_user_message = excluded.has_user_message,
                created_at_ms = excluded.created_at_ms,
                updated_at_ms = excluded.updated_at_ms,
                last_activity_at_ms = excluded.last_activity_at_ms,
                meta_json = excluded.meta_json,
                conversation_json = excluded.conversation_json,
                conversation_archive_json = excluded.conversation_archive_json",
            rusqlite::params![
                meta.id,
                meta.workspace_root,
                project,
                meta.title,
                preview,
                meta.provider_id,
                meta.model_id,
                i32::from(has_user),
                stamp_ms(&meta.created_at),
                stamp_ms(&meta.updated_at),
                meta.last_activity_at.as_deref().map(stamp_ms),
                meta_json,
                conversation,
                archive,
            ],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "DELETE FROM openbutler_session_entries WHERE session_id = ?1",
            [&meta.id],
        )
        .map_err(|error| error.to_string())?;
    for (position, entry) in record.entries.iter().enumerate() {
        let json = serde_json::to_string(entry).map_err(|error| error.to_string())?;
        connection
            .execute(
                "INSERT INTO openbutler_session_entries (session_id, position, entry_json)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![meta.id, position as i64, json],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// A record by id: a legacy file beside the store imports once first
/// (rows win after that), then the rows answer. `None` means no session,
/// a malformed row, or an oversized transcript — the file-era meanings.
pub fn load_session(data_root: &Path, id: &str) -> Option<SessionRecord> {
    let file = session_directory(data_root, id)
        .ok()?
        .join(format!("{id}.json"));
    import_legacy_session(data_root, id, &file);
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_root) else {
        return None;
    };
    let (meta_json, conversation_json, archive_json): (String, String, Option<String>) =
        match connection.query_row(
            "SELECT meta_json, conversation_json, conversation_archive_json
             FROM openbutler_sessions WHERE session_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ) {
            Ok(row) => row,
            Err(_) => {
                return None;
            }
        };
    let meta: SessionMeta = match serde_json::from_str(&meta_json) {
        Ok(meta) => meta,
        Err(_) => {
            return None;
        }
    };
    if meta.id != id {
        return None;
    }
    // The file-era bound, measured across the transcript rows.
    match connection.query_row(
        "SELECT COALESCE(SUM(LENGTH(entry_json)), 0) FROM openbutler_session_entries
         WHERE session_id = ?1",
        [id],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(bytes) => {
            if u64::try_from(bytes).unwrap_or(u64::MAX) > FULL_READ_LIMIT_BYTES {
                return None;
            }
        }
        Err(_) => {
            return None;
        }
    }
    let conversation: Vec<Value> = match serde_json::from_str(&conversation_json) {
        Ok(conversation) => conversation,
        Err(_) => {
            return None;
        }
    };
    let conversation_archive = match archive_json
        .map(|text| serde_json::from_str::<Vec<Value>>(&text))
        .transpose()
    {
        Ok(archive) => archive,
        Err(_) => {
            return None;
        }
    };
    let mut statement = connection
        .prepare(
            "SELECT entry_json FROM openbutler_session_entries
             WHERE session_id = ?1 ORDER BY position",
        )
        .ok()?;
    let rows = statement
        .query_map([id], |row| row.get::<_, String>(0))
        .ok()?;
    let mut entries = Vec::new();
    for row in rows {
        let json = row.ok()?;
        entries.push(serde_json::from_str(&json).ok()?);
    }
    (meta.id == id).then_some(SessionRecord {
        meta,
        entries,
        conversation,
        conversation_archive,
    })
}

/// The one-shot file → rows import: parse with the id check and the
/// legacy repairs, land the rows, retire the document with its bytes. A
/// document beside imported rows retires without an import (rows win); a
/// document that will not parse quarantines to `.corrupt` instead of
/// being trusted or retried forever.
fn import_legacy_session(data_root: &Path, id: &str, file: &Path) {
    if !is_regular_file(file) {
        return;
    }
    // Writable first: a store that does not exist yet is created here,
    // exactly as the schedules import creates its own (one-shot, only
    // because a legacy document is present).
    let Ok(connection) = crate::ledger::open_writable(data_root) else {
        return;
    };
    let already: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM openbutler_sessions WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if already > 0 {
        let _ = std::fs::rename(file, file.with_file_name(format!("{id}.json.migrated")));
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
    let Some(record) = parse_record(&text) else {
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
    let Ok(connection) = crate::ledger::open_writable(data_root) else {
        return;
    };
    let Ok(transaction) = connection.unchecked_transaction() else {
        return;
    };
    if insert_session_rows(&transaction, &record).is_err() {
        return;
    }
    if transaction.commit().is_err() {
        return;
    }
    let retired = file.with_file_name(format!("{id}.json.migrated"));
    let _ = fs::remove_file(&retired);
    let _ = fs::rename(file, retired);
}

/// Whether a session exists behind this id: a row, or the legacy file the
/// store has not imported yet.
pub fn session_exists(data_root: &Path, id: &str) -> bool {
    if let Ok(dir) = session_directory(data_root, id)
        && is_regular_file(&dir.join(format!("{id}.json")))
    {
        return true;
    }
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
