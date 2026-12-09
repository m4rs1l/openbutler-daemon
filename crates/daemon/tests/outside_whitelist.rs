//! The outside whitelist: an exception list for the outside layer only
//! (spec: "Whitelist last" - it never carries the boundary). The
//! matcher is precise path-component matching, never a substring
//! trick, and an empty list matches nothing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::outside_whitelist::is_whitelisted;
use std::path::Path;

#[test]
fn exact_and_child_paths_match() {
    let entries = ["/home/u/project".to_owned()];
    assert!(is_whitelisted(Path::new("/home/u/project"), &entries));
    assert!(is_whitelisted(Path::new("/home/u/project/src"), &entries));
    // A trailing separator on the entry is the same folder.
    let with_slash = ["/home/u/project/".to_owned()];
    assert!(is_whitelisted(
        Path::new("/home/u/project/src"),
        &with_slash
    ));
}

#[test]
fn near_misses_never_match() {
    let entries = ["/home/u/project".to_owned()];
    // Sibling with a shared prefix: component matching, not substrings.
    assert!(!is_whitelisted(Path::new("/home/u/project-evil"), &entries));
    assert!(!is_whitelisted(Path::new("/home/u/project2"), &entries));
    assert!(!is_whitelisted(Path::new("/home/u"), &entries));
    assert!(!is_whitelisted(Path::new("/etc"), &entries));
}

#[test]
fn traversal_collapses_before_matching() {
    let entries = ["/home/u/project".to_owned()];
    assert!(is_whitelisted(
        Path::new("/home/u/project/../project/src"),
        &entries
    ));
    assert!(!is_whitelisted(
        Path::new("/home/u/project/../other"),
        &entries
    ));
}

#[test]
fn an_empty_list_matches_nothing() {
    let entries: Vec<String> = Vec::new();
    assert!(!is_whitelisted(Path::new("/home/u/project"), &entries));
    assert!(!is_whitelisted(Path::new("/"), &entries));
}
