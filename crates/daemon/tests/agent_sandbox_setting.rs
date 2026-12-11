//! `settings.set-agent-computer` pins: the agent computer (per-account
//! docker containers) is a runtime feature the admin opens and closes
//! from settings — absent means off, enable requires docker answering
//! live, disable stops everything, remove deletes containers and their
//! data. The resolver the lifecycle gates on reads the same setting.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::temp_data_dir;
use openbutler_daemon::dispatch::{DispatchState, Host, handle};
use openbutler_daemon::sandbox::lifecycle::{agent_computer_on, migrate_agent_sandbox_setting};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn call(host: &Host, dir: &Path, op: &str) -> DaemonResponse {
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let request = DaemonRequest::new("r1", "settings.set-agent-computer").with("op", op);
    handle(host, dir, &mut state, &request)
}

fn success_json(response: DaemonResponse) -> Value {
    let DaemonResponse::Success { result, .. } = response else {
        panic!("expected success, got {response:?}");
    };
    result
}

fn failure_text(response: DaemonResponse) -> String {
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("expected failure, got {response:?}");
    };
    error
}

fn settings_text(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("settings.yaml")).unwrap_or_default()
}

fn docker_answers() -> bool {
    std::process::Command::new("docker")
        .arg("info")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn legacy_marker_file_is_ignored() {
    let dir = temp_data_dir("agent-sandbox-legacy-marker");
    std::fs::write(dir.join("install-shape"), "docker\n").unwrap();
    assert!(
        !agent_computer_on(&dir),
        "a leftover install-shape marker decides nothing"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn absent_setting_resolves_off() {
    let dir = temp_data_dir("agent-sandbox-absent");
    assert!(
        !agent_computer_on(&dir),
        "no setting written yet: the feature starts off"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn saved_true_resolves_on_and_round_trips() {
    let dir = temp_data_dir("agent-sandbox-on");
    std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n").unwrap();
    assert!(agent_computer_on(&dir), "the saved setting resolves on");
    let loaded = openbutler_daemon::settings::load_settings(&dir).unwrap();
    assert_eq!(
        loaded.store.daemon.and_then(|daemon| daemon.agent_sandbox),
        Some(true),
        "the field round-trips through the settings document"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_boolean_agent_sandbox_is_refused_at_load() {
    let dir = temp_data_dir("agent-sandbox-shape");
    std::fs::write(
        dir.join("settings.yaml"),
        "daemon:\n  agentSandbox: \"yes\"\n",
    )
    .unwrap();
    let error = openbutler_daemon::settings::load_settings(&dir).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("daemon.agentSandbox must be a boolean"),
        "got: {error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_daemon_key_names_both_known_keys() {
    let dir = temp_data_dir("agent-sandbox-unknown-key");
    std::fs::write(dir.join("settings.yaml"), "daemon:\n  bogus: 1\n").unwrap();
    let error = openbutler_daemon::settings::load_settings(&dir).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("(known: listen, agentSandbox, backupKeep, backupSchedule)"),
        "got: {error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migration_persists_on_only_when_trees_exist() {
    let dir = temp_data_dir("agent-sandbox-migrate");
    migrate_agent_sandbox_setting(&dir).unwrap();
    assert!(
        !agent_computer_on(&dir),
        "no trees yet: migration writes nothing, the feature stays off"
    );

    let tree = openbutler_daemon::sandbox::lifecycle::account_tree(&dir).join("usr-EXISTING1");
    std::fs::create_dir_all(tree.join("root")).unwrap();
    migrate_agent_sandbox_setting(&dir).unwrap();
    assert!(
        agent_computer_on(&dir),
        "existing sandbox trees: the upgrade persists the feature on"
    );
    assert!(
        settings_text(&dir).contains("agentSandbox: true"),
        "the persisted setting lands in settings.yaml: {}",
        settings_text(&dir)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disable_with_no_accounts_persists_off() {
    let dir = temp_data_dir("agent-sandbox-disable");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    let answer = success_json(call(&host, &dir, "disable"));
    assert_eq!(answer["state"], "off");
    assert!(
        settings_text(&dir).contains("agentSandbox: false"),
        "off is persisted: {}",
        settings_text(&dir)
    );
    assert!(!agent_computer_on(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_with_no_accounts_persists_off_and_answers_removed() {
    let dir = temp_data_dir("agent-sandbox-remove-empty");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    let answer = success_json(call(&host, &dir, "remove"));
    assert_eq!(answer["state"], "removed");
    assert!(!agent_computer_on(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enable_refuses_when_docker_does_not_answer() {
    if docker_answers() {
        return; // the refusal needs a dockerless machine to be true
    }
    let dir = temp_data_dir("agent-sandbox-enable-nodocker");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    let error = failure_text(call(&host, &dir, "enable"));
    assert!(error.contains("not available on this host"), "got: {error}");
    assert!(
        !settings_text(&dir).contains("agentSandbox: true"),
        "a refused enable writes nothing: {}",
        settings_text(&dir)
    );
    assert!(!agent_computer_on(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

fn call_action(
    host: &Host,
    dir: &Path,
    action: &str,
    fields: Vec<(&str, Value)>,
) -> DaemonResponse {
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new("r1", action);
    for (key, value) in fields {
        request = request.with(key, value);
    }
    handle(host, dir, &mut state, &request)
}

#[test]
fn backup_schedule_enable_defaults_the_interval_and_persists() {
    let dir = temp_data_dir("backup-schedule-on");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    let answer = success_json(call_action(
        &host,
        &dir,
        "settings.set-backup-schedule",
        vec![("enabled", json!(true))],
    ));
    assert_eq!(answer["enabled"], json!(true));
    assert_eq!(
        answer["everySeconds"],
        json!(86_400),
        "absent interval: the daemon default"
    );
    let loaded = openbutler_daemon::settings::load_settings(&dir).unwrap();
    assert_eq!(
        loaded
            .store
            .daemon
            .and_then(|daemon| daemon.backup_schedule),
        Some(openbutler_daemon::settings::BackupScheduleSettings {
            enabled: true,
            every_seconds: 86_400,
        })
    );

    let answer = success_json(call_action(
        &host,
        &dir,
        "settings.set-backup-schedule",
        vec![("enabled", json!(false))],
    ));
    assert_eq!(answer["enabled"], json!(false));
    let loaded = openbutler_daemon::settings::load_settings(&dir).unwrap();
    assert_eq!(
        loaded
            .store
            .daemon
            .and_then(|daemon| daemon.backup_schedule)
            .map(|schedule| schedule.enabled),
        Some(false)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backup_schedule_below_the_minimum_refuses_before_writing() {
    let dir = temp_data_dir("backup-schedule-small");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    let error = failure_text(call_action(
        &host,
        &dir,
        "settings.set-backup-schedule",
        vec![("enabled", json!(true)), ("everySeconds", json!(60))],
    ));
    assert!(error.contains("at least 300"), "got: {error}");
    assert!(
        !settings_text(&dir).contains("backupSchedule"),
        "a refused schedule writes nothing: {}",
        settings_text(&dir)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backup_keep_and_schedule_parse_from_the_document() {
    let dir = temp_data_dir("backup-schema-fields");
    std::fs::write(
        dir.join("settings.yaml"),
        "daemon:\n  backupKeep: 25\n  backupSchedule:\n    enabled: true\n    everySeconds: 3600\n",
    )
    .unwrap();
    let loaded = openbutler_daemon::settings::load_settings(&dir).unwrap();
    let daemon = loaded.store.daemon.clone().expect("the daemon section");
    assert_eq!(daemon.backup_keep, Some(25));
    assert_eq!(
        daemon.backup_schedule,
        Some(openbutler_daemon::settings::BackupScheduleSettings {
            enabled: true,
            every_seconds: 3600,
        })
    );

    std::fs::write(dir.join("settings.yaml"), "daemon:\n  backupKeep: many\n").unwrap();
    let error = openbutler_daemon::settings::load_settings(&dir).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("daemon.backupKeep must be a whole number"),
        "got: {error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
