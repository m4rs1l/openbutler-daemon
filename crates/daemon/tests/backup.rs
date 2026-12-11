//! The snapshot contract: the store lands verified and byte-identical, the
//! volatile and recursive trees stay out, the composed lines name the
//! restore rule, and two asks never share a target.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

/// Snapshot creation is single-flight per process; the backup tests
/// serialize on this lock instead of racing the guard.
static CREATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use std::path::{Path, PathBuf};

use common::temp_data_dir;

/// Seeds a data directory the way a running host leaves one: a real store
/// with its schema, the settings document, a session record, and the
/// volatile noise a snapshot must leave behind.
fn seed(data_dir: &Path) {
    let writer = openbutler_daemon::ledger::LedgerWriter::open(data_dir).expect("ledger opens");
    drop(writer);
    std::fs::write(data_dir.join("settings.yaml"), b"theme: dark\n").unwrap();
    std::fs::write(data_dir.join("openbutler.db-wal"), b"volatile").unwrap();
    std::fs::write(data_dir.join("daemon.sock"), b"").unwrap();
    common::write_session(
        data_dir,
        "ses-BACKUP01",
        "{\n  \"version\": 1,\n  \"id\": \"ses-BACKUP01\",\n  \"entries\": []\n}\n",
    );
    std::fs::create_dir_all(data_dir.join("logs")).unwrap();
    std::fs::write(data_dir.join("logs").join("openbutler.log"), b"noise").unwrap();
}

#[test]
fn the_snapshot_carries_the_sandbox_trees() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-sandbox-tree");
    seed(&dir);
    // The agent computer tree beside the data directory, the way
    // ensure_account leaves it: <account>/root/<workspace file>.
    let tree = openbutler_daemon::sandbox::lifecycle::account_tree(&dir)
        .join("usr-TREETEST01")
        .join("root");
    std::fs::create_dir_all(tree.join("proje1")).unwrap();
    std::fs::write(tree.join("proje1").join("notes.txt"), b"agent work").unwrap();

    let report = openbutler_daemon::backup::run(&dir).unwrap();
    let target = Path::new(report["path"].as_str().expect("a target path"));
    assert_eq!(
        std::fs::read(
            target
                .join("sandbox")
                .join("usr-TREETEST01")
                .join("root")
                .join("proje1")
                .join("notes.txt")
        )
        .unwrap(),
        b"agent work",
        "the tree beside the data directory rides along under sandbox/"
    );
    let entries = report["entries"].as_array().expect("entry rows");
    let sandbox_row = entries
        .iter()
        .find(|entry| entry["name"] == "sandbox")
        .expect("the sandbox entry is reported");
    assert_eq!(sandbox_row["bytes"], serde_json::json!(10));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(openbutler_daemon::sandbox::lifecycle::account_tree(&dir));
}

#[test]
fn the_snapshot_copies_the_store_skips_the_volatile_trees_and_verifies_the_image() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-snapshot");
    seed(&dir);

    let report = openbutler_daemon::backup::run(&dir).unwrap();
    let target = Path::new(report["path"].as_str().expect("a target path"));

    // The image exists and proves itself clean.
    let image = target.join("openbutler.db");
    assert!(image.is_file(), "the VACUUM INTO image lands");
    let connection =
        rusqlite::Connection::open_with_flags(&image, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("the image opens");
    let outcome: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity check runs");
    assert_eq!(outcome, "ok");
    assert_eq!(report["database"], serde_json::json!("ok"));

    // Documents copy byte-for-byte; the session tree comes along.
    assert_eq!(
        std::fs::read(target.join("settings.yaml")).unwrap(),
        b"theme: dark\n"
    );
    assert!(
        target
            .join("sessions")
            .join("ses-BACKUP01")
            .join("ses-BACKUP01.json")
            .is_file()
    );

    // Volatile, runtime and recursive trees stay out.
    assert!(!target.join("logs").exists(), "logs never copy");
    assert!(
        !target.join("openbutler.db-wal").exists(),
        "companions are folded into the image"
    );
    assert!(
        !target.join("daemon.sock").exists(),
        "sockets have no contents"
    );
    assert!(!target.join("backups").exists(), "the archive never nests");

    // Every reported entry exists with the reported size.
    let entries = report["entries"].as_array().expect("entry rows");
    assert!(!entries.is_empty());
    for entry in entries {
        let path = target.join(entry["name"].as_str().expect("a name"));
        assert!(path.exists(), "{} landed", entry["name"]);
        if path.is_file() {
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                entry["bytes"].as_u64().expect("bytes"),
                "{} reports its real size",
                entry["name"]
            );
        }
    }

    // A second ask inside the same second lands in its own directory.
    let second = openbutler_daemon::backup::run(&dir).unwrap();
    assert_ne!(
        second["path"], report["path"],
        "two asks never share a target"
    );
    assert!(Path::new(second["path"].as_str().expect("a target path")).is_dir());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_report_lines_name_the_target_and_the_restore_rule() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-lines");
    seed(&dir);

    let report = openbutler_daemon::backup::run(&dir).unwrap();
    let texts: Vec<String> = report["lines"]
        .as_array()
        .expect("composed lines")
        .iter()
        .filter_map(|line| line["text"].as_str().map(str::to_owned))
        .collect();

    let path = report["path"].as_str().expect("a target path");
    assert!(
        texts
            .iter()
            .any(|text| text == &format!("Backup written to {path}")),
        "the first line names the target: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.starts_with("Restore with the host stopped")),
        "the restore rule travels with the report: {texts:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn retention_keeps_only_the_newest_ten_by_default() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-retention");
    seed(&dir);

    let mut ids = Vec::new();
    for _ in 0..12 {
        let report = openbutler_daemon::backup::run(&dir).unwrap();
        ids.push(report["id"].as_str().expect("an id").to_owned());
    }
    let listed = openbutler_daemon::backup::list_snapshots(&dir).unwrap();
    assert_eq!(listed.len(), 10, "the default keeps ten");
    assert!(
        listed.iter().any(|info| info.id == ids[11]),
        "the newest survives"
    );
    assert!(
        !listed.iter().any(|info| info.id == ids[0]),
        "the oldest pruned"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stale_staging_is_cleaned_before_the_next_create() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-staging");
    seed(&dir);
    let staging = dir.join("backups").join(".staging-deadbeef");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("partial"), b"torn").unwrap();

    let report = openbutler_daemon::backup::run(&dir).unwrap();
    assert!(report["path"].as_str().is_some());
    assert!(!staging.exists(), "the interrupted staging dir is gone");
    let listed = openbutler_daemon::backup::list_snapshots(&dir).unwrap();
    assert!(
        listed.iter().all(|info| !info.id.starts_with('.')),
        "staging never lists: {listed:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_stamp_directories_list_unverified() {
    let dir = temp_data_dir("backup-legacy");
    seed(&dir);
    let legacy = dir.join("backups").join("20260101-120000");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("settings.yaml"), b"theme: dark\n").unwrap();

    let listed = openbutler_daemon::backup::list_snapshots(&dir).unwrap();
    let row = listed
        .iter()
        .find(|info| info.id == "20260101-120000")
        .expect("the legacy directory lists");
    assert_eq!(row.verified, None, "no manifest, no verdict");
    assert!(row.created_at_ms.is_some(), "the stamp still dates it");
    assert!(row.bytes > 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_by_id_removes_only_that_snapshot() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-delete");
    seed(&dir);
    let first = openbutler_daemon::backup::run(&dir).unwrap();
    let first_id = first["id"].as_str().unwrap().to_owned();
    let second = openbutler_daemon::backup::run(&dir).unwrap();
    let second_id = second["id"].as_str().unwrap().to_owned();

    let request = openbutler_protocol::DaemonRequest::new("t-del", "admin.backup-delete")
        .with("id", first_id.as_str());
    let answer = openbutler_daemon::backup::delete(&dir, &request).unwrap();
    assert_eq!(answer["id"], serde_json::json!(first_id));
    assert!(!dir.join("backups").join(&first_id).exists());
    assert!(
        dir.join("backups").join(&second_id).is_dir(),
        "the other stays"
    );

    let request = openbutler_protocol::DaemonRequest::new("t-del2", "admin.backup-delete")
        .with("id", first_id.as_str());
    let error = openbutler_daemon::backup::delete(&dir, &request).unwrap_err();
    assert!(error.contains("No backup named"), "{error}");

    let _ = std::fs::remove_dir_all(&dir);
}

fn seed_sandbox_tree(dir: &Path, account: &str, marker: &str) -> PathBuf {
    let tree = openbutler_daemon::sandbox::lifecycle::account_tree(dir)
        .join(account)
        .join("root")
        .join("proje1");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("notes.txt"), marker).unwrap();
    tree
}

#[test]
fn restore_swaps_the_live_state_and_keeps_the_previous() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-restore");
    seed(&dir);
    let tree = seed_sandbox_tree(&dir, "usr-RESTORE01", "v1");
    let report = openbutler_daemon::backup::run(&dir).unwrap();
    let id = report["id"].as_str().unwrap().to_owned();

    // The live state moves on after the snapshot.
    std::fs::write(dir.join("settings.yaml"), b"theme: light\n").unwrap();
    std::fs::write(tree.join("notes.txt"), b"v2").unwrap();

    let request = openbutler_protocol::DaemonRequest::new("t-res", "admin.backup-restore")
        .with("id", id.as_str());
    openbutler_daemon::backup::restore_prepare(&dir, &request).unwrap();
    let pre_restore = openbutler_daemon::backup::execute_armed_restore(&dir)
        .unwrap()
        .expect("the swap ran");

    assert_eq!(
        std::fs::read(dir.join("settings.yaml")).unwrap(),
        b"theme: dark\n",
        "the snapshot settings are live again"
    );
    assert_eq!(
        std::fs::read(tree.join("notes.txt")).unwrap(),
        b"v1",
        "the snapshot's sandbox tree is back beside the data dir"
    );
    assert_eq!(
        std::fs::read(
            pre_restore
                .join("sandbox")
                .join("usr-RESTORE01")
                .join("root")
                .join("proje1")
                .join("notes.txt")
        )
        .unwrap(),
        b"v2",
        "the previous state survives whole in the pre-restore copy"
    );

    // The next boot completes the handshake and clears the marker.
    let outcome = openbutler_daemon::backup::perform_pending_restore(&dir).unwrap();
    assert_eq!(
        outcome,
        openbutler_daemon::backup::RestoreOutcome::Restored {
            pre_restore: pre_restore.clone()
        }
    );
    assert_eq!(
        openbutler_daemon::backup::perform_pending_restore(&dir).unwrap(),
        openbutler_daemon::backup::RestoreOutcome::None,
        "the marker is consumed exactly once"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(openbutler_daemon::sandbox::lifecycle::account_tree(&dir));
    let _ = std::fs::remove_dir_all(&pre_restore);
}

#[test]
fn restore_refuses_a_corrupt_snapshot_before_anything_moves() {
    let _serial = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_data_dir("backup-restore-corrupt");
    seed(&dir);
    let report = openbutler_daemon::backup::run(&dir).unwrap();
    let id = report["id"].as_str().unwrap().to_owned();
    let snapshot_db = dir.join("backups").join(&id).join("openbutler.db");
    std::fs::write(
        &snapshot_db,
        b"not a database at all, just junk bytes........",
    )
    .unwrap();
    std::fs::write(dir.join("settings.yaml"), b"theme: light\n").unwrap();

    let request = openbutler_protocol::DaemonRequest::new("t-res2", "admin.backup-restore")
        .with("id", id.as_str());
    let error = openbutler_daemon::backup::restore_prepare(&dir, &request).unwrap_err();
    assert!(!error.is_empty(), "the refusal carries a sentence");
    assert_eq!(
        std::fs::read(dir.join("settings.yaml")).unwrap(),
        b"theme: light\n",
        "the live state is untouched"
    );
    assert!(
        !dir.join("restore-pending.json").exists(),
        "no marker was armed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
