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
