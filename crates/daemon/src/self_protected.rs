//! The self-protected state set: the application's own data, refused
//! on every file path, shell argument and cwd.
//!
//! Ownership, not location (spec: "Self-protected state"): the set is
//! computed at runtime from the resolved data directory — never
//! hardcoded — so no root, no whitelist entry and no tool can contain
//! it. Canonicalize-then-compare through the existing-parents resolver
//! is the **transitional baseline, not a claimed boundary**: path text
//! can be defeated, and this module never says otherwise. Handle-based
//! verification (open first, verify the handle) is the closure
//! criterion for this control.

use std::path::{Component, Path, PathBuf};

use crate::tool_runtime::workspace_scope::{is_within, resolve_through_existing_parents};

/// The one refusal sentence; every caller maps it into its own error
/// type, and its wording is pinned verbatim by the tests.
pub const REFUSAL: &str = "The application's own data is closed to tools.";

/// True when the resolved path lands in the state set of this data
/// directory. An unresolvable path is never claimed as state: no proof,
/// no claim — the containment layer keeps its own fail-closed business.
pub fn is_state_path_in(data_dir: &Path, path: &Path) -> bool {
    let (Some(target), Some(root)) = (
        resolve_through_existing_parents(path),
        resolve_through_existing_parents(data_dir),
    ) else {
        return false;
    };
    // The shared resolver walks missing components lexically, so a `..`
    // that survives to a non-existent tail would otherwise slip past a
    // prefix comparison. Collapse before comparing; `is_within`
    // case-folds the way the source does on Windows.
    is_within(&collapse(&target), &collapse(&root))
}

/// The refusal for this process's configured data directory
/// (`config::data_dir()`, which `OPENBUTLER_DATA_DIR` moves).
pub fn refuse_state_path(path: &Path) -> Result<(), String> {
    refuse_state_path_in(&crate::config::data_dir(), path)
}

/// The injected core the public wrapper delegates to — the shape the
/// tests derive the set from, so "runtime-computed" stays testable.
pub fn refuse_state_path_in(data_dir: &Path, path: &Path) -> Result<(), String> {
    if is_state_path_in(data_dir, path) {
        Err(REFUSAL.to_owned())
    } else {
        Ok(())
    }
}

/// True when the resolved root overlaps the state set in either
/// direction: the root sits inside the state set (every file it grants
/// would be state), or the root contains the state set (the grant would
/// cover the keys). Equality lands in both directions.
pub fn root_overlaps_state(data_dir: &Path, root: &Path) -> bool {
    let (Some(root), Some(state)) = (
        resolve_through_existing_parents(root),
        resolve_through_existing_parents(data_dir),
    ) else {
        return false;
    };
    let (root, state) = (collapse(&root), collapse(&state));
    is_within(&root, &state) || is_within(&state, &root)
}

/// The public check against this process's configured data directory.
pub fn is_state_path(path: &Path) -> bool {
    is_state_path_in(&crate::config::data_dir(), path)
}

/// Lexical `..`/`.` collapse: pops on `..` (never past the root) and
/// drops `.`, so a walk-out-then-in path compares as where it lands.
fn collapse(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}
