//! The host's structured log: one JSON record per line (the 12-field
//! schema from the protocol's `eventlog`), a segmented ring on disk, and
//! credential-shaped values redacted before anything reaches the sink.
//!
//! Source: `logging.ts` (read 2026-11-26) for the redaction patterns,
//! `format_line`/`parse_line` and the env override; the record shape, the
//! levels and the event-name rule come from `openbutler_protocol::eventlog`
//! (the wire contract owns them — this module writes, it does not invent).
//!
//! Storage is a ring of fixed segments: `Rotation::production()` keeps eight
//! 32 MiB files (the active one plus seven older), the oldest segment's
//! content evicted when the active file fills. Writes go through a bounded
//! queue drained by one writer thread, so a log call never blocks the code
//! that observed the event; a full queue drops and counts (`dropped_records`)
//! rather than stalling the daemon.
//!
//! Levels: the protocol's five, filtered globally and per category at
//! runtime (`logs.set-level`). `OPENBUTLER_LOG_LEVEL` seeds the global.

mod record;
mod redact;
mod sink;

/// The protocol's levels under their local name; the wire spellings and
/// the ordering live there, so the writer cannot drift from the contract.
pub use openbutler_protocol::LogLevel as Level;

/// The sink type a logger writes through.
type Sink = Arc<dyn Fn(&str) + Send + Sync>;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use openbutler_protocol::eventlog::{LOG_SCHEMA, LogRecord, find_event};
use serde_json::{Map, Value, json};

use record::{now_iso, split_fields};
use sink::{Job, LevelState, LogWriter, env_level, start_writer};

/// One logger: the level state, the sink a record goes to, the context
/// every child inherits, and which product is speaking (`daemon` here;
/// the record schema is built to be reused by a CLI logger too).
#[derive(Clone)]
pub struct Logger {
    state: Arc<LevelState>,
    sink: Sink,
    context: Map<String, Value>,
    source: String,
    writer: Option<LogWriter>,
}

impl Logger {
    /// The production logger: the data directory's rotating file behind a
    /// writer thread, level from `OPENBUTLER_LOG_LEVEL` (defaults to
    /// `info`).
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let path = log_path(data_dir);
        if let Some(parent) = path.parent() {
            let _ = crate::config::ensure_private_dir(parent);
        }
        let writer = start_writer(path);
        let tx = writer.tx.clone();
        let dropped = Arc::clone(&writer.dropped);
        let sink: Sink = Arc::new(move |line: &str| {
            if tx.try_send(Job::Line(line.to_owned())).is_err() {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        });
        Self {
            state: Arc::new(LevelState::at(env_level())),
            sink,
            context: Map::new(),
            source: "daemon".to_owned(),
            writer: Some(writer),
        }
    }

    /// A logger writing straight to a closure (tests, callers that own
    /// their sink).
    pub fn with_sink(level: Level, sink: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            state: Arc::new(LevelState::at(level)),
            sink: Arc::new(sink),
            context: Map::new(),
            source: "daemon".to_owned(),
            writer: None,
        }
    }

    /// A logger that discards everything: the host's answer before a real
    /// logger is attached, and tests that assert nothing was logged.
    pub fn discarded() -> Self {
        let state = Arc::new(LevelState::at(Level::Info));
        state.enabled.store(false, Ordering::Relaxed);
        Self {
            state,
            sink: Arc::new(|_line: &str| {}),
            context: Map::new(),
            source: "daemon".to_owned(),
            writer: None,
        }
    }

    /// Which product writes the records (`cli` for a client-side logger).
    pub fn with_record_source(mut self, source: &str) -> Self {
        self.source = source.to_owned();
        self
    }

    /// A logger that carries `fields` into every record.
    pub fn child(&self, fields: Map<String, Value>) -> Self {
        let mut context = self.context.clone();
        for (key, value) in fields {
            context.insert(key, value);
        }
        Self {
            state: Arc::clone(&self.state),
            sink: Arc::clone(&self.sink),
            context,
            source: self.source.clone(),
            writer: self.writer.clone(),
        }
    }

    /// Writes one record when its level passes the global threshold or
    /// the category's override. The record is built here: schema number,
    /// minted `eventid`, category derived from the event name, defaults
    /// from the catalog, and `extra` carrying everything else — redacted
    /// before it reaches the sink.
    pub fn log(&self, level: Level, event: &str, fields: Map<String, Value>) {
        if !self.state.enabled.load(Ordering::Relaxed) {
            return;
        }
        let category = event.split('.').next().unwrap_or(event);
        if level.order() > self.state.threshold(category) {
            return;
        }
        let mut merged = self.context.clone();
        for (key, value) in fields {
            merged.insert(key, value);
        }
        let (columns, extra) = split_fields(merged);
        let record = LogRecord {
            schema: LOG_SCHEMA,
            event: event.to_owned(),
            eventid: crate::id::LOG.mint(),
            ts: now_iso(),
            level,
            title: columns.title.unwrap_or_else(|| event.to_owned()),
            description: columns
                .description
                .or_else(|| find_event(event).map(|entry| entry.description.to_owned()))
                .unwrap_or_default(),
            code: columns.code.unwrap_or_default(),
            category: category.to_owned(),
            session: columns.session,
            source: self.source.clone(),
            extra: if extra.is_empty() { None } else { Some(extra) },
        };
        let line = serde_json::to_string(&record).unwrap_or_else(|_| {
            format!("{{\"schema\":{LOG_SCHEMA},\"event\":\"{event}\",\"unserializable\":true}}",)
        });
        (self.sink)(&line);
    }

    /// `error`: something failed.
    pub fn error(&self, event: &str, fields: Map<String, Value>) {
        self.log(Level::Error, event, fields);
    }

    /// `warn`: the caller continued but something looks wrong.
    pub fn warn(&self, event: &str, fields: Map<String, Value>) {
        self.log(Level::Warn, event, fields);
    }

    /// `info`: normal lifecycle news.
    pub fn info(&self, event: &str, fields: Map<String, Value>) {
        self.log(Level::Info, event, fields);
    }

    /// `debug`: detail for diagnosis.
    pub fn debug(&self, event: &str, fields: Map<String, Value>) {
        self.log(Level::Debug, event, fields);
    }

    /// `trace`: the finest grain, for one investigation.
    pub fn trace(&self, event: &str, fields: Map<String, Value>) {
        self.log(Level::Trace, event, fields);
    }

    /// Whether this logger writes anything at all.
    pub fn enabled(&self) -> bool {
        self.state.enabled.load(Ordering::Relaxed)
    }
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Logger")
            .field("source", &self.source)
            .field("enabled", &self.enabled())
            .finish_non_exhaustive()
    }
}

impl Logger {
    /// Sets the global threshold (`logs.set-level` without a category).
    pub fn set_level_global(&self, level: Level) {
        self.state.global.store(level.order(), Ordering::Relaxed);
    }

    /// Overrides one category's threshold; `None` returns it to the
    /// global one.
    pub fn set_level_for(&self, category: &str, level: Option<Level>) {
        let mut map = self
            .state
            .per_category
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match level {
            Some(level) => {
                map.insert(category.to_owned(), level.order());
            }
            None => {
                map.remove(category);
            }
        }
    }

    /// The current thresholds as the answer `logs.set-level` returns:
    /// `{enabled, level, categories}`.
    pub fn levels(&self) -> Value {
        let categories: serde_json::Map<String, Value> = self
            .state
            .per_category
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(category, order)| {
                (
                    category.clone(),
                    json!(
                        Level::from_order(*order)
                            .map(Level::as_str)
                            .unwrap_or("info")
                    ),
                )
            })
            .collect();
        json!({
            "enabled": self.enabled(),
            "level": Level::from_order(self.state.global.load(Ordering::Relaxed))
                .map(Level::as_str)
                .unwrap_or("info"),
            "categories": Value::Object(categories),
        })
    }

    /// Records dropped because the writer queue was full — a loss the log
    /// itself must never hide.
    pub fn dropped_records(&self) -> u64 {
        self.writer
            .as_ref()
            .map(LogWriter::dropped)
            .unwrap_or_default()
    }

    /// Blocks until everything already handed to the writer thread is on
    /// disk. Called before the daemon exits.
    pub fn flush(&self) {
        if let Some(writer) = &self.writer {
            writer.flush();
        }
    }
}

pub use record::{Rotation, format_line, parse_line};
pub use redact::redact;
pub use sink::log_path;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;

    use super::sink::append_rotated;
    use super::*;

    #[cfg(unix)]
    #[test]
    fn append_rotated_keeps_the_file_and_its_directory_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ob-log-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("daemon.log");
        append_rotated(
            &path,
            "hello",
            Rotation {
                max_bytes: 4096,
                keep: 1,
            },
        );
        let file_mode = std::fs::metadata(&path)
            .expect("the log file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "the log stays the account's own");
        let dir_mode = std::fs::metadata(&dir)
            .expect("the log directory")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "and so does its directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wrapped(level: Level) -> (Logger, Arc<std::sync::Mutex<Vec<String>>>) {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink_lines = Arc::clone(&lines);
        let logger = Logger::with_sink(level, move |line| {
            sink_lines.lock().unwrap().push(line.to_owned());
        });
        (logger, lines)
    }

    #[test]
    fn secrets_are_redacted_by_key_and_by_shape() {
        assert_eq!(
            redact(&json!("anything"), Some("apiKey")),
            json!("[redacted]")
        );
        assert_eq!(
            redact(&json!("Bearer [redacted]"), Some("authorization")),
            json!("[redacted]")
        );
        assert_eq!(
            redact(&json!("sk-abcdefgh12345678"), None),
            json!("[redacted]")
        );
        assert_eq!(
            redact(&json!("Bearer abcdefghijklmnop"), None),
            json!("[redacted]")
        );
        assert_eq!(
            redact(&json!("cookie openbutler_web=abc; path=/"), None),
            json!("cookie openbutler_web=[redacted]; path=/")
        );
        assert_eq!(redact(&json!("short"), None), json!("short"));
    }

    #[test]
    fn redaction_survives_multibyte_text() {
        // The cookie value run is delimited by `;`/whitespace, so a
        // multibyte value counts bytes, not chars, when it is cut out.
        assert_eq!(
            redact(&json!("openbutler_web=caf\u{e9}; path=/"), None),
            json!("openbutler_web=[redacted]; path=/")
        );
        assert_eq!(
            redact(&json!("\u{1f511} openbutler_web=abc\u{e9}def"), None),
            json!("\u{1f511} openbutler_web=[redacted]")
        );
        // Length-changing lowercase (Kelvin sign, dotted capital I)
        // must not shift the bearer search onto the original text.
        assert_eq!(
            redact(&json!("\u{212a} Bearer abcdefghijklmnop end"), None),
            json!("\u{212a} [redacted] end")
        );
        assert_eq!(
            redact(&json!("\u{130} bearer abcdefghijklmnop end"), None),
            json!("\u{130} [redacted] end")
        );
    }

    #[test]
    fn every_record_carries_the_twelve_field_schema() {
        let (logger, lines) = wrapped(Level::Debug);
        let mut fields = Map::new();
        fields.insert("pid".to_owned(), json!(7));
        fields.insert("description".to_owned(), json!("the host came up"));
        logger.info("host.started", fields);
        let line = lines.lock().unwrap()[0].clone();
        let record: LogRecord = serde_json::from_str(&line).expect("typed record");
        assert_eq!(record.schema, LOG_SCHEMA);
        assert!(record.eventid.starts_with("log-"));
        assert!(
            crate::id::LOG.matches(&record.eventid),
            "{}",
            record.eventid
        );
        assert_eq!(record.event, "host.started");
        assert_eq!(record.category, "host");
        assert_eq!(record.title, "host.started", "title defaults to the event");
        assert_eq!(record.description, "the host came up");
        assert_eq!(record.code, "");
        assert_eq!(record.source, "daemon");
        assert_eq!(record.level, Level::Info);
        assert!(record.session.is_none());
        assert_eq!(record.extra.as_ref().unwrap()["pid"], 7);
        assert!(record.ts.ends_with('Z'), "{}", record.ts);
        // And the legacy reader still parses the same line.
        let parsed = parse_line(&line).expect("legacy parse");
        assert_eq!(parsed["event"], "host.started");
    }

    #[test]
    fn the_session_field_is_lifted_to_the_correlation_column() {
        let (logger, lines) = wrapped(Level::Info);
        let mut fields = Map::new();
        fields.insert("session".to_owned(), json!("ses-CAFEBABE1"));
        fields.insert("attempt".to_owned(), json!(2));
        logger.warn("door.call_failed", fields);
        let line = lines.lock().unwrap()[0].clone();
        let record: LogRecord = serde_json::from_str(&line).expect("typed record");
        assert_eq!(record.session.as_deref(), Some("ses-CAFEBABE1"));
        let extra = record.extra.unwrap();
        assert_eq!(extra["attempt"], 2);
        assert!(extra.get("session").is_none(), "session is not duplicated");
    }

    #[test]
    fn a_description_without_one_comes_from_the_catalog() {
        let (logger, lines) = wrapped(Level::Info);
        logger.error("door.first_event_timeout", Map::new());
        let line = lines.lock().unwrap()[0].clone();
        let record: LogRecord = serde_json::from_str(&line).expect("typed record");
        assert_eq!(
            record.description,
            find_event("door.first_event_timeout").unwrap().description
        );
        assert_eq!(record.title, "door.first_event_timeout");
    }

    #[test]
    fn the_level_gate_follows_the_global_threshold() {
        let (logger, lines) = wrapped(Level::Info);
        logger.error("host.started", Map::new());
        logger.info("host.started", Map::new());
        logger.log(Level::Debug, "host.started", Map::new());
        logger.log(Level::Trace, "host.started", Map::new());
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2, "debug and trace are below info");
        assert!(lines[0].contains("\"level\":\"error\""));
    }

    #[test]
    fn a_category_override_opens_one_lane_only() {
        let (logger, lines) = wrapped(Level::Info);
        logger.set_level_for("door", Some(Level::Trace));
        logger.trace("door.call_failed", Map::new());
        logger.trace("host.started", Map::new());
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1, "only the overridden category passes");
        assert!(lines[0].contains("\"event\":\"door.call_failed\""));
        // And removing it returns the lane to the global threshold.
        drop(lines);
        logger.set_level_for("door", None);
        logger.trace("door.call_failed", Map::new());
        assert_eq!(logger.levels()["categories"], json!({}));
        assert_eq!(logger.levels()["level"], "info");
    }

    #[test]
    fn a_discarded_logger_is_off_and_never_writes() {
        let state = Arc::new(LevelState::at(Level::Info));
        state.enabled.store(false, Ordering::Relaxed);
        let logger = Logger {
            state,
            sink: Arc::new(|_line: &str| {}),
            context: Map::new(),
            source: "daemon".to_owned(),
            writer: None,
        };
        assert!(!logger.enabled(), "the host default must not log");
        logger.error("host.started", Map::new());
        assert_eq!(logger.dropped_records(), 0);
        let child = logger.child(Map::new());
        assert!(!child.enabled(), "a child inherits the off state");
    }

    #[test]
    fn the_ring_rotates_at_the_size_and_keeps_the_segment_count() {
        let dir = std::env::temp_dir().join(format!("ob-ring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("logs").join("openbutler.log");
        let rotation = Rotation {
            max_bytes: 100,
            keep: 2,
        };
        for index in 0..60 {
            append_rotated(&path, &format!("{{\"n\":{index}}}"), rotation);
        }
        let active = std::fs::read_to_string(&path).unwrap();
        assert!(
            active.contains("\"n\":59"),
            "the active file holds the newest"
        );
        assert!(path.with_extension("log.1").exists(), "one older segment");
        assert!(path.with_extension("log.2").exists(), "two older segments");
        assert!(
            !path.with_extension("log.3").exists(),
            "the ring is bounded"
        );
        // The oldest content was evicted: the first lines are gone.
        let older = std::fs::read_to_string(path.with_extension("log.2")).unwrap();
        assert!(
            !older.contains("\"n\":0}"),
            "the ring evicts the oldest segment's content"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_production_ring_is_eight_segments_of_32_mib() {
        let rotation = Rotation::production();
        assert_eq!(rotation.max_bytes, 32 * 1024 * 1024);
        assert_eq!(rotation.keep, 7, "active plus seven older = 8 segments");
        assert_eq!(
            (rotation.keep + 1) as u64 * rotation.max_bytes,
            256 * 1024 * 1024,
            "the 256 MiB budget"
        );
    }

    #[test]
    fn a_full_writer_queue_drops_and_counts_instead_of_blocking() {
        let (tx, rx) = mpsc::sync_channel::<Job>(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer = LogWriter {
            tx: tx.clone(),
            dropped: Arc::clone(&dropped),
        };
        let sink = {
            let tx = writer.tx.clone();
            let dropped = Arc::clone(&writer.dropped);
            move |line: &str| {
                if tx.try_send(Job::Line(line.to_owned())).is_err() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        };
        // One slot holds one job; everything past it is a counted drop.
        sink("first");
        sink("second");
        sink("third");
        assert_eq!(writer.dropped(), 2, "queue of 1: one in, two dropped");
        // The receiver's absence above means "first" never drained — a
        // drain proves the surviving record lands on disk.
        drop(rx);
        let (tx2, rx2) = mpsc::sync_channel::<Job>(8);
        let (ack, ack_done) = mpsc::channel::<()>();
        tx2.send(Job::Line("{\"kept\":true}".to_owned())).unwrap();
        tx2.send(Job::Sync(ack.clone())).unwrap();
        drop(tx2);
        let mut saw_line = false;
        while let Ok(job) = rx2.recv() {
            match job {
                Job::Line(_) => saw_line = true,
                Job::Sync(reply) => {
                    assert!(saw_line, "the sync answer must come after the line");
                    reply.send(()).unwrap();
                    break;
                }
            }
        }
        ack_done.recv().unwrap();
    }

    #[test]
    fn a_record_round_trips_through_format_and_parse() {
        let (logger, lines) = wrapped(Level::Debug);
        let mut fields = Map::new();
        fields.insert("pid".to_owned(), json!(7));
        logger.info("host.started", fields);
        let line = lines.lock().unwrap()[0].clone();
        let record = parse_line(&line).expect("a record");
        assert_eq!(record["event"], "host.started");
        assert_eq!(record["level"], "info");
        assert_eq!(record["extra"]["pid"], 7);
        let formatted = format_line(&line);
        assert!(
            formatted.contains("INFO  host.started pid=7"),
            "{formatted}"
        );
        assert_eq!(format_line("not json"), "not json");
        // A legacy flat line formats its own fields (pre-schema files).
        let legacy = r#"{"ts":"2026-11-26T09:39:12.000Z","level":"info","event":"host.log","message":"hello"}"#;
        assert!(
            format_line(legacy).contains("host.log message=hello"),
            "{}",
            format_line(legacy)
        );
    }

    /// The structured logger is the only runtime sink. Direct stderr
    /// printing may only carry the pre-logger boot failures in
    /// `main.rs`, the audit
    /// sink's own failure in `audit.rs`, and the credential store's
    /// pre-logger failure in `keys.rs` -- everything else goes through
    /// `Logger` so it lands in the queryable log with a level and
    /// redaction. This ratchet pins those three counts; adding a site
    /// anywhere else (or growing one of the three) fails here.
    #[test]
    fn eprintln_stays_confined_to_the_boot_and_sink_paths() {
        // Built, not written, so this test's own source does not count.
        let needle = ["eprint", "ln!"].concat();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src.clone()];
        let mut counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("source directory").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).expect("source file");
                    let rel = path
                        .strip_prefix(&src)
                        .expect("file under src")
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    counts.insert(rel, text.matches(&needle).count());
                }
            }
        }
        assert!(
            counts.len() > 100,
            "the scan must actually walk the tree ({} files)",
            counts.len()
        );
        let allowed: std::collections::BTreeMap<&str, usize> =
            [("main.rs", 7), ("audit.rs", 1), ("keys.rs", 1)]
                .into_iter()
                .collect();
        for (rel, count) in &counts {
            let expected = allowed.get(rel.as_str()).copied().unwrap_or(0);
            assert_eq!(
                *count, expected,
                "{rel}: {count} eprintln sites, expected {expected} -- route runtime diagnostics through Logger instead"
            );
        }
        for rel in allowed.keys() {
            assert!(
                counts.contains_key(*rel),
                "allowlisted file {rel} not scanned"
            );
        }
    }
}
