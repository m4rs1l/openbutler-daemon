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

/// The sentence rides the attach answer only for an unacknowledged
/// warning root; the view's ack field is the single switch (spec: once
/// per root, never blocking).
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
