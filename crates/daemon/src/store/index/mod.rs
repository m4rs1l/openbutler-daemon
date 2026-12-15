//! The derived search index: one engine, a spec per source kind.
//!
//! A source is a file whose contents can be rebuilt from disk, so the index
//! never owns truth: `index_sources` records the file's modification time
//! and size, `index_chunks` holds the searchable pieces, and the FTS5 table
//! is the inverted index over their text. A source that has not changed is
//! never re-read; a changed source replaces its rows; a vanished source
//! loses them.
//!
//! The first spec is `sessions` (transcript entries). `memory` will reuse
//! the same tables, the same sync and the same query path with a different
//! source; nothing in this module is session-specific except the chunker.
//!
//! Sources: legacy `src/session-index.ts` (read 2026-11-28) for the
//! `(mtime, size)` incrementality, bm25 ordering and the snippet;
//! `src/relevance-gate.ts` for `tokenizeTerms`. The query is not the source's:
//! a plain OR of prefixes buried the right row under filler words (measured
//! 2026-11-28), so it became frequency-filtered keywords in three tiers.

pub mod engine;
pub mod search;

use std::path::Path;

use serde_json::Value;

use crate::ledger;

/// The spec name of the session transcript index.
pub const SESSIONS_SPEC: &str = "sessions";
/// One indexed piece never exceeds this many characters; a long entry is
/// split so ranking and snippets stay local to the matching paragraph.
const CHUNK_CHARS: usize = 1_500;
/// Tool output is capped before chunking: a single 100 MB command dump must
/// not dominate the index.
const MAX_OUTPUT_CHARS: usize = 4_000;
/// The tool's own bounds.
pub const MAX_LIMIT: i64 = 50;
pub const DEFAULT_LIMIT: i64 = 8;

/// Why the index could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Ledger(#[from] crate::ledger::LedgerError),
    #[error("{0}")]
    Refusal(String),
}

/// How much the index covers.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    pub sessions: i64,
    pub entries: i64,
}

/// One search request, already validated by the tool.
#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub limit: i64,
    pub offset: i64,
    pub include_outputs: bool,
}

/// What a search found.
#[derive(Debug)]
pub struct SearchResult {
    pub total: i64,
    pub matches: Vec<Value>,
    /// The keywords that were actually searched, in the order given.
    pub terms: Vec<String>,
    /// The keywords the frequency check threw away.
    pub dropped: Vec<String>,
    /// A tier filled its raw fetch bound: `total` is a floor, not a count.
    pub truncated: bool,
    pub counts: Counts,
}

/// Brings the session index in line with the files on disk and returns the
/// counts. Cheap when nothing changed: only a `stat` per session.
pub fn ensure_indexed(
    data_dir: &Path,
    logger: &crate::logging::Logger,
) -> Result<Counts, IndexError> {
    // A legacy document still beside the store imports first — the same
    // one-shot the listing does — so search sees every session the
    // picker can, whether it lives as rows or not yet.
    import_legacy_documents(data_dir, logger);
    // The hot path is read-only: one fingerprint row per session.
    // A writable open is taken only when something actually changed - a
    // writable connection on a hundred-thousand-row database costs about two
    // hundred milliseconds, while the read-only check costs a few.
    if let Some(reader) = ledger::open_readonly(data_dir)?
        && let Some(plan) = plan_changes(&reader)?
        && plan.changed.is_empty()
        && plan.stale.is_empty()
    {
        return counts(&reader);
    }
    sync_writable(data_dir)
}

use engine::{counts, import_legacy_documents, plan_changes, sync_writable};

pub use search::{phrase_query, relaxed_query, search, strict_query};
