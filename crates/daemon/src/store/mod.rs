//! The daemon's data layer: every statement against `openbutler.db`
//! outside the append-only ledger lives in one of these repositories,
//! and no other module opens SQLite. The boundary is pinned by
//! `tests/store_confinement.rs` — a feature module orchestrates, a
//! repository answers rows.

pub(crate) mod backup;
pub(crate) mod catalog;
pub(crate) mod device_sessions;
pub(crate) mod executor_origins;
pub(crate) mod index;
pub(crate) mod notifications;
pub(crate) mod review;
pub(crate) mod schedules;
pub(crate) mod sessions;
pub(crate) mod users;
pub(crate) mod workspaces;
