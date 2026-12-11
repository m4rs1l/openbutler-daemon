//! The account sandbox lifecycle from the owner's hard rule: the tree
//! exists from account creation and dies with the account - "remove
//! deletes fundamentally", whatever the engine answers.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::sandbox::lifecycle::{account_root, account_tree, remove_account};

/// A pre-existing account tree, the shape `ensure_account` leaves
/// behind.
fn seed_tree(dir: &std::path::Path, account_id: &str) -> std::path::PathBuf {
    let tree = account_tree(dir).join(account_id);
    std::fs::create_dir_all(account_root(&tree)).expect("the seeded tree");
    tree
}

/// The sandbox root is a sibling of the state directory, never a
/// child of it: the state directory never mounts, and validate
/// refuses a sandbox rooted inside the state tree as a
/// mis-installation (the spec pins both sides).
#[test]
fn the_sandbox_root_is_a_sibling_of_the_state_directory() {
    let dir = temp_data_dir("lifecycle-root");
    let tree = account_tree(&dir);
    assert!(
        !tree.starts_with(&dir),
        "the state directory never holds the sandbox: {tree:?}"
    );
    assert_eq!(
        tree.file_name().unwrap().to_string_lossy(),
        format!("{}-sandbox", dir.file_name().unwrap().to_string_lossy()),
        "the sibling keeps the state directory's name"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Remove deletes fundamentally: the account's tree is account data
/// and goes whether the feature is on or off, even when the engine cannot
/// answer. Before this, a native install returned before touching
/// the tree and a docker install stopped at the first plane failure -
/// both orphaned the directory the account left behind.
#[test]
fn remove_deletes_the_tree_whatever_the_engine_answers() {
    // Feature off (no setting): the container part is a no-op, the
    // tree still goes.
    let dir = temp_data_dir("lifecycle-remove-native");
    let native = seed_tree(&dir, "usr-treetest01");
    let result = remove_account(&dir, "usr-treetest01", false);
    assert!(
        !native.exists(),
        "the tree goes with the feature off: {result:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // Feature on: same verdict whether the plane answers or not
    // (a made-up id removes nothing real on either side).
    let dir = temp_data_dir("lifecycle-remove-docker");
    std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n").expect("settings");
    let docker = seed_tree(&dir, "usr-treetest02");
    let result = remove_account(&dir, "usr-treetest02", true);
    assert!(
        !docker.exists(),
        "the tree goes with the feature on too: {result:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
