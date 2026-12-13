//! Transport events reach the log: a child that will not start writes a
//! `sidecar.spawn_failed` record through the logger the door was built
//! with — the production diagnosis' gap, pinned where the error is born.
//!
//! The door is built without node at all: `process::spawn` fails on the
//! missing program, which is exactly the path production takes when the
//! bundle is broken.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openbutler_daemon::logging::{Level, Logger, log_path};
use openbutler_daemon::sidecar::{DoorConfig, SidecarDoor};
use openbutler_protocol::eventlog::LogRecord;

fn broken_config() -> DoorConfig {
    DoorConfig {
        node_program: PathBuf::from("openbutler-test-missing-node"),
        node_args: Vec::new(),
        script: PathBuf::from("entry.mjs"),
        mode: String::new(),
        providers: None,
        log_file: None,
        env: Vec::new(),
        spawn_timeout: Duration::from_secs(5),
        idle_kill: Duration::from_secs(3600),
        queue_max_wait: Duration::from_millis(2500),
        first_event_timeout: Duration::from_secs(900),
        inter_event_timeout: Duration::from_secs(900),
        concurrency: 4,
        line_cap: 64 * 1024,
    }
}

#[tokio::test]
async fn a_child_that_will_not_start_lands_in_the_log() {
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&captured);
    let logger = Logger::with_sink(Level::Debug, move |line| {
        sink_lines.lock().unwrap().push(line.to_owned());
    });

    let error = SidecarDoor::spawn(broken_config(), logger)
        .await
        .expect_err("the missing program must refuse");
    assert!(
        error.to_string().contains("openbutler-test-missing-node"),
        "{error}"
    );

    let lines = captured.lock().unwrap();
    assert_eq!(lines.len(), 1, "exactly one record: {lines:?}");
    let record: LogRecord = serde_json::from_str(&lines[0]).expect("typed record");
    assert_eq!(record.event, "sidecar.spawn_failed");
    assert_eq!(record.category, "sidecar");
    assert_eq!(record.level, openbutler_daemon::logging::Level::Error);
    assert_eq!(record.code, "SpawnFailed");
    assert!(
        record.description.contains("openbutler-test-missing-node"),
        "the child's own words: {}",
        record.description
    );
    assert!(record.eventid.starts_with("log-"));
}

/// The log path exists for the data-directory contract test: the file
/// the writer segment belongs to.
#[test]
fn the_ring_lives_under_the_data_directory() {
    let dir = std::env::temp_dir().join(format!("ob-ringpath-{}", std::process::id()));
    let path = log_path(&dir);
    assert!(path.ends_with("logs/openbutler.log") || path.ends_with("logs\\openbutler.log"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_spawn_records_its_cold_start_time() {
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&captured);
    let logger = Logger::with_sink(Level::Debug, move |line| {
        sink_lines.lock().unwrap().push(line.to_owned());
    });
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake-sidecar.mjs");
    let config = DoorConfig {
        node_program: PathBuf::from("node"),
        node_args: Vec::new(),
        script,
        mode: "ok".to_owned(),
        providers: Some(vec!["ok".to_owned()]),
        log_file: None,
        env: Vec::new(),
        spawn_timeout: Duration::from_secs(5),
        idle_kill: Duration::from_secs(3600),
        queue_max_wait: Duration::from_millis(2500),
        first_event_timeout: Duration::from_secs(10),
        inter_event_timeout: Duration::from_secs(30),
        concurrency: 4,
        line_cap: 64 * 1024,
    };
    let (door, _ready) = SidecarDoor::spawn(config, logger)
        .await
        .expect("the fake sidecar starts");
    door.shutdown().await;

    let lines = captured.lock().unwrap();
    let spawned: Vec<LogRecord> = lines
        .iter()
        .filter_map(|line| serde_json::from_str::<LogRecord>(line).ok())
        .filter(|record| record.event == "sidecar.spawned")
        .collect();
    assert_eq!(spawned.len(), 1, "one spawn record: {lines:?}");
    let startup_ms = spawned[0]
        .extra
        .as_ref()
        .and_then(|extra| extra.get("startup_ms"))
        .and_then(serde_json::Value::as_u64)
        .expect("the spawn record carries its cold-start duration");
    assert!(startup_ms > 0, "measured, not assumed: {startup_ms}");
}
