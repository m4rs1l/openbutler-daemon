//! Workspace scope classification: which paths the owner has already
//! trusted for this turn, resolved missing-tolerantly so a trusted root
//! that does not exist yet still contains its future children.
//!
//! Source: legacy `src/workspace-scope.ts`, read 2026-11-17.

use std::path::{Path, PathBuf};

/// Where a target sits relative to the trusted roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceScope {
    Workspace,
    Outside,
    Unknown,
    /// The application's own data: its own answer, ahead of every root.
    /// Never `Workspace` (a root must not launder the set) and never
    /// merely `Outside` (the state set is not approvable) — callers
    /// map it to the refusal sentence.
    State,
}

/// `resolveThroughExistingParents`: lexical resolution that walks up
/// through missing components, resolving symlinks only where the path
/// actually exists. `None` when a real component cannot be read.
pub fn resolve_through_existing_parents(path: &Path) -> Option<PathBuf> {
    // A UNC path naming another host is never resolved against
    // this filesystem: the walk's first metadata call would dial
    // that SMB host (with this process's credentials) during
    // classification — before any approval exists to refuse it.
    // UNC to a foreign host answers `None` here; callers map that
    // to Unknown (prompt) or, for the state check, to not-state —
    // the execution-time identity check remains the backstop.
    {
        use std::path::Component;
        let unc_host = match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                std::path::Prefix::UNC(server, _) | std::path::Prefix::VerbatimUNC(server, _) => {
                    Some(server.to_string_lossy().into_owned())
                }
                _ => None,
            },
            _ => None,
        };
        // Localhost aliases resolve against this machine (the
        // admin-share spelling of a local path): resolving them
        // dials nobody else, and the canonical answer is what lets
        // the state check recognize the alias. Any other host is
        // never dialed from classification.
        if let Some(host) = &unc_host
            && !host.eq_ignore_ascii_case("localhost")
            && host != "127.0.0.1"
        {
            return None;
        }
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute;
    loop {
        match std::fs::symlink_metadata(&current) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // `file_name` is None for a path ending in `..` or
                // `.`: those components are lexically resolvable by
                // the caller's collapse, so carry the last component
                // as-is instead of abandoning the whole resolution
                // (a fallback on one side and a resolution on the
                // other then disagree — the macOS /home firmlink
                // whitelist miss).
                let component = current
                    .components()
                    .next_back()
                    .map(|component| component.as_os_str().to_os_string())?;
                missing.push(component);
                let parent = current.parent()?.to_path_buf();
                if parent == current {
                    return None;
                }
                current = parent;
            }
            Err(_) => return None,
        }
    }
    let mut resolved = std::fs::canonicalize(&current).ok()?;
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    Some(resolved)
}

/// Case-folds the way the source does on Windows before comparing.
fn normalize(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    #[cfg(windows)]
    {
        PathBuf::from(absolute.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        absolute
    }
}

/// True when the resolved target stays inside the resolved parent.
pub(crate) fn is_within(target: &Path, parent: &Path) -> bool {
    let target = normalize(target);
    let parent = normalize(parent);
    target.strip_prefix(&parent).is_ok()
}

/// Classifies against every root the owner has already trusted: the
/// turn's workspace and the agent's own scratch area. Any single match
/// keeps the operation inside the approved boundary — except the state
/// set, which is checked first and answered on its own (spec:
/// self-protected enforcement point 2): no root may launder it.
pub fn classify_trusted_path(path: &Path, roots: &[PathBuf], data_dir: &Path) -> WorkspaceScope {
    let Some(target) = resolve_through_existing_parents(path) else {
        return WorkspaceScope::Unknown;
    };
    if crate::self_protected::is_state_path_in(data_dir, &target) {
        return WorkspaceScope::State;
    }
    let mut resolved_any = false;
    for root in roots {
        let Some(resolved_root) = resolve_through_existing_parents(root) else {
            continue;
        };
        resolved_any = true;
        if is_within(&target, &resolved_root) {
            return WorkspaceScope::Workspace;
        }
    }
    if resolved_any {
        WorkspaceScope::Outside
    } else {
        WorkspaceScope::Unknown
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::{WorkspaceScope, classify_trusted_path, resolve_through_existing_parents};
    #[cfg(windows)]
    use std::path::{Path, PathBuf};

    /// Regression (security hunt): classification must never dial a
    /// foreign SMB host — a UNC path naming another machine answers
    /// Unknown without touching the filesystem.
    #[cfg(windows)]
    #[test]
    fn a_foreign_unc_path_is_never_resolved() {
        let foreign = Path::new(r"\\attacker-host.invalid\share\keys.json");
        assert!(
            resolve_through_existing_parents(foreign).is_none(),
            "a foreign UNC never reaches a metadata call"
        );
        let scope = classify_trusted_path(
            foreign,
            &[PathBuf::from("C:\\workspace")],
            Path::new("C:\\state"),
        );
        assert_eq!(scope, WorkspaceScope::Unknown);
    }

    /// A `..` inside a still-missing tail must not abandon the whole
    /// resolution: the component rides along and the caller's lexical
    /// collapse settles it. (Regression: on macOS the /home firmlink
    /// made one side of the whitelist check resolve while the other
    /// fell back, and the two spellings never matched.)
    #[test]
    fn a_parent_component_in_a_missing_tail_still_resolves() {
        let Some(resolved) = super::resolve_through_existing_parents(std::path::Path::new(
            "/definitely/missing/../keep",
        )) else {
            panic!("a lexical tail resolves");
        };
        assert!(
            resolved.ends_with("keep"),
            "the tail survives resolution: {resolved:?}"
        );
    }
}
