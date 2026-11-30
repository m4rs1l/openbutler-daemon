//! The audit log: append-only, hash-chained, written only by the host.
//!
//! Separate from the operational ring by design decision (2026-11-30):
//! its own file (`<data>/audit/audit.jsonl`), never rotated into the
//! 256 MiB operational budget, never deleted by v1 — the evidence grows
//! by admin-action volume (a handful of records a day), and retention
//! is an archival design for a later slice, not a silent rewrite.
//!
//! One process-wide lock serializes appends (the pipe and the HTTP door
//! can act at the same moment); each append re-reads the tail hash from
//! disk, seals the record against it, writes one line and `sync_data`s —
//! a crash between writes leaves at worst an unterminated last line,
//! which the reader skips and `walk_chain` reports as a gap if it ever
//! matters. The chain check lives in the protocol, so a verifier outside
//! this daemon computes the same hashes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use openbutler_protocol::audit::{AUDIT_SCHEMA, AuditRecord, parse_line, walk_chain};
use serde_json::{Map, Value};

/// Serializes every append in this process.
static APPEND: Mutex<()> = Mutex::new(());

/// The audit file inside a data directory.
pub fn audit_path(data_dir: &Path) -> PathBuf {
    data_dir.join("audit").join("audit.jsonl")
}

/// Builds a record stamped now, carrying the caller's evidence fields.
pub fn record(
    event: &str,
    actor: &str,
    target: &str,
    result: &str,
    code: &str,
    source: &str,
    extra: Option<Map<String, Value>>,
) -> AuditRecord {
    AuditRecord {
        schema: AUDIT_SCHEMA,
        eventid: crate::id::LOG.mint(),
        ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        event: event.to_owned(),
        actor: actor.to_owned(),
        target: target.to_owned(),
        result: result.to_owned(),
        code: code.to_owned(),
        source: source.to_owned(),
        extra: extra.map(redact_extra),
        prev: String::new(),
        hash: String::new(),
    }
}

/// Credential-shaped values never reach the chain, same scrub as the
/// operational log.
fn redact_extra(extra: Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in extra {
        let clean = crate::logging::redact(&value, Some(&key));
        out.insert(key, clean);
    }
    out
}

/// Appends one record to the chain: link against the tail, write, sync.
/// A writer failure is reported to the caller and never raised at the
/// dispatch layer — an action that already succeeded is not undone
/// because the evidence write hiccuped; the refusal is returned so the
/// operator sees it (the tests pin both halves).
pub fn append(data_dir: &Path, mut entry: AuditRecord) -> Result<(), String> {
    let _guard = APPEND
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = audit_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let tail = tail_hash(&path).map_err(|error| error.to_string())?;
    entry.prev = tail;
    entry.seal();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| error.to_string())?;
    writeln!(
        file,
        "{}",
        serde_json::to_string(&entry).map_err(|e| e.to_string())?
    )
    .map_err(|error| error.to_string())?;
    file.sync_data().map_err(|error| error.to_string())
}

/// The last record's hash in the file (or the genesis for a fresh or
/// empty file). An unparsable tail line is skipped backwards — a partial
/// write must not brick the next append.
fn tail_hash(path: &Path) -> Result<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(openbutler_protocol::audit::GENESIS.to_owned());
    };
    for line in text.lines().rev() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_line(line) {
            Some(record) => return Ok(record.hash),
            None => continue,
        }
    }
    Ok(openbutler_protocol::audit::GENESIS.to_owned())
}

/// Fire-and-forget evidence at points that must not fail their caller
/// (login admission, dispatch arms): the action has already happened;
/// a chain write problem goes to stderr instead of changing the answer.
pub fn note(
    data_dir: &Path,
    event: &str,
    actor: &str,
    target: &str,
    result: &str,
    code: &str,
    source: &str,
) {
    if let Err(error) = append(
        data_dir,
        record(event, actor, target, result, code, source, None),
    ) {
        eprintln!("openbutlerd: audit append failed: {error}");
    }
}

/// The query answer's filters (`audit.query`): newest matching records,
/// chronological, bounded.
pub struct Filters<'a> {
    /// How many records to return (host default 20, ceiling 1000).
    pub limit: usize,
    /// Exact `audit.*` event name.
    pub event: Option<&'a str>,
    /// Exact actor (session id, `local`, or a username).
    pub actor: Option<&'a str>,
    /// Exact result: `ok`, `denied`, `failed`.
    pub result: Option<&'a str>,
    /// RFC 3339 lower bound.
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    /// RFC 3339 upper bound.
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}

/// Reads the chain newest-first, filters, and answers chronologically —
/// the last `limit` records that match everything.
pub fn query(data_dir: &Path, filters: &Filters<'_>) -> Vec<Value> {
    let path = audit_path(data_dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut collected: Vec<Value> = Vec::with_capacity(filters.limit);
    for line in text.lines().rev() {
        if collected.len() >= filters.limit {
            break;
        }
        let Some(record) = parse_line(line) else {
            continue;
        };
        if !matches(&record, filters) {
            continue;
        }
        if let Ok(value) = serde_json::to_value(&record) {
            collected.push(value);
        }
    }
    collected.reverse();
    collected
}

/// One record against every filter.
fn matches(record: &AuditRecord, filters: &Filters<'_>) -> bool {
    if let Some(wanted) = filters.event
        && record.event != wanted
    {
        return false;
    }
    if let Some(wanted) = filters.actor
        && record.actor != wanted
    {
        return false;
    }
    if let Some(wanted) = filters.result
        && record.result != wanted
    {
        return false;
    }
    if (filters.since.is_some() || filters.until.is_some())
        && let Some(stamp) = chrono::DateTime::parse_from_rfc3339(&record.ts).ok()
    {
        let stamp = stamp.with_timezone(&chrono::Utc);
        if let Some(since) = filters.since
            && stamp < since
        {
            return false;
        }
        if let Some(until) = filters.until
            && stamp > until
        {
            return false;
        }
        return true;
    }
    filters.since.is_none() && filters.until.is_none()
}

/// The chain's health over the whole file: the tail hash on success, the
/// index of the first line that does not link or does not parse
/// (an unparsable line counts as a gap — a partial write is evidence of
/// exactly that).
pub fn verify(data_dir: &Path) -> Result<String, usize> {
    let path = audit_path(data_dir);
    let text = std::fs::read_to_string(&path).map_err(|_| 0usize)?;
    let mut records: Vec<openbutler_protocol::audit::AuditRecord> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_line(line) {
            Some(record) => records.push(record),
            None => return Err(index),
        }
    }
    walk_chain(&records)
}
