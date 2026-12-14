//! Where sessions live: the root every session path derives from,
//! and the one id-shape check every layer shares. Split out of
//! `state::paths` so the store's indexer reads locations without
//! depending on the whole state layer; `state::paths` re-exports
//! both names at their established paths.

use std::path::{Path, PathBuf};

/// The sessions root inside a data directory.
pub fn sessions_directory(data_root: &Path) -> PathBuf {
    data_root.join("sessions")
}

/// Session id shape: the registry's `ses-` kind - the prefix plus nine
/// Crockford base32 characters. Legacy UUID sessions are not accepted: the
/// short form is the only shape this build writes or reads.
pub fn is_session_id(value: &str) -> bool {
    crate::id::SESSION.matches(value)
}

/// `sessions/<id>` for a validated id, or `None` for an invalid one.
/// Validation happens before any path is built, so a crafted id can
/// never escape the root.
pub fn session_directory(data_root: &Path, id: &str) -> Option<PathBuf> {
    is_session_id(id).then(|| sessions_directory(data_root).join(id))
}
