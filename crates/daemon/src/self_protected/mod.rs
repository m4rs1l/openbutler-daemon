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

/// One file's identity on Unix: (device, inode, link count).
/// Two names for one inode — a hardlink — share the first two.
#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino(), metadata.nlink()))
}

/// Whether `path` is another name for a file inside the state set:
/// a hardlink planted in a workspace (or anywhere) pointing at
/// state data. Name-based classification cannot see this — a
/// hardlink canonicalizes to itself — so reads compare identity.
/// The walk runs only for multiply-linked files (the common case
/// answers from one stat), and stops at a generous entry bound
/// rather than scanning an unbounded tree per read.
#[cfg(unix)]
pub fn shares_state_identity(data_dir: &Path, path: &Path) -> bool {
    StateIdentityGuard::new(data_dir).shares(path)
}

/// Per-operation identity guard: build once, ask per candidate
/// (the grep walk would otherwise re-walk the state tree per file).
#[cfg(unix)]
pub struct StateIdentityGuard {
    data_dir: PathBuf,
}

#[cfg(unix)]
impl StateIdentityGuard {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }

    pub fn shares(&self, path: &Path) -> bool {
        let Some((volume, index, links)) = file_identity(path) else {
            return false;
        };
        if links <= 1 {
            return false;
        }
        let mut stack = vec![self.data_dir.clone()];
        let mut seen = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                seen += 1;
                if seen > 200_000 {
                    return false;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    stack.push(entry.path());
                } else if kind.is_file()
                    && file_identity(&entry.path())
                        .is_some_and(|(v, i, _)| v == volume && i == index)
                {
                    return true;
                }
            }
        }
        false
    }
}

/// The Windows shape of the same check. Stable std exposes no file
/// index or link count (both sit behind the unstable
/// `windows_by_handle` feature, and this workspace forbids unsafe
/// FFI), so the comparison is by content: a hardlink necessarily
/// shares its target's bytes, so a nonempty file no larger than
/// the read tools' caps whose hash equals a same-size state file's
/// hash is refused. The residual false positive is a workspace
/// file byte-identical to a state file — refused with the same
/// sentence, never silently served. The guard hashes the state
/// tree once per operation; per candidate it hashes only files
/// whose size matches a state file's.
#[cfg(windows)]
pub struct StateIdentityGuard {
    /// size -> content hashes of state files of that size.
    by_size: std::collections::HashMap<u64, Vec<[u8; 32]>>,
}

#[cfg(windows)]
impl StateIdentityGuard {
    pub fn new(data_dir: &Path) -> Self {
        use sha2::{Digest, Sha256};
        const MAX_COMPARE_BYTES: u64 = 8 * 1024 * 1024;
        let mut by_size: std::collections::HashMap<u64, Vec<[u8; 32]>> =
            std::collections::HashMap::new();
        let mut stack = vec![data_dir.to_path_buf()];
        let mut seen = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                seen += 1;
                if seen > 200_000 {
                    return Self { by_size };
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let candidate = entry.path();
                if kind.is_dir() {
                    stack.push(candidate);
                } else if kind.is_file()
                    && let Ok(metadata) = entry.metadata()
                    && metadata.len() > 0
                    && metadata.len() <= MAX_COMPARE_BYTES
                    && let Ok(bytes) = std::fs::read(&candidate)
                {
                    let hash: [u8; 32] = Sha256::digest(&bytes).into();
                    by_size.entry(bytes.len() as u64).or_default().push(hash);
                }
            }
        }
        Self { by_size }
    }

    pub fn shares(&self, path: &Path) -> bool {
        use sha2::{Digest, Sha256};
        let Some(hashes) = std::fs::metadata(path)
            .ok()
            .and_then(|metadata| self.by_size.get(&metadata.len()))
        else {
            return false;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        hashes.contains(&hash)
    }
}

#[cfg(windows)]
pub fn shares_state_identity(data_dir: &Path, path: &Path) -> bool {
    StateIdentityGuard::new(data_dir).shares(path)
}

#[cfg(not(any(windows, unix)))]
pub struct StateIdentityGuard;

#[cfg(not(any(windows, unix)))]
impl StateIdentityGuard {
    pub fn new(_data_dir: &Path) -> Self {
        Self
    }

    pub fn shares(&self, _path: &Path) -> bool {
        false
    }
}

#[cfg(not(any(windows, unix)))]
pub fn shares_state_identity(_data_dir: &Path, _path: &Path) -> bool {
    false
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
