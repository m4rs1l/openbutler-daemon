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
/// `/home/u/project`. Both sides are resolved through their
/// existing parents first, so a symlink/junction inside a trusted
/// root that points outside does not inherit the trust by name —
/// the filesystem's answer decides, the same authority the scope
/// classifier reads.
pub fn is_whitelisted(path: &Path, entries: &[String]) -> bool {
    if entries.is_empty() {
        return false;
    }
    let resolve = |candidate: &Path| {
        // Resolution through existing parents; when the walk gives
        // up (a `..` ending a still-missing tail), fall back to the
        // same absolutized lexical form the pre-resolution matcher
        // compared, so a nonexistent trusted tree keeps its old
        // lexical answer instead of matching nothing.
        let resolved =
            crate::tool_runtime::workspace_scope::resolve_through_existing_parents(candidate)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default().join(candidate));
        crate::state::strip_windows_prefix(&collapse(&resolved))
    };
    let target = collapse(&resolve(path));
    entries.iter().any(|entry| {
        let entry = collapse(&resolve(Path::new(entry.trim_end_matches(['/', '\\']))));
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
