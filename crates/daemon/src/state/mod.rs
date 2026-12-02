//! Durable state the daemon owns: session records on disk.
//!
//! One authority per concern: `paths` validates ids and builds locations,
//! `record` locates and parses one saved record whole, `save` is the only
//! writer (recompute + header order + atomic rename), `header` reads display
//! fields without materialising transcripts, `list` runs the picker query,
//! `projects` owns `projects.json` and folder canonicalisation.
//! The on-disk contract itself is stated on each module below.

mod attachments;
pub(crate) mod durable;
mod header;
mod list;
mod paths;
mod projects;
pub(crate) use record::last_assistant_text;
mod record;
mod save;
pub mod schedules;

pub use attachments::{
    MAX_ATTACHMENT_BYTES, MAX_IMAGE_BYTES, decode_base64_image, image_type_from_bytes,
    store_attachment, verify_attachment_path,
};
pub(crate) use paths::canonical_child_root;
/// The one workspace-path normalizer (`canonicalScopeRoot`).
pub(crate) use paths::canonical_scope_root;
/// The home directory (`os.homedir()`): skills roots and path expansion.
pub(crate) use paths::home_dir;

pub use header::{SessionHeader, read_session_header};
pub use list::{WorkspaceFilter, list_sessions};

pub use paths::{
    CUSTODIAN_SESSION_ID, is_session_id, same_path, session_directory, sessions_directory,
};
pub use projects::session_project;
pub use record::{
    FULL_READ_LIMIT_BYTES, SessionRecord, load_session, parse_record, read_session_record,
    read_session_view, record_path, session_exists, stream_session_record,
};
/// The text cuts: a UTF-16 preview slice for the ledger envelope and a
/// character cut for the index, both on a grapheme boundary.
pub(crate) use record::{derive_meta, slice_chars, slice_utf16};
pub(crate) use save::save_session_with_baseline;
pub use save::{SaveOutcome, save_session, update_session};

/// Errors of the state layer. Per file, listing stays tolerant: one damaged
/// record must never block the picker.
#[derive(Debug, thiserror::Error)]
/// Why a session-state read or write was refused.
pub enum StateError {
    #[error("Invalid session id.")]
    InvalidSessionId,
    #[error("Session directory escapes its storage root.")]
    Escape,
    /// The write-path gate (legacy `isSavedSession` throw).
    #[error("Cannot save an invalid session.")]
    InvalidRecord,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
