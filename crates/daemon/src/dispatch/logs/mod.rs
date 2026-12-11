//! `logs.query` and `logs.set-level`: the log system's read and control
//! surfaces, served where the data lives.
//!
//! `logs.tail` moved the file read into the host after the legacy CLI
//! opened it from the client process; these two extend the same rule to
//! the query surface. The host owns the segmented ring, the host filters
//! it, and a client — terminal CLI today, a community client tomorrow —
//! receives parsed records over the protocol and renders them. A client
//! never opens the file, never learns its path and never decides what a
//! record means.
//!
//! `logs.set-level` is the runtime half of the same ownership: thresholds
//! are host state, changed through the dispatch under the admin account,
//! answered with the resulting `{enabled, level, categories}` snapshot so
//! the caller shows what the daemon actually applied.
//!
//! The query reads the ring newest-first (active file, then `.1` … `.N`)
//! and stops as soon as `limit` matches are collected — asking for the
//! last 20 records costs the last 20 records, not the ring's 256 MiB.

pub mod tail;

use std::path::Path;

use chrono::{DateTime, Utc};
use openbutler_protocol::DaemonRequest;
use serde_json::{Map, Value, json};

use super::Host;
use crate::logging::{Rotation, log_path};

const LEVEL_REFUSAL: &str = "level must be error, warn, info, debug, or trace.";
const ORDER_REFUSAL: &str = "order must be newest or oldest.";

/// One validated filter set for a query.
struct Filters {
    limit: usize,
    event: Option<String>,
    session: Option<String>,
    level: Option<String>,
    code: Option<String>,
    category: Option<String>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    /// `order: "oldest"` walks the window the other way; the default
    /// answers newest first.
    oldest: bool,
}

/// `logs.query`: `{limit?, event?, session?, level?, code?, category?,
/// since?, until?, order?}` → `{"records": [ … ]}`, newest first by
/// default (`order: "oldest"` answers oldest first - it walks the ring
/// from the oldest segment and the oldest line, so the `limit` window
/// itself is the oldest matching records), the `limit` records that
/// match every filter. A bare request is the newest 20.
pub fn query(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let filters = parse_filters(request)?;
    let mut collected: Vec<Map<String, Value>> = Vec::with_capacity(filters.limit);
    let active = log_path(data_dir);
    let segments = Rotation::production().keep;
    'ring: for step in 0..=segments {
        // The active file is the newest segment; oldest-first starts at
        // the far end of the rotation instead.
        let index = if filters.oldest {
            segments - step
        } else {
            step
        };
        let path = if index == 0 {
            active.clone()
        } else {
            Path::new(&format!("{}.{}", active.display(), index)).to_path_buf()
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        // A line appended lands at the bottom, so walking from the top of
        // a segment is oldest-first and walking up is newest-first; the
        // limit must cut on the requested side of the ring.
        let lines: Box<dyn Iterator<Item = &str>> = if filters.oldest {
            Box::new(text.lines())
        } else {
            Box::new(text.lines().rev())
        };
        for line in lines {
            if collected.len() >= filters.limit {
                break 'ring;
            }
            let Some(record) = crate::logging::parse_line(line) else {
                continue;
            };
            if matches(&record, &filters) {
                collected.push(record);
            }
        }
    }
    Ok(json!({
        "records": collected
            .into_iter()
            .map(Value::Object)
            .collect::<Vec<_>>(),
    }))
}

/// `logs.set-level`: `{level, category?}` → the thresholds the host now
/// applies. `{category, level: null}` returns that category to the
/// global threshold.
pub fn set_level(host: &Host, request: &DaemonRequest) -> Result<Value, String> {
    let logger = host.logger();
    if !logger.enabled() {
        return Err("The log writer is not running.".to_owned());
    }
    let payload: openbutler_protocol::payloads::observability::LogsSetLevelPayload =
        request.parse().map_err(|error| error.to_string())?;
    let category = payload.category;
    let level = payload.level;
    match (category, level) {
        (None, Some(level)) => logger.set_level_global(level),
        (Some(category), Some(level)) => logger.set_level_for(&category, Some(level)),
        (Some(category), None) => logger.set_level_for(&category, None),
        (None, None) => return Err(LEVEL_REFUSAL.to_owned()),
    }
    Ok(logger.levels())
}

/// Validates the whole filter set before any file is opened.
fn parse_filters(request: &DaemonRequest) -> Result<Filters, String> {
    let payload: openbutler_protocol::payloads::observability::LogsQueryPayload =
        request.parse().map_err(|error| error.to_string())?;
    let limit = payload.limit;
    let event = payload.event;
    let session = payload.session;
    let code = payload.code;
    let category = payload.category;
    let level = payload.level.map(|level| level.as_str().to_owned());
    let since = timestamp_filter(request, "since")?;
    let until = timestamp_filter(request, "until")?;
    let oldest = match request.get("order") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) if text == "oldest" => true,
        Some(Value::String(text)) if text == "newest" => false,
        Some(_) => return Err(ORDER_REFUSAL.to_owned()),
    };
    Ok(Filters {
        limit: limit as usize,
        event,
        session,
        level,
        code,
        category,
        since,
        until,
        oldest,
    })
}

/// One optional RFC 3339 boundary (`since`/`until`).
fn timestamp_filter(request: &DaemonRequest, name: &str) -> Result<Option<DateTime<Utc>>, String> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => chrono::DateTime::parse_from_rfc3339(text)
            .map(|stamp| Some(stamp.with_timezone(&Utc)))
            .map_err(|_| format!("{name} must be an RFC 3339 timestamp.")),
        Some(_) => Err(format!("{name} must be an RFC 3339 timestamp.")),
    }
}

/// Whether one record survives every filter.
fn matches(record: &Map<String, Value>, filters: &Filters) -> bool {
    if let Some(wanted) = &filters.event
        && record.get("event").and_then(Value::as_str) != Some(wanted.as_str())
    {
        return false;
    }
    if let Some(wanted) = &filters.session
        && record.get("session").and_then(Value::as_str) != Some(wanted.as_str())
    {
        return false;
    }
    if let Some(wanted) = &filters.level
        && record.get("level").and_then(Value::as_str) != Some(wanted.as_str())
    {
        return false;
    }
    if let Some(wanted) = &filters.code
        && record.get("code").and_then(Value::as_str) != Some(wanted.as_str())
    {
        return false;
    }
    if let Some(wanted) = &filters.category
        && record.get("category").and_then(Value::as_str) != Some(wanted.as_str())
    {
        return false;
    }
    if (filters.since.is_some() || filters.until.is_some())
        && let Some(stamp) = record
            .get("ts")
            .and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|stamp| stamp.with_timezone(&Utc))
    {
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
    // A time window was asked for and the record's stamp could not be
    // read: it cannot prove it is inside the window, so it is not.
    filters.since.is_none() && filters.until.is_none()
}
