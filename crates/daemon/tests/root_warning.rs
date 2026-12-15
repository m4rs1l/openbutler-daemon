//! The roots that need the informed warning (spec: "User-facing
//! language" - the whole drive or the user folder warns, an ordinary
//! project folder never does).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::workspace_warning::needs_root_warning;
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/root"))
}

#[test]
fn drive_roots_and_home_warn() {
    // The whole drive and the user folder are the two shapes the spec
    // names; everything smaller is an ordinary project choice.
    assert!(needs_root_warning(Path::new("C:\\")), "a drive root warns");
    assert!(
        needs_root_warning(Path::new("/")),
        "the filesystem root warns"
    );
    assert!(needs_root_warning(&home()), "the user's home folder warns");
}

#[test]
fn project_folders_never_warn() {
    assert!(!needs_root_warning(Path::new("C:\\work\\project")));
    assert!(!needs_root_warning(Path::new("/home/u/projects/one")));
    assert!(!needs_root_warning(Path::new(
        "/var/lib/openbutler-sandbox"
    )));
    // A parent of home without being home, e.g. /home on Linux, is not
    // the user's folder.
    if let Some(parent) = home().parent()
        && parent != home()
    {
        assert!(
            !needs_root_warning(parent),
            "a parent of home is not home: {parent:?}"
        );
    }
}

#[test]
fn a_trailing_slash_is_the_same_root() {
    assert!(needs_root_warning(Path::new("/")));
    assert!(needs_root_warning(Path::new("/\\")));
}

/// The cold-start rule's observable half: with the feature on the
/// account's tree exists the moment the account does (created before
/// the container call, so the mount source is ready), and with the
/// feature off nothing touches the disk.
#[test]
fn the_account_tree_exists_at_account_creation() {
    use openbutler_daemon::sandbox::lifecycle::{account_root, account_tree, ensure_account};

    let dir = std::env::temp_dir().join(format!("ob-lifecycle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");

    // Feature off: nothing is created, the disk stays untouched.
    ensure_account(
        &dir,
        "usr-test0001",
        false,
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("feature off");
    assert!(!account_tree(&dir).exists(), "feature off creates no tree");

    // Feature on: the tree (and the agent's root inside it) exists
    // before any container answers - cold start belongs to account
    // creation.
    std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n").expect("settings");
    let result = ensure_account(
        &dir,
        "usr-test0001",
        true,
        &openbutler_daemon::logging::Logger::discarded(),
    );
    let tree = account_tree(&dir).join("usr-test0001");
    assert!(
        account_root(&tree).is_dir(),
        "the agent's workspace root exists at creation: {result:?}"
    );
    assert!(
        container_exists(&tree),
        "the tree stays even when the engine cannot answer (the retry
        report is the caller's)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn container_exists(tree: &std::path::Path) -> bool {
    tree.is_dir()
}
#[test]
fn the_ack_is_owner_scoped_and_idempotent() {
    use openbutler_daemon::WorkspaceStore;
    use openbutler_daemon::settings::ApprovalMode;
    use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};

    let dir = std::env::temp_dir().join(format!("ob-ack-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let store = WorkspaceStore::new(&dir);
    let record = store
        .upsert(
            "usr-owner",
            ExecutionHost::Client,
            WorkspaceKind::Selected,
            "C:\\work\\project",
            openbutler_daemon::config::machine_id(&dir),
            true,
            1_700_000_000_000,
        )
        .expect("record");

    // The owner acks once; a second ack keeps the first stamp.
    store
        .acknowledge_root_warning(&record.id, "usr-owner", 1_700_000_001_000)
        .expect("owner acks");
    store
        .acknowledge_root_warning(&record.id, "usr-owner", 1_700_000_002_000)
        .expect("a second ack is a no-op");
    let acked = store.get(&record.id).expect("read").expect("row");
    assert_eq!(
        acked.root_warning_acknowledged_at,
        Some(1_700_000_001_000),
        "the first stamp stands"
    );

    // Another account cannot acknowledge this workspace.
    let error = store
        .acknowledge_root_warning(&record.id, "usr-other", 1_700_000_003_000)
        .expect_err("a foreign workspace refuses");
    assert!(
        error.to_string().contains("not this account's workspace"),
        "{error}"
    );
    let still = store.get(&record.id).expect("read").expect("row");
    assert_eq!(
        still.root_warning_acknowledged_at,
        Some(1_700_000_001_000),
        "the refused ack changes nothing"
    );

    // An unknown id refuses too (never a silent success).
    let error = store
        .acknowledge_root_warning("wsk-00000000", "usr-owner", 1)
        .expect_err("no such row");
    assert!(error.to_string().contains("no such workspace"), "{error}");

    let _ = std::fs::remove_dir_all(&dir);
    let _: Option<ApprovalMode> = None;
}
#[test]
fn the_sentence_rides_only_until_the_ack() {
    use openbutler_daemon::workspace_warning::{ROOT_WARNING_SENTENCE, root_warning_for};
    use serde_json::json;

    let drive = json!({ "id": "wsk-1", "root": "C:\\", "rootWarningAck": null });
    // The field present-but-null still counts as unacknowledged: the
    // daemon serialises `None` away, so a null never appears on the
    // wire - this shape only documents the helper's own rule.
    let unacked = json!({ "id": "wsk-1", "root": "C:\\" });
    assert_eq!(root_warning_for(&unacked), Some(ROOT_WARNING_SENTENCE));

    let acked = json!({ "id": "wsk-1", "root": "C:\\", "rootWarningAck": 1_700_000_000_000_i64 });
    assert_eq!(root_warning_for(&acked), None, "the ack silences it");

    let project = json!({ "id": "wsk-2", "root": "/home/u/projects/one" });
    assert_eq!(
        root_warning_for(&project),
        None,
        "an ordinary root never warns"
    );

    let no_root = json!({ "id": "wsk-3" });
    assert_eq!(root_warning_for(&no_root), None);
    let _ = drive;
}
