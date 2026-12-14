//! The record DTOs both durable layers share.
//!
//! The file door (`state`) and the row store (`store`) pass these
//! types across their boundary: a saved session record, the
//! schedules row and its refusal error, and the paging bound a
//! whole read may allocate. They live here, below both layers,
//! so neither imports the other for a type; `state` re-exports
//! them at their established paths.

pub mod paths;
pub mod preview;

use openbutler_protocol::entry::SessionEntry;
use openbutler_protocol::session::SessionMeta;
use serde_json::Value;

pub(crate) use preview::derive_meta;

/// A record on disk: header fields plus the transcript. The `conversation`
/// arrays are part of the record — a load-then-save round trip must carry   /// them through untouched, so they are parsed (and only parsed; the door   /// treats their contents as an opaque AI-SDK payload).
#[derive(Debug, Clone, serde::Deserialize)]
/// One saved session: meta, transcript entries, and conversation.
pub struct SessionRecord {
    #[serde(flatten)]
    pub meta: SessionMeta,
    #[serde(default)]
    pub entries: Vec<SessionEntry>,
    #[serde(default)]
    pub conversation: Vec<Value>,
    #[serde(default, rename = "conversationArchive")]
    pub conversation_archive: Option<Vec<Value>>,
}

/// Bound on a full read; a larger record is treated as unreadable rather
/// than allocated wholesale (the commit-pressure question stays open).
pub const FULL_READ_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// The row the repository reads and writes: the trigger already
/// serialised, so the document half's refusal happens before storage.
#[derive(Debug)]
pub(crate) struct ScheduleRow {
    pub(crate) position: i64,
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) workspace_root: String,
    pub(crate) origin_session_id: String,
    pub(crate) instruction: String,
    pub(crate) provider_id: Option<String>,
    pub(crate) model_id: Option<String>,
    pub(crate) trigger_json: String,
}

/// A store refusal. The message *is* the contract.
#[derive(Debug, thiserror::Error)]
/// Why a schedules document was refused.
pub enum ScheduleError {
    #[error("{0}")]
    Refusal(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// A store failure — not a refusal, never dressed up as one.
    #[error("{0}")]
    Database(#[from] rusqlite::Error),
    /// The one writable/read-only open failing (schema, path, pragmas).
    #[error("{0}")]
    Ledger(#[from] crate::ledger::LedgerError),
}
