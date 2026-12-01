//! The audit log: append-only, hash-chained, written only by the host.
//!
//! Separate from the operational ring by design decision (2026-11-30):
//! its own tree under `<data>/audit/`, never rotated into the 256 MiB
//! operational budget, never deleted. Retention policy (2026-12-01):
//! evidence is *compacted, never cut* — the active file seals at
//! [`SEGMENT_CAP`] bytes into `<data>/audit/archive/audit-<UTC>.jsonl.gz`,
//! so the chain's disk cost stays bounded by compressed history while the
//! records themselves live as long as the data directory does. The chain
//! links by value, not by file position, so a sealed segment and the fresh
//! active file remain one sequence: [`tail_hash`], [`query`] and [`verify`]
//! all walk every file, oldest archive first.
//!
//! One process-wide lock serializes appends (the pipe and the HTTP door
//! can act at the same moment); each append re-reads the tail hash across
//! the whole chain, seals the record against it, writes one line and
//! `sync_data`s — a crash between writes leaves at worst an unterminated
//! last line, which the reader skips and `verify` reports as a gap if it
//! ever matters, and a crash mid-seal leaves a raw archive the next seal
//! finishes before anything else. The chain check lives in the protocol,
//! so a verifier outside this daemon computes the same hashes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use openbutler_protocol::audit::{AUDIT_SCHEMA, AuditRecord, parse_line, walk_chain};
use serde_json::{Map, Value};

/// Serializes every append in this process.
static APPEND: Mutex<()> = Mutex::new(());

/// The active file's byte size that seals it into the archive. Fixed by
/// policy: retention compacts, it never deletes.
pub const SEGMENT_CAP: u64 = 8 * 1024 * 1024;

/// The audit file inside a data directory.
pub fn audit_path(data_dir: &Path) -> PathBuf {
    data_dir.join("audit").join("audit.jsonl")
}

/// Where sealed segments live, compressed.
fn archive_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("audit").join("archive")
}

/// Every chain file in order: sealed archives oldest first (their names
/// start with a UTC stamp, so name order is time order), then the active
/// file. A raw archive whose gzip twin already exists is a half-finished
/// seal the reader must not count twice.
fn chain_files(data_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(archive_dir(data_dir)) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Some(name) = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            if name.ends_with(".jsonl.gz") {
                files.push(path);
            } else if name.ends_with(".jsonl") {
                let mut gzip = path.clone().into_os_string();
                gzip.push(".gz");
                if !path.with_file_name(&gzip).exists() {
                    files.push(path);
                }
            }
        }
    }
    files.sort();
    let active = audit_path(data_dir);
    if active.exists() {
        files.push(active);
    }
    files
}

/// Reads one chain file: gzip members decompress, plain files pass through.
fn read_chain_file(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let is_gzip = path.extension().is_some_and(|extension| extension == "gz");
    if !is_gzip {
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    use std::io::Read;
    let mut decoder = flate2::read::GzDecoder::new(&bytes[..]);
    let mut text = String::new();
    decoder
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    Ok(text)
}

/// Compresses one raw archive into `<name>.gz` and drops the raw copy.
/// The gzip lands under a temporary name first, so a crash leaves either
/// the raw file or the gzip — never a half-written archive.
fn compress_into(raw: &Path) -> Result<(), String> {
    let bytes = std::fs::read(raw).map_err(|error| error.to_string())?;
    let mut gzip_name = raw.as_os_str().to_os_string();
    gzip_name.push(".gz");
    let gzip_path = raw.with_file_name(&gzip_name);
    let mut temporary = gzip_path.clone().into_os_string();
    temporary.push(".tmp");
    let temporary = raw.with_file_name(&temporary);

    let file = std::fs::File::create(&temporary).map_err(|error| error.to_string())?;
    let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    encoder
        .write_all(&bytes)
        .map_err(|error| error.to_string())?;
    let file = encoder.finish().map_err(|error| error.to_string())?;
    file.sync_data().map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &gzip_path).map_err(|error| error.to_string())?;
    std::fs::remove_file(raw).map_err(|error| error.to_string())
}

/// Compresses any archive a crash left as a raw `.jsonl`: the seal's
/// crash window heals on the very next append, before anything else runs.
fn finish_pending_seals(data_dir: &Path) -> Result<(), String> {
    let dir = archive_dir(data_dir);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(());
    };
    let pending: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".jsonl"))
        })
        .collect();
    for raw in pending {
        compress_into(&raw)?;
    }
    Ok(())
}

/// Seals the active file into the archive: first finish any seal a crash
/// left half-done (a raw archive without a gzip twin), then move the
/// active file out and compress it. The chain continues by value — the
/// next append links against the archived tail.
pub fn seal_segment(data_dir: &Path) -> Result<(), String> {
    let dir = archive_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    finish_pending_seals(data_dir)?;

    let active = audit_path(data_dir);
    if !active.exists() {
        return Ok(());
    }
    let stamp = chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
        .replace(['-', ':'], "");
    let target = dir.join(format!("audit-{stamp}.jsonl"));
    std::fs::rename(&active, &target).map_err(|error| error.to_string())?;
    compress_into(&target)
}

/// One event's evidence as the caller names it: what happened, who asked
/// mechanically (`actor`), which account acted when one signed in (`user`;
/// empty stays absent, so the pipe carries no account id), and how it
/// ended. A bundle instead of eight positional arguments: the fields stay
/// self-describing at every call site.
#[derive(Debug, Clone, Copy)]
pub struct Evidence<'a> {
    /// The catalogued `audit.*` event name.
    pub event: &'a str,
    /// The mechanical requester: `local`, a device session id, or the
    /// attempted username on a denied login.
    pub actor: &'a str,
    /// The `usr-` id behind the actor when a signed-in session acted.
    pub user: &'a str,
    /// What was acted on; empty when nothing specific names it.
    pub target: &'a str,
    /// `ok` | `denied` | `failed`.
    pub result: &'a str,
    /// The refusal or error code; empty when the action ended clean.
    pub code: &'a str,
    /// Which door asked: `pipe` (host identity) or `tcp` (a session).
    pub source: &'a str,
}

/// Builds a record stamped now from one evidence bundle.
pub fn record(evidence: Evidence, extra: Option<Map<String, Value>>) -> AuditRecord {
    AuditRecord {
        schema: AUDIT_SCHEMA,
        eventid: crate::id::LOG.mint(),
        ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        event: evidence.event.to_owned(),
        actor: evidence.actor.to_owned(),
        user: if evidence.user.is_empty() {
            None
        } else {
            Some(evidence.user.to_owned())
        },
        target: evidence.target.to_owned(),
        result: evidence.result.to_owned(),
        code: evidence.code.to_owned(),
        source: evidence.source.to_owned(),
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

/// Appends one record to the chain: link against the tail, write, sync,
/// and seal the active file once it outgrows the segment budget. A writer
/// failure is reported to the caller and never raised at the dispatch
/// layer — an action that already succeeded is not undone because the
/// evidence write hiccuped; the refusal is returned so the operator sees
/// it (the tests pin both halves).
pub fn append(data_dir: &Path, mut entry: AuditRecord) -> Result<(), String> {
    let _guard = APPEND
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    finish_pending_seals(data_dir)?;
    let path = audit_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let tail = tail_hash(data_dir)?;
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
    file.sync_data().map_err(|error| error.to_string())?;

    let size = std::fs::metadata(&path)
        .map_err(|error| error.to_string())?
        .len();
    if size >= SEGMENT_CAP {
        seal_segment(data_dir)?;
    }
    Ok(())
}

/// The last record's hash anywhere in the chain — the archives first
/// (newest archive last), then the active file. An unparsable line is
/// skipped backwards — a partial write must not brick the next append.
/// An archive that cannot be read at all is an error, never a silent
/// restart from genesis: re-linking from zero would fork the chain.
fn tail_hash(data_dir: &Path) -> Result<String, String> {
    for path in chain_files(data_dir).into_iter().rev() {
        let text = read_chain_file(&path)?;
        for line in text.lines().rev() {
            if line.trim().is_empty() {
                continue;
            }
            if let Some(record) = parse_line(line) {
                return Ok(record.hash);
            }
        }
    }
    Ok(openbutler_protocol::audit::GENESIS.to_owned())
}

/// Fire-and-forget evidence at points that must not fail their caller
/// (login admission, dispatch arms): the action has already happened;
/// a chain write problem goes to stderr instead of changing the answer.
pub fn note(data_dir: &Path, evidence: Evidence) {
    if let Err(error) = append(data_dir, record(evidence, None)) {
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

/// Reads the whole chain newest-first — active file, then archives back to
/// the oldest — filters, and answers chronologically: the last `limit`
/// records that match everything.
pub fn query(data_dir: &Path, filters: &Filters<'_>) -> Vec<Value> {
    let mut collected: Vec<Value> = Vec::with_capacity(filters.limit);
    'chain: for path in chain_files(data_dir).into_iter().rev() {
        if collected.len() >= filters.limit {
            break;
        }
        let Ok(text) = read_chain_file(&path) else {
            continue;
        };
        for line in text.lines().rev() {
            if collected.len() >= filters.limit {
                break 'chain;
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

/// The chain's health over every file, oldest archive first: the tail
/// hash on success, the index of the first line that does not link or
/// does not parse (an unparsable line counts as a gap — a partial write
/// is evidence of exactly that). The index runs across files, so a single
/// file behaves exactly as before the archiving existed.
pub fn verify(data_dir: &Path) -> Result<String, usize> {
    let mut records: Vec<openbutler_protocol::audit::AuditRecord> = Vec::new();
    let mut offset = 0usize;
    for path in chain_files(data_dir) {
        let text = match read_chain_file(&path) {
            Ok(text) => text,
            Err(_) => return Err(offset),
        };
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match parse_line(line) {
                Some(record) => records.push(record),
                None => return Err(offset + index),
            }
        }
        offset += text.lines().count();
    }
    walk_chain(&records)
}
