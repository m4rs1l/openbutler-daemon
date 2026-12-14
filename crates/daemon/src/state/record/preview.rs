//! Derived preview fields for records predating them.

use std::path::Path;

use crate::records::is_regular_file;
use crate::state::paths::session_directory;

/// Whether a session exists behind this id: a row, or the legacy file the
/// store has not imported yet.
pub fn session_exists(data_root: &Path, id: &str) -> bool {
    if let Ok(dir) = session_directory(data_root, id)
        && is_regular_file(&dir.join(format!("{id}.json")))
    {
        return true;
    }
    crate::store::sessions::row_exists(data_root, id)
}

// --- Denormalised-field derivation (the preview helpers) ---------------------
