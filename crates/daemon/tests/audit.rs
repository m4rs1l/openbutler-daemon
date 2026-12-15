//! The audit chain at the dispatch surface: an admin action leaves
//! evidence, refusals leave evidence, and the chain answers queries only
//! while it still links.
//!
//! The three promises: append-only growth with a verifiable chain (a
//! tampered middle line is detected), `audit.query` filters the newest
//! matching records, and every record carries who (`actor`), where
//! (`source`), and how it ended (`result`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::audit;
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

fn request(action: &str) -> DaemonRequest {
    DaemonRequest::new("t-1", action)
}

fn answer(response: DaemonResponse) -> Value {
    match response {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got: {error}"),
    }
}

fn refusal(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

fn sample(event: &str, actor: &str, result: &str) -> openbutler_protocol::AuditRecord {
    audit::record(
        audit::Evidence {
            event,
            actor,
            user: "",
            target: "provider-a",
            result,
            code: "",
            source: "pipe",
        },
        None,
    )
}

#[test]
fn the_chain_grows_links_and_a_tampered_line_is_caught() {
    let dir = temp_data_dir("audit-chain");
    for (event, result) in [
        ("audit.login", "ok"),
        ("audit.key_changed", "ok"),
        ("audit.backup_taken", "failed"),
    ] {
        audit::append(&dir, sample(event, "local", result)).expect("appends");
    }
    let tail = audit::verify(&dir).expect("three linked records verify");
    assert_eq!(tail.len(), 64);

    // Edit one fact in the middle: every hash after it must fail.
    let path = audit::audit_path(&dir);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines[1] = lines[1].replace("\"ok\"", "\"denied\"");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let broken = audit::verify(&dir).expect_err("the edit must be caught");
    assert_eq!(broken, 1, "the first record that no longer links");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sealed_segments_keep_one_chain_across_files() {
    let dir = temp_data_dir("audit-seal");
    for index in 0..3 {
        audit::append(&dir, sample("audit.pruned", &format!("a{index}"), "ok")).expect("appends");
    }

    audit::seal_segment(&dir).expect("the seal completes");

    // The active file is gone; the archive is one compressed file.
    assert!(
        !audit::audit_path(&dir).exists(),
        "the active file moved out"
    );
    let archives: Vec<_> = std::fs::read_dir(dir.join("audit").join("archive"))
        .expect("archive dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(archives.len(), 1, "{archives:?}");
    assert!(archives[0].ends_with(".jsonl.gz"), "{archives:?}");

    // The chain continues into a fresh active file, and the whole history
    // still verifies and answers as one sequence.
    for index in 3..6 {
        audit::append(&dir, sample("audit.pruned", &format!("a{index}"), "ok"))
            .expect("appends after the seal");
    }
    audit::verify(&dir).expect("the chain verifies across the archive and the active file");

    let records = audit::query(
        &dir,
        &audit::Filters {
            limit: 20,
            event: None,
            actor: None,
            result: None,
            since: None,
            until: None,
        },
    );
    assert_eq!(records.len(), 6, "all six records, both files");
    assert_eq!(records[0]["actor"], "a0", "oldest first");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_tampered_archive_line_is_still_caught() {
    let dir = temp_data_dir("audit-tampered-archive");
    audit::append(&dir, sample("audit.pruned", "one", "ok")).expect("append");
    audit::append(&dir, sample("audit.pruned", "two", "ok")).expect("append");
    audit::seal_segment(&dir).expect("seal");
    audit::append(&dir, sample("audit.pruned", "three", "ok")).expect("append");

    // Rewrite the first archived record's result inside the gzip file: the
    // next record no longer links to it.
    let archive = std::fs::read_dir(dir.join("audit").join("archive"))
        .expect("archive dir")
        .filter_map(|entry| entry.ok())
        .find(|entry| entry.file_name().to_string_lossy().ends_with(".jsonl.gz"))
        .expect("one archive");
    let raw = {
        use std::io::Read;
        let file = std::fs::File::open(archive.path()).expect("open archive");
        let mut decoder = flate2::read::GzDecoder::new(file);
        let mut text = String::new();
        decoder.read_to_string(&mut text).expect("decompress");
        text
    };
    let tampered = raw.replacen("\"ok\"", "\"denied\"", 1);
    assert_ne!(tampered, raw, "the edit landed");
    {
        use std::io::Write;
        let file = std::fs::File::create(archive.path()).expect("rewrite archive");
        let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        encoder.write_all(tampered.as_bytes()).expect("recompress");
        encoder.finish().expect("finish gzip");
    }

    // The record the edit touched fails its own hash first: the chain
    // flags the doctored line itself, at index 0 of the archive.
    let broken = audit::verify(&dir).expect_err("the archived edit is caught");
    assert_eq!(broken, 0, "the doctored archived record is the first fault");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_half_finished_seal_finishes_itself() {
    let dir = temp_data_dir("audit-half-seal");
    audit::append(&dir, sample("audit.pruned", "one", "ok")).expect("append");
    audit::append(&dir, sample("audit.pruned", "two", "ok")).expect("append");

    // The crash window: the active file was moved into the archive but the
    // compression never ran.
    let archive_dir = dir.join("audit").join("archive");
    std::fs::create_dir_all(&archive_dir).expect("archive dir");
    let pending = archive_dir.join("audit-20261201T000000Z-pending.jsonl");
    std::fs::rename(audit::audit_path(&dir), &pending).expect("move the active file");

    audit::append(&dir, sample("audit.pruned", "three", "ok"))
        .expect("the next append survives the crash window");

    // The pending raw file was compressed on the way, the chain covers it,
    // and nothing is double-counted.
    assert!(!pending.exists(), "the raw pending archive was finished");
    let archives: Vec<_> = std::fs::read_dir(&archive_dir)
        .expect("archive dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(archives.len(), 1, "{archives:?}");
    assert!(archives[0].ends_with(".jsonl.gz"), "{archives:?}");

    audit::verify(&dir).expect("one chain over the finished archive and the active file");
    let records = audit::query(
        &dir,
        &audit::Filters {
            limit: 20,
            event: None,
            actor: None,
            result: None,
            since: None,
            until: None,
        },
    );
    assert_eq!(records.len(), 3, "no duplication: {records:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn query_answers_the_newest_matching_records() {
    let dir = temp_data_dir("audit-query");
    for (event, result) in [
        ("audit.login", "ok"),
        ("audit.login", "denied"),
        ("audit.pruned", "ok"),
        ("audit.login", "denied"),
    ] {
        audit::append(&dir, sample(event, "dev-TESTDEVICE", result)).expect("appends");
    }

    let records = audit::query(
        &dir,
        &audit::Filters {
            limit: 20,
            event: None,
            actor: None,
            result: Some("denied"),
            since: None,
            until: None,
        },
    );
    assert_eq!(records.len(), 2, "the two denied logins");
    assert_eq!(records[0]["event"], "audit.login");
    assert!(
        records[1]["ts"].as_str() >= records[0]["ts"].as_str(),
        "chronological"
    );

    let records = audit::query(
        &dir,
        &audit::Filters {
            limit: 1,
            event: None,
            actor: Some("dev-TESTDEVICE"),
            result: Some("ok"),
            since: None,
            until: None,
        },
    );
    assert_eq!(records.len(), 1, "limit takes the newest match");
    assert_eq!(
        records[0]["event"], "audit.pruned",
        "the newest ok under the actor filter"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_admin_action_leaves_pipe_evidence() {
    let dir = temp_data_dir("audit-dispatch");
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();

    // `sessions.prune` refuses an empty payload — the arm still records
    // the attempt, actor `local`, source `pipe`.
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("sessions.prune"),
    ));
    assert!(!error.is_empty());

    let result = answer(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{result}");
    assert_eq!(records[0]["event"], "audit.pruned");
    assert_eq!(records[0]["result"], "failed");
    assert_eq!(records[0]["actor"], "local", "the host pipe's identity");
    assert_eq!(records[0]["source"], "pipe");
    assert!(
        records[0].get("user").is_none(),
        "the pipe carries no account id"
    );
    assert_eq!(records[0]["code"], error, "the refusal is the evidence");
    assert!(records[0]["hash"].as_str().unwrap().len() == 64);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_remote_exposure_refusal_names_the_session_that_asked() {
    let dir = temp_data_dir("audit-refused");
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();
    state.set_remote(true);
    state.set_actor("dev-ABCDEF123");
    state.set_user("usr-ACCOUNT11");
    state.set_role("admin");
    state.set_capabilities(
        openbutler_protocol::Capability::ALL
            .iter()
            .map(|key| key.as_str().to_owned()),
    );

    // `settings.set-listen` stays host-local: the gate refuses, and the
    // refusal itself is evidence with the asking session.
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("settings.set-listen"),
    ));
    assert!(error.contains("host machine only"), "{error}");

    let result = answer(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("event", "audit.refused"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{result}");
    assert_eq!(records[0]["actor"], "dev-ABCDEF123");
    assert_eq!(records[0]["user"], "usr-ACCOUNT11", "and its account");
    assert_eq!(records[0]["source"], "tcp");
    assert_eq!(records[0]["result"], "denied");
    assert_eq!(records[0]["target"], "settings.set-listen");
    assert_eq!(records[0]["code"], "exposure");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn query_refusals_are_the_hosts_own_sentences() {
    let dir = temp_data_dir("audit-refusals");
    let host = Host::new();
    let mut state = DispatchState::new();
    state.trust_machine_identity();

    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("limit", 0),
    ));
    assert_eq!(error, "limit must be a whole number between 1 and 1000.");

    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("since", "never"),
    ));
    assert_eq!(error, "since must be an RFC 3339 timestamp.");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The answer presents the newest matching records first; `order: oldest`
/// walks the chain the other way, and the word itself is the host's to
/// refuse.
#[test]
fn audit_query_answers_newest_first_and_walks_oldest_on_ask() {
    let dir = temp_data_dir("audit-query-order");
    for actor in ["one", "two", "three"] {
        audit::append(&dir, sample("audit.pruned", actor, "ok")).expect("append");
    }
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();

    let result = answer(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 3, "{result}");
    assert_eq!(records[0]["actor"], "three", "newest first by default");
    assert_eq!(records[2]["actor"], "one");

    let result = answer(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("order", "oldest"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records[0]["actor"], "one", "oldest first when asked");
    assert_eq!(records[2]["actor"], "three");

    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("order", "sideways"),
    ));
    assert_eq!(error, "order must be newest or oldest.");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The background loop records its passes at the right altitude: a
/// quiet check (up to date, updates disabled) is operational news and
/// lands in the structured log, while a check that changed something
/// (here: skipped with a reason) stays on the chain with its source.
#[test]
fn the_quiet_background_checks_log_instead_of_chaining() {
    use std::sync::{Arc, Mutex};

    let dir = temp_data_dir("audit-background-check");
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();

    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&lines);
    let logger = openbutler_daemon::logging::Logger::with_sink(
        openbutler_daemon::logging::Level::Info,
        move |line: &str| sink_lines.lock().unwrap().push(line.to_owned()),
    );

    openbutler_daemon::update::record_check(
        &dir,
        &openbutler_daemon::update::Outcome::UpToDate,
        &logger,
    );
    openbutler_daemon::update::record_check(
        &dir,
        &openbutler_daemon::update::Outcome::Skipped("release index: HTTP 404".to_owned()),
        &logger,
    );

    let logged = lines.lock().unwrap();
    assert_eq!(logged.len(), 1, "only the quiet check logs: {logged:?}");
    assert!(
        logged[0].contains("\"event\":\"update.checked\""),
        "{}",
        logged[0]
    );
    assert!(logged[0].contains("up_to_date"), "{}", logged[0]);
    drop(logged);

    let result = answer(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "only the changed check reaches the chain");
    let record = &records[0];
    assert_eq!(record["event"], "audit.update_checked");
    assert_eq!(record["source"], "scheduled");
    assert_eq!(record["actor"], "self");
    assert_eq!(record["target"], "daemon.update");
    assert_eq!(record["code"], "release index: HTTP 404");

    let _ = std::fs::remove_dir_all(&dir);
}
