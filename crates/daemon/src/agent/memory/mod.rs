//! The memory half of the system-prompt context: everything that
//! populates `SystemPromptContext` from the managed memory layout.
//!
//! Sources (read 2026-11-17): `memory-paths.ts` (`getMemoryPaths`),
//! `agent.ts` (`readMemoryIndex`, `readMemoryFile`, `truncationNotice`,
//! `memoryProfileAvailability`), `paths.ts` (`getScratchRoot`).
//! Semantics are ported verbatim.

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// `MEMORY_INDEX_MAX_BYTES` / `MEMORY_INDEX_MAX_LINES` (memory-document.ts).
pub const MEMORY_INDEX_MAX_BYTES: usize = 25 * 1024;
/// The default memory-index budget in lines (the read path caps at
/// this before the caller's own byte budget).
pub const MEMORY_INDEX_MAX_LINES: usize = 200;
/// `MEMORY_USER_CONTEXT_MAX_BYTES` — the budget preferences/profile load with.
pub const MEMORY_USER_CONTEXT_MAX_BYTES: usize = 16 * 1024;

// --- memory paths -------------------------------------------------------------

/// The prompt's memory layout for one workspace (legacy `MemoryPaths`).
#[derive(Debug, Clone)]
/// The memory document locations a prompt assembly reads from.
pub struct MemoryPaths {
    pub root: PathBuf,
    pub index_file: PathBuf,
    pub workspace_key: String,
    pub preferences_file: PathBuf,
    pub user_file: PathBuf,
    pub topics_directory: PathBuf,
    pub areas_directory: PathBuf,
    pub workspace_directory: PathBuf,
    pub workspace_file: PathBuf,
    pub self_directory: PathBuf,
}

/// `getMemoryPaths`: the workspace key is the first 24 hex of the SHA-256
/// over the realpath'd absolute workspace (lowercased on Windows), so two
/// spellings of one directory map to one profile.
pub fn memory_paths(data_root: &Path, workspace_root: &Path) -> MemoryPaths {
    let absolute = workspace_root.to_path_buf();
    let stable = fs::canonicalize(&absolute).unwrap_or(absolute);
    #[cfg(windows)]
    let stable = stable.to_string_lossy().to_lowercase();
    #[cfg(not(windows))]
    let stable = stable.to_string_lossy().into_owned();
    let digest = format!("{:x}", Sha256::digest(stable.as_bytes()));
    let workspace_key = digest[..24].to_owned();

    let root = data_root.join("MEMORY");
    let workspace_directory = root.join("workspaces").join(&workspace_key);
    MemoryPaths {
        index_file: root.join("MEMORY.md"),
        preferences_file: root.join("user").join("preferences.md"),
        user_file: root.join("user").join("profile.md"),
        topics_directory: root.join("topics"),
        areas_directory: root.join("areas"),
        workspace_file: workspace_directory.join("profile.md"),
        self_directory: root.join("self"),
        workspace_key,
        workspace_directory,
        root,
    }
}

// --- bounded reads ------------------------------------------------------------

/// A memory note read into the prompt, with the cut reported rather than
/// hidden (legacy `MemoryFileRead`).
#[derive(Debug, Clone, PartialEq, Eq)]
/// One read memory note: path, capped text, and whether the cap cut it.
pub struct MemoryFileRead {
    pub text: String,
    pub truncated: bool,
    pub total_bytes: u64,
    pub loaded_bytes: usize,
}

/// The one bounded read both halves guard with: a regular file or
/// nothing (a symlink component never enters the prompt).
pub(crate) fn read_guard(path: &Path) -> Option<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    fs::read(path).ok()
}

/// `readMemoryIndex`: bounded to `MEMORY_INDEX_MAX_BYTES` with the cut
/// landing **on a line boundary**, then at most 200 lines, trimmed. A
/// missing, unreadable, or replaced index loads empty — the agent runs
/// without it.
pub fn read_memory_index(path: &Path) -> String {
    let Some(bytes) = read_guard(path) else {
        return String::new();
    };
    let mut end = bytes.len().min(MEMORY_INDEX_MAX_BYTES);
    if bytes.len() > MEMORY_INDEX_MAX_BYTES {
        end = bytes[..end]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
    }
    let head = String::from_utf8_lossy(&bytes[..end]);
    head.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .take(MEMORY_INDEX_MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// `readMemoryFile`: `max_bytes` head cut on a line boundary, trimmed;
/// `loaded_bytes` is the raw cut position (the notice counts it).
pub fn read_memory_file(path: &Path, max_bytes: usize) -> MemoryFileRead {
    let empty = MemoryFileRead {
        text: String::new(),
        truncated: false,
        total_bytes: 0,
        loaded_bytes: 0,
    };
    let Some(bytes) = read_guard(path) else {
        return empty;
    };
    let total_bytes = bytes.len() as u64;
    let mut end = bytes.len().min(max_bytes);
    if bytes.len() > max_bytes {
        end = bytes[..end]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
    }
    let text = String::from_utf8_lossy(&bytes[..end]).trim().to_owned();
    MemoryFileRead {
        text,
        truncated: total_bytes > max_bytes as u64,
        total_bytes,
        loaded_bytes: end,
    }
}

/// `truncationNotice`: the marker that follows a note the budget cut.
pub fn truncation_notice(read: &MemoryFileRead) -> String {
    format!(
        "[truncated: this note is {} bytes and only the first {} are loaded. Read the file from disk before relying on it; the cut hides the rules that were written last.]",
        read.total_bytes, read.loaded_bytes
    )
}

// --- profile availability -----------------------------------------------------

/// True when every component between the managed root and the target is a
/// real directory (a symlinked component would let one scope masquerade as
/// another — the source's `hasLinkedComponent` rule).
fn has_linked_component(root: &Path, target: &Path) -> bool {
    let Ok(relative) = target.strip_prefix(root) else {
        return true;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

/// `memoryProfileAvailability` over a known profile path: structural
/// identity (inside the memory root, no symlinked component, a regular
/// file) decides `not initialized`, then the read decides the suffix.
pub fn profile_availability(
    path: &Path,
    memory_root: &Path,
    read: Option<&MemoryFileRead>,
) -> String {
    let within = path.strip_prefix(memory_root).is_ok();
    let linked = within && has_linked_component(memory_root, path);
    let file = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
    if !within || linked || !file {
        return "not initialized".to_owned();
    }
    match read {
        Some(read) if read.truncated => {
            "available, truncated - read the file for the rest".to_owned()
        }
        _ => "available".to_owned(),
    }
}

/// `getScratchRoot`: the host temp directory + `openbutler/<local-day>`,
/// local calendar date as the source builds it.
/// The dated scratch root — the one authority is [`crate::config`];
/// this re-export keeps the prompt-context imports stable. The body was
/// never allowed to live twice: the two copies diverged the moment the
/// data directory was separated from the legacy install, and whichever
/// copy a reader picked decided which path the agent was told about.
pub use crate::config::scratch_root;
