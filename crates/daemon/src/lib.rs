//! OpenButler backend library: state, dispatch, and the host runtime.
//!
//! The binary in `main.rs` stays a thin wiring layer; everything testable
//! lives here.

pub mod agent;
pub mod audit;
pub mod auth;
pub mod auto_review;
pub mod autostart;
pub mod backup;
pub mod catalog;
pub mod compaction;
pub mod config;
pub mod default_model;
pub mod dispatch;
pub mod executor;
pub(crate) mod http_fetch;
pub mod id;
pub mod keys;
pub mod ledger;
pub mod listen_target;
pub mod logging;
pub mod metrics;
pub mod notifications;
pub mod outside_whitelist;
pub(crate) mod process_run;
pub(crate) mod records;
pub mod sandbox;
pub mod schedule;
pub mod self_protected;
pub mod server;
pub mod settings;
pub mod shape;
pub mod shutdown;
pub mod sidecar;
pub mod skills;
pub mod start_lock;
pub mod state;
pub(crate) mod store;
pub mod supervisor;
pub mod tailnet;
pub mod tool_call;
pub mod tool_runtime;
pub mod tools;
pub mod update;
pub mod workspace_warning;

pub use store::index;
pub use store::workspaces::{WorkspaceRecord, WorkspaceStore};
