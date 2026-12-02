//! The activity ledger over `openbutler.db`: read feeds, the write-ahead
//! tool-action writer, and the per-request usage sink.
//!
//! Source: `activity-ledger.ts` (read 2026-11-16 and 2026-11-17). Reads
//! never create the database; `LedgerWriter` is the one writable open.

mod events;
mod feed;
mod prune;
mod state;
mod usage;
mod writer;

pub use events::{EventInput, OBSERVED_EVENT_STATES};
pub use feed::{list_actions, list_events, retry_event, schedule_events};
/// The one retention-duration parser (`30d`, `12h`, `90m`, `2w`).
pub(crate) use prune::parse_duration;
pub use prune::prune;
pub use state::StateReader;
pub use usage::{
    StepUsageReport, TokenPrices, UsageInput, UsagePick, UsageReportRow, UsageRow, UsageTokens,
    usage_pick_rows, usage_report_rows,
};
pub use writer::{LedgerWriter, TOOL_ACTION_STATES, ToolActionState, ToolActionUpdate};

/// One refusal from the ledger surface. The message *is* the contract.
#[derive(Debug, thiserror::Error)]
/// Ledger failure (refusal with the source's message, or I/O).
pub enum LedgerError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The write-ahead record is the gate in front of every other state
    /// (`recordToolAction` in the source).
    #[error("An action must be recorded before execution.")]
    MissingAction,
    /// A refusal whose message *is* the contract (event validation,
    /// payload ceilings).
    #[error("{0}")]
    Refusal(String),
}

/// The one place the ledger database's path is named - and the one place
/// the legacy `state.db` name is adopted: when the new file does not exist
/// yet and the old one does, it is renamed in place (with its write-ahead
/// files, so a pending commit travels with the database). Idempotent:
/// once `openbutler.db` exists the legacy name is never touched again.
pub(super) fn db_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    let path = data_dir.join("openbutler.db");
    if !path.exists() {
        for suffix in ["", "-wal", "-shm"] {
            let legacy = data_dir.join(format!("state.db{suffix}"));
            if legacy.exists() {
                let _ = std::fs::rename(&legacy, data_dir.join(format!("openbutler.db{suffix}")));
            }
        }
    }
    path
}
/// The one schema authority: version, DDL and the only writable open.
mod schema;
pub use schema::{SCHEMA_VERSION, open_writable};
/// A read-only open for the query paths: never writes, never creates, and
/// `None` when there is no database yet.
pub fn open_readonly(
    data_dir: &std::path::Path,
) -> Result<Option<rusqlite::Connection>, LedgerError> {
    feed::open_readonly(data_dir)
}

/// The retry marker's timestamp, shaped like JS `toISOString()`.
pub(crate) fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The daemon clock in epoch milliseconds — one reading, shared by pairing
/// codes, scheduler triggers, sidecar idle timers, and usage windows.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
