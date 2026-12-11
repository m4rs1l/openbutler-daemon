//! Record shaping: columns, rotation, and the line format.

use serde_json::{Map, Value, json};

use super::redact::{redact, redact_object};

/// The reserved record columns lifted out of the caller's fields.
#[derive(Debug, Default)]
pub(super) struct Columns {
    pub(super) title: Option<String>,
    pub(super) description: Option<String>,
    pub(super) code: Option<String>,
    pub(super) session: Option<String>,
}

/// Splits the caller's fields into the reserved record columns and the
/// `extra` map. A reserved key takes its value only when it is a string
/// (anything else is data, not a column); `session` becomes the
/// correlation column; the rest lands in `extra`, redacted.
pub(super) fn split_fields(fields: Map<String, Value>) -> (Columns, Map<String, Value>) {
    let mut columns = Columns::default();
    let mut extra = Map::new();
    for (key, value) in fields {
        let text = match (key.as_str(), &value) {
            ("title", Value::String(text))
            | ("description", Value::String(text))
            | ("code", Value::String(text))
            | ("session", Value::String(text)) => Some(text.clone()),
            _ => None,
        };
        match (key.as_str(), text) {
            ("title", Some(text)) => columns.title = Some(redact_column("title", text)),
            ("description", Some(text)) => {
                columns.description = Some(redact_column("description", text));
            }
            ("code", Some(text)) => columns.code = Some(redact_column("code", text)),
            ("session", Some(text)) => columns.session = Some(text),
            _ => {
                extra.insert(key, value);
            }
        }
    }
    let extra = redact_object(&extra);
    (columns, extra)
}

/// A reserved column's string goes through the same shape scrubbing the
/// free text gets — a description can quote a stderr tail.
pub(super) fn redact_column(key: &str, text: String) -> String {
    match redact(&json!(text), Some(key)) {
        Value::String(clean) => clean,
        _ => text,
    }
}

/// One segment of the ring: when the active file would pass `max_bytes`
/// it rotates, and `keep` older segments are retained (the oldest one's
/// content is evicted by the shift).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rotation {
    /// Rotate the active file when it would exceed this size.
    pub max_bytes: u64,
    /// How many rotated segments stay on disk besides the active file.
    pub keep: usize,
}

impl Rotation {
    /// The shipped ring: 8 × 32 MiB = 256 MiB total (active + seven).
    pub const fn production() -> Self {
        Self {
            max_bytes: 32 * 1024 * 1024,
            keep: 7,
        }
    }
}

/// One record as a person reads it: time, level, event, then the detail
/// (`format_line`, L151). The new shape reads `session` and `extra`;
/// a legacy flat line still shows its own fields. Unparsable lines come
/// back unchanged.
pub fn format_line(line: &str) -> String {
    let Some(record) = parse_line(line) else {
        return line.to_owned();
    };
    let time = record
        .get("ts")
        .and_then(Value::as_str)
        .map(|ts| ts.chars().skip(11).take(12).collect::<String>())
        .unwrap_or_default();
    let level = record
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    let event = record.get("event").and_then(Value::as_str).unwrap_or("");
    const COLUMNS: &[&str] = &[
        "ts",
        "level",
        "event",
        "schema",
        "eventid",
        "title",
        "description",
        "code",
        "category",
        "session",
        "source",
        "extra",
    ];
    let mut parts: Vec<String> = Vec::new();
    if let Some(session) = record.get("session").and_then(Value::as_str) {
        parts.push(format!("session={session}"));
    }
    if let Some(Value::Object(extra)) = record.get("extra") {
        parts.extend(extra.iter().map(|(key, value)| match value {
            Value::String(text) => format!("{key}={text}"),
            other => format!("{key}={other}"),
        }));
    }
    // Legacy lines keep their flat fields visible.
    parts.extend(
        record
            .iter()
            .filter(|(key, _)| !COLUMNS.contains(&key.as_str()))
            .map(|(key, value)| match value {
                Value::String(text) => format!("{key}={text}"),
                other => format!("{key}={other}"),
            }),
    );
    let rest = parts.join(" ");
    let padding = format!("{level:<5}");
    if rest.is_empty() {
        format!("{time} {padding} {event}")
    } else {
        format!("{time} {padding} {event} {rest}")
    }
}

/// Parses one line: the legacy contract (a JSON object carrying string
/// `ts`, `event` and `level`) is unchanged, and the typed reader fills
/// every newer column through serde defaults.
pub fn parse_line(line: &str) -> Option<Map<String, Value>> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let map = parsed.as_object()?.clone();
    for key in ["ts", "event", "level"] {
        if !map.get(key).is_some_and(Value::is_string) {
            return None;
        }
    }
    Some(map)
}

/// `now_iso`: the record stamp, millisecond precision, `Z` suffix (UTC —
/// the wire timestamp is one timezone, never a local one).
pub(super) fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
