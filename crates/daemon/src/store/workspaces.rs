//! Workspace records: which account owns which root, on which execution
//! host, and how it was chosen. Rows live in `openbutler.db`; the
//! attachment binds a session to one of these ids.

use std::path::{Path, PathBuf};

use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};
use rusqlite::{OptionalExtension, params};

use crate::auth::AuthError;
use crate::id;
use crate::ledger;

/// One workspace an attachment can bind to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRecord {
    pub id: String,
    pub owner: String,
    pub host: ExecutionHost,
    pub kind: WorkspaceKind,
    pub root: String,
    pub created_at_ms: i64,
}

/// The store. Every method is safe on a fresh data directory.
pub struct WorkspaceStore {
    data_dir: PathBuf,
}

/// The wire spelling of the host, the same authority as the protocol's
/// serde renames (pinned by the protocol's workspace view tests).
fn host_str(host: ExecutionHost) -> &'static str {
    match host {
        ExecutionHost::Client => "client",
        ExecutionHost::Container => "container",
    }
}

fn kind_str(kind: WorkspaceKind) -> &'static str {
    match kind {
        WorkspaceKind::Selected => "selected",
        WorkspaceKind::Scratch => "scratch",
    }
}

/// A stored row's host/kind text decoded; a corrupt value is a store error,
/// never a silent default.
fn parse_host(text: &str) -> Result<ExecutionHost, AuthError> {
    match text {
        "client" => Ok(ExecutionHost::Client),
        "container" => Ok(ExecutionHost::Container),
        other => Err(corrupt(&format!("unknown host `{other}`"))),
    }
}

fn parse_kind(text: &str) -> Result<WorkspaceKind, AuthError> {
    match text {
        "selected" => Ok(WorkspaceKind::Selected),
        "scratch" => Ok(WorkspaceKind::Scratch),
        other => Err(corrupt(&format!("unknown kind `{other}`"))),
    }
}

fn corrupt(message: &str) -> AuthError {
    AuthError::SessionStoreDatabase {
        path: String::from("workspaces"),
        message: message.to_owned(),
    }
}

fn database_error(data_dir: &Path, error: impl std::fmt::Display) -> AuthError {
    AuthError::SessionStoreDatabase {
        path: ledger::db_path(data_dir).display().to_string(),
        message: error.to_string(),
    }
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRecord> {
    let host: String = row.get(2)?;
    let kind: String = row.get(3)?;
    Ok(WorkspaceRecord {
        id: row.get(0)?,
        owner: row.get(1)?,
        host: parse_host(&host).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(error.to_string())),
            )
        })?,
        kind: parse_kind(&kind).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(error.to_string())),
            )
        })?,
        root: row.get(4)?,
        created_at_ms: row.get(5)?,
    })
}

impl WorkspaceStore {
    /// The store lives beside the rest of the data directory.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    /// The record for (owner, root): created on first sight with this
    /// host and kind, the existing one returned unchanged afterwards —
    /// two calls can never split one pair into two rows.
    pub fn upsert(
        &self,
        owner: &str,
        host: ExecutionHost,
        kind: WorkspaceKind,
        root: &str,
        now_ms: u64,
    ) -> Result<WorkspaceRecord, AuthError> {
        let now = i64::try_from(now_ms)
            .map_err(|_| corrupt("workspace timestamp is outside the database range"))?;
        let connection = ledger::open_writable(&self.data_dir)
            .map_err(|error| database_error(&self.data_dir, error))?;
        connection
            .execute(
                "INSERT INTO workspaces (id, owner, host, kind, root, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(owner, root) DO NOTHING",
                params![
                    id::WORKSPACE.mint(),
                    owner,
                    host_str(host),
                    kind_str(kind),
                    root,
                    now
                ],
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        let record = connection
            .query_row(
                "SELECT id, owner, host, kind, root, created_at_ms
                 FROM workspaces WHERE owner = ?1 AND root = ?2",
                params![owner, root],
                read_row,
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        Ok(record)
    }

    /// One record by id; an unknown id answers `None`.
    pub fn get(&self, id: &str) -> Result<Option<WorkspaceRecord>, AuthError> {
        let connection = ledger::open_writable(&self.data_dir)
            .map_err(|error| database_error(&self.data_dir, error))?;
        let record = connection
            .query_row(
                "SELECT id, owner, host, kind, root, created_at_ms
                 FROM workspaces WHERE id = ?1",
                [id],
                read_row,
            )
            .optional()
            .map_err(|error| database_error(&self.data_dir, error))?;
        Ok(record)
    }

    /// One owner's records, newest first; another owner's rows never
    /// appear here.
    pub fn list_for_owner(&self, owner: &str) -> Result<Vec<WorkspaceRecord>, AuthError> {
        let connection = ledger::open_writable(&self.data_dir)
            .map_err(|error| database_error(&self.data_dir, error))?;
        let mut statement = connection
            .prepare(
                "SELECT id, owner, host, kind, root, created_at_ms
                 FROM workspaces WHERE owner = ?1
                 ORDER BY created_at_ms DESC, id",
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        let rows = statement
            .query_map(params![owner], read_row)
            .map_err(|error| database_error(&self.data_dir, error))?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row.map_err(|error| database_error(&self.data_dir, error))?);
        }
        Ok(records)
    }
}
