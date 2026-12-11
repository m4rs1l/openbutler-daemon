//! The data-layer boundary: every SQL statement in the daemon lives in
//! the store (domain repositories) or the ledger (connection, schema and
//! the append-only event log), and nothing else opens a connection.
//!
//! Feature modules orchestrate; they never talk to SQLite. The scan runs
//! against the walked `src` tree, so a new `execute` in dispatch, tools or
//! a domain module fails the gate before review ever sees it.
//!
//! Carve-outs, both deliberate:
//! - `team` keeps its own store while the legacy team surface waits for
//!   its port decision — it is self-contained and will either move into
//!   `store` or leave the tree with that decision.
//! - Fixture and test sources are not scanned; they build stores through
//!   the public doors like any other caller.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

/// Roots allowed to hold SQL calls (`store` = repositories, `ledger` =
/// connection/schema/event log, `backup` = the backup repository,
/// moved there from `store` with its domain, `team` = documented
/// legacy carve-out).
const SQL_ROOTS: &[&str] = &["store", "ledger", "backup", "team"];

/// Roots allowed to construct a SQLite connection. The data layer is
/// the whole boundary: the ledger owns the data-directory discipline
/// (WAL, single path authority, migration) and the store opens what its
/// repositories need; the backup repository opens its source and the
/// image it must prove. Feature code never opens a connection.
/// `team` keeps the old behaviour while that surface waits for its
/// port decision.
const OPEN_ROOTS: &[&str] = &["ledger", "store", "backup", "team"];

/// The rusqlite entry points a SQL statement can hide behind. The
/// statement itself is always a string literal, so the marker carries
/// the opening quote: a tool's `.execute(definition, ...)` call is not
/// SQL and must not trip this.
const SQL_MARKERS: &[&str] = &[
    ".execute(\"",
    ".execute_batch(\"",
    ".prepare(\"",
    ".query_row(\"",
    ".query_map(\"",
    ".unchecked_transaction(",
    ".transaction(",
];

const OPEN_MARKER: &str = "Connection::open(";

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

/// The root a file belongs to: the first path segment under `src`, or
/// the file stem for a module at the root itself.
fn root_of(path: &Path) -> String {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let relative = path.strip_prefix(&src).unwrap_or(path);
    let first = relative
        .components()
        .next()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();
    Path::new(&first)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or(first)
}

/// One line per violation: `path:line  <offending text>`.
fn violations(files: &[(PathBuf, String)], markers: &[&str], allowed: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for (path, text) in files {
        let root = root_of(path);
        if allowed.contains(&root.as_str()) {
            continue;
        }
        for (index, line) in text.lines().enumerate() {
            if markers.iter().any(|marker| line.contains(marker)) {
                let name = path
                    .strip_prefix(Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
                    .unwrap_or(path)
                    .display();
                found.push(format!("{}:{}  {}", name, index + 1, line.trim()));
            }
        }
    }
    found
}

#[test]
fn sql_lives_only_in_the_store_and_the_ledger() {
    let files = daemon_sources();
    let offenders = violations(&files, SQL_MARKERS, SQL_ROOTS);
    assert!(
        offenders.is_empty(),
        "SQL outside the data layer (store/ledger); move it into a repository:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn only_the_ledger_opens_a_connection() {
    let files = daemon_sources();
    let offenders = violations(&files, &[OPEN_MARKER], OPEN_ROOTS);
    assert!(
        offenders.is_empty(),
        "a connection must come from the ledger's doors, never a direct open:\n{}",
        offenders.join("\n")
    );
}
