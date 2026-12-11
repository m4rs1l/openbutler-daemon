//! The snapshot contract: the store lands verified and byte-identical, the
//! volatile and recursive trees stay out, the composed lines name the
//! restore rule, and two asks never share a target.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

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
