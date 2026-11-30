//! The event catalog at both ends: what the protocol registers must be
//! what the daemon actually writes, and nothing may be written that the
//! catalog does not declare.
//!
//! The registry is the contract (`openbutler_protocol::eventlog`), the
//! daemon's source is the producer. A name that is catalogued but never
//! emitted is a dead legend entry; a name that is emitted but missing
//! from the catalog is a client that cannot label what it just read.
//! Both directions are checked here, so adding an event without
//! registering it fails the gate.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use openbutler_protocol::eventlog::{EVENTS, find_event, is_valid_event_name};

/// Every `.rs` file under the daemon's `src`, walked at test time.
fn daemon_sources() -> Vec<(PathBuf, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![root];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                files.push((path, text));
            }
        }
    }
    files
}

/// The event names a source file passes to a logger call, read from the
/// call itself: `.info("…"` (and warn/error/debug/trace), plus the
/// leveled `.log(Level::…, "…"` form.
fn emitted_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        for marker in [
            ".info(\"",
            ".warn(\"",
            ".error(\"",
            ".debug(\"",
            ".trace(\"",
        ] {
            if let Some(index) = line.find(marker)
                && let Some(rest) = line[index + marker.len()..].split('"').next()
                && !rest.is_empty()
            {
                names.push(rest.to_owned());
            }
        }
        if let Some(index) = line.find(".log(Level::") {
            let tail = &line[index + ".log(Level::".len()..];
            if let Some(start) = tail.find('"') {
                let literal = &tail[start + 1..];
                if let Some(end) = literal.find('"') {
                    names.push(literal[..end].to_owned());
                }
            }
        }
    }
    names
}

#[test]
fn every_catalogued_event_is_actually_emitted() {
    let sources = daemon_sources();
    assert!(sources.len() > 30, "the walk must see the tree");
    for event in EVENTS {
        let quoted = format!("\"{}\"", event.name);
        assert!(
            sources.iter().any(|(_, text)| text.contains(&quoted)),
            "{} is catalogued but no daemon source emits it",
            event.name
        );
    }
}

#[test]
fn every_emitted_name_is_a_catalogued_valid_event() {
    let sources = daemon_sources();
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    for (_, text) in &sources {
        emitted.extend(emitted_names(text));
    }
    assert!(
        emitted.len() >= 10,
        "the scan must see the logger calls, saw {:?}",
        emitted
    );
    for name in &emitted {
        assert!(
            is_valid_event_name(name),
            "{name} is emitted but is not category.action"
        );
        assert!(
            find_event(name).is_some(),
            "{name} is emitted but missing from the protocol catalog"
        );
    }
}
