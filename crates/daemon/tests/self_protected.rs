//! The self-protected state set: the application's own data, refused
//! on every file path, shell argument and cwd (spec: phase 2). The set
//! is computed at runtime from the resolved data directory — never
//! hardcoded — and canonicalize-then-compare is the transitional
//! baseline, not a claimed boundary.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::temp_data_dir;
use openbutler_daemon::self_protected::{
    REFUSAL, is_state_path, is_state_path_in, refuse_state_path, refuse_state_path_in,
};

#[test]
fn the_data_dir_itself_is_state() {
    let dir = temp_data_dir("sp-root");
    assert!(is_state_path_in(&dir, &dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_under_the_data_dir_is_state() {
    let dir = temp_data_dir("sp-file");
    let file = dir.join("openbutler.db");
    std::fs::write(&file, b"x").unwrap();
    assert!(is_state_path_in(&dir, &file));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_not_yet_created_file_under_the_data_dir_is_state() {
    let dir = temp_data_dir("sp-future");
    let file = dir.join("logs").join("new.log");
    assert!(
        is_state_path_in(&dir, &file),
        "a write target resolves through its existing parents"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn traversal_into_the_data_dir_is_state() {
    let dir = temp_data_dir("sp-traversal");
    // A path that walks out and back in: the lexical `..` must collapse
    // before the comparison, or the state set leaks.
    let outside = dir.parent().expect("parent").join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    let sneaky = outside.join("..").join(dir.file_name().expect("name"));
    assert!(
        is_state_path_in(&dir, &sneaky),
        "`..` collapsing must land in the set"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn a_symlink_into_the_data_dir_is_state() {
    // Unix-only like the profile test: creating a symlink on Windows
    // needs SeCreateSymbolicLinkPrivilege, which the runner may not
    // hold; Linux and macOS CI judge the resolve.
    let dir = temp_data_dir("sp-symlink");
    let link_base = temp_data_dir("sp-symlink-link");
    let target = dir.join("keys.json");
    std::fs::write(&target, b"secret").unwrap();
    let link = link_base.join("innocent.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(
        is_state_path_in(&dir, &link),
        "the link resolves into the set"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&link_base);
}

#[test]
fn the_set_follows_the_injected_data_dir() {
    // Derivation, not a constant: a different data dir moves the set.
    let first = temp_data_dir("sp-first");
    let second = temp_data_dir("sp-second");
    let file = second.join("state.db");
    std::fs::write(&file, b"x").unwrap();
    assert!(
        !is_state_path_in(&first, &file),
        "another directory's data is not this set's state"
    );
    assert!(is_state_path_in(&second, &file));
    let _ = std::fs::remove_dir_all(&first);
    let _ = std::fs::remove_dir_all(&second);
}

#[test]
fn an_unrelated_path_is_not_state() {
    let dir = temp_data_dir("sp-outside");
    let elsewhere = temp_data_dir("sp-workspace");
    let file = elsewhere.join("notes.md");
    std::fs::write(&file, b"hello").unwrap();
    assert!(!is_state_path_in(&dir, &file));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

#[test]
fn an_unresolvable_path_is_never_claimed_as_state() {
    // The containment layer's business, not this check's: no proof, no claim.
    let dir = temp_data_dir("sp-unresolvable");
    assert!(!is_state_path_in(&dir, Path::new("")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refuse_state_path_answers_the_verbatim_sentence() {
    let dir = temp_data_dir("sp-sentence");
    let error = refuse_state_path_in(&dir, &dir).expect_err("state refuses");
    assert_eq!(error, REFUSAL, "one sentence, pinned verbatim");
    assert_eq!(
        error, "The application's own data is closed to tools.",
        "the sentence itself is a contract"
    );
    let elsewhere = temp_data_dir("sp-sentence-ok");
    assert!(refuse_state_path_in(&dir, &elsewhere).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

#[test]
fn the_wrapper_reads_the_configured_data_dir() {
    // Wiring: the public check consults config::data_dir(), so the
    // environment leg (OPENBUTLER_DATA_DIR, config's own contract)
    // reaches the refusal.
    let configured = openbutler_daemon::config::data_dir();
    assert!(
        is_state_path(&configured),
        "the configured data directory is this set's root"
    );
    assert!(refuse_state_path(&configured).is_err());
}
