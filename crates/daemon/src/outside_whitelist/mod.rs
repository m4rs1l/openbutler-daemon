//! The outside whitelist: an exception list for the outside layer only
//! (spec: "Whitelist last" — it never carries the boundary). Matching
//! is path-component based after a lexical collapse: a sibling with a
//! shared prefix never matches, `..` never escapes the check, and an
//! empty list matches nothing. The shell gate consults this only when
//! it would otherwise prompt — a refusal (state, foreign workspace) is
//! never reached through this door.

use std::path::Path;

/// Whether `path` sits inside one of the trusted entries. Component
/// matching on purpose: `/home/u/project-evil` does not match
/// `/home/u/project`.
pub fn is_whitelisted(path: &Path, entries: &[String]) -> bool {
    if entries.is_empty() {
        return false;
    }
    let target = collapse(path);
    entries.iter().any(|entry| {
        let entry = collapse(Path::new(entry.trim_end_matches(['/', '\\'])));
        target.starts_with(&entry)
    })
}

/// Lexical `.`/`..` resolution without touching the filesystem: the
/// check must behave the same whether or not the path exists.
fn collapse(path: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
