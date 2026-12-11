//! Session identity and location — the single place ids become paths,
//! and the one workspace-path canonicalizer every scope decision shares.

use std::path::{Component, Path, PathBuf};

use super::StateError;
use crate::shape::is_absolute_path;

/// The machine custodian is an internal session, not a chat: reserved id on
/// every install, never listed, never removable.
pub const CUSTODIAN_SESSION_ID: &str = "ses-CSTDN0000";

/// The sessions root inside a data directory.
pub fn sessions_directory(data_root: &Path) -> PathBuf {
    data_root.join("sessions")
}

/// `sessions/<id>` for a validated id. Validation happens before any path is
/// built, so a crafted id can never escape the root.
pub fn session_directory(data_root: &Path, id: &str) -> Result<PathBuf, StateError> {
    if !is_session_id(id) {
        return Err(StateError::InvalidSessionId);
    }
    Ok(sessions_directory(data_root).join(id))
}

/// Session id shape: the registry's `ses-` kind - the prefix plus nine
/// Crockford base32 characters. Legacy UUID sessions are not accepted: the
/// short form is the only shape this build writes or reads.
pub fn is_session_id(value: &str) -> bool {
    crate::id::SESSION.matches(value)
}

/// Path equality: two spellings of one directory are equal even when they
/// differ in case, in `.`/`..` legs, in an 8.3 short name, or in the `\\?\`
/// extended prefix. The lexical fold runs first because it is free; only a
/// spelling that disagrees is resolved on the filesystem, which is what tells
/// `RUNNER~1` and `runneradmin` apart from two different directories. A path
/// that does not exist keeps its lexical meaning (Node `path.resolve`
/// semantics), so two different roots are still different.
pub fn same_path(left: &str, right: &str) -> bool {
    if lexical_form(left) == lexical_form(right) {
        return true;
    }
    match (resolved_form(left), resolved_form(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// The filesystem's own answer: canonicalise, drop the Windows extended prefix
/// (the source's `realpathSync` never produces it), fold case on Windows.
fn resolved_form(value: &str) -> Option<String> {
    let resolved = std::fs::canonicalize(Path::new(value)).ok()?;
    let stripped = strip_windows_prefix(&resolved);
    Some(lexical_form(&stripped.to_string_lossy()))
}

/// The lexical answer: absolute against the process directory, `.`/`..`
/// folded, case folded on Windows.
fn lexical_form(value: &str) -> String {
    let normalized = normalize_lexical(Path::new(value));
    let text = normalized.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// Makes a path absolute against the current directory and folds `.`/`..`
/// lexically — without touching the filesystem (Node `path.resolve` semantics:
/// a path that does not exist still has a meaning).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut base = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    };
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => base.push(prefix.as_os_str()),
            Component::RootDir => base.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                base.pop();
            }
            Component::Normal(part) => base.push(part),
        }
    }
    base
}

/// `fs::canonicalize` on Windows returns the `\\?\` extended form; the
/// source's `realpathSync` never does. One helper, one spelling: every
/// path that answers the wire strips it here (the schedule's workspace
/// root, the project store's folders).
pub(crate) fn strip_windows_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return std::path::PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return std::path::PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// The custodian workspace root, spelled the way `canonical_scope_root`
/// spells a workspace it accepted: the data directory is resolved first, so
/// a second spelling of it (an 8.3 short name, a junction, a `..` leg, a
/// case difference) cannot hide the child behind a string comparison.
pub(crate) fn canonical_child_root(parent: &Path, child: &str) -> String {
    let resolved = std::fs::canonicalize(parent)
        .map(|path| strip_windows_prefix(&path))
        .unwrap_or_else(|_| parent.to_path_buf());
    resolved.join(child).to_string_lossy().into_owned()
}

/// `canonicalScopeRoot`: expand `~`, resolve against the process
/// directory, follow symlinks, require a directory. The single path
/// normalizer — every layer used to carry its own variant of this
/// (the source consolidated it for the same reason, workspace-origin.ts).
///
/// The application's own data directory is refused here, at the one
/// choke point every root selection flows through: no workspace may
/// contain the state set (spec: self-protected enforcement point 1).
pub(crate) fn canonical_scope_root(path: &str, data_dir: &Path) -> Result<String, String> {
    let requested = path.trim();
    if requested.is_empty() {
        return Err("Workspace path cannot be empty.".to_owned());
    }
    let home = home_dir().to_string_lossy().into_owned();
    let expanded = if requested == "~" {
        home.clone()
    } else if let Some(rest) = requested
        .strip_prefix("~/")
        .or_else(|| requested.strip_prefix("~\\"))
    {
        format!("{home}{rest}")
    } else {
        requested.to_owned()
    };
    let absolute = if is_absolute_path(&expanded) {
        PathBuf::from(expanded)
    } else {
        std::env::current_dir()
            .map_err(|error| error.to_string())?
            .join(expanded)
    };
    let real = std::fs::canonicalize(&absolute).map_err(|error| error.to_string())?;
    let real = strip_windows_prefix(&real);
    // Enforcement point 1 (spec): a root may never overlap the state set
    // — neither contain it (the grant would cover the keys) nor sit
    // inside it (every granted file would be state). The custodian
    // directory keeps its own, older sentence; every other overlap gets
    // the generic refusal.
    if crate::self_protected::root_overlaps_state(data_dir, &real) {
        let custodian = canonical_child_root(data_dir, "custodian");
        if paths_eq(&real.to_string_lossy(), &custodian) {
            return Err(
                "The OpenButler custodian data directory cannot be selected as a workspace."
                    .to_owned(),
            );
        }
        return Err(crate::self_protected::REFUSAL.to_owned());
    }
    if !real.is_dir() {
        return Err(format!(
            "Workspace path is not a directory: {}",
            real.display()
        ));
    }
    Ok(real.to_string_lossy().into_owned())
}

/// The path equality the binding keys use: NFC-normalized, case-folded
/// on Windows. Two canonical spellings of the same directory compare
/// equal here regardless of how the caller wrote it.
fn paths_eq(a: &str, b: &str) -> bool {
    use unicode_normalization::UnicodeNormalization;
    let a: String = a.nfc().collect();
    let b: String = b.nfc().collect();
    if cfg!(windows) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

/// The home directory the source gets from `os.homedir()`: the platform
/// variable first (USERPROFILE on Windows, HOME elsewhere), the other as a
/// fallback. One authority — the settings paths, the skills roots and the
/// shell's `~` expansion all read this.
pub(crate) fn home_dir() -> PathBuf {
    #[cfg(windows)]
    let (first, second) = ("USERPROFILE", "HOME");
    #[cfg(not(windows))]
    let (first, second) = ("HOME", "USERPROFILE");
    std::env::var_os(first)
        .or_else(|| std::env::var_os(second))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::same_path;

    #[test]
    fn one_directory_spelled_two_ways_is_the_same_path() {
        let dir = std::env::temp_dir();
        let joined_dot = dir.join(".").to_string_lossy().into_owned();
        assert!(same_path(&dir.to_string_lossy(), &joined_dot));
        let trailing_separator = format!("{}{}", dir.to_string_lossy(), std::path::MAIN_SEPARATOR);
        assert!(same_path(&dir.to_string_lossy(), &trailing_separator));
        let parent_leg = dir.join("ob-missing").join("..").join("ob-missing");
        assert!(same_path(
            &dir.join("ob-missing").to_string_lossy(),
            &parent_leg.to_string_lossy()
        ));
    }

    #[test]
    fn two_directories_are_never_the_same_path() {
        let left = std::env::temp_dir().join("ob-path-left");
        let right = std::env::temp_dir().join("ob-path-right");
        assert!(!same_path(
            &left.to_string_lossy(),
            &right.to_string_lossy()
        ));
    }

    /// The extended-length prefix is one spelling of a directory, not another
    /// directory: only the filesystem resolves it, so the lexical fold alone
    /// answered "different" before.
    #[cfg(windows)]
    #[test]
    fn the_extended_prefix_names_the_same_directory() {
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
        let extended = format!(r"\\?\{windir}");
        assert!(same_path(&extended, &windir), "{extended} vs {windir}");
    }
}
