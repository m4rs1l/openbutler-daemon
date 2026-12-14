//! The schedule repository: every statement against `openbutler_schedules`.
//! The domain owns the document rules, the trigger semantics and the
//! refusal messages; this module turns `ScheduleRow`s into rows and back.

use std::path::Path;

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

/// How many rows the store carries — zero when no store exists yet, so
/// the import can ask before one has been created.
pub(crate) fn count(data_dir: &Path) -> Result<usize, ScheduleError> {
    let Some(connection) = crate::ledger::open_readonly(data_dir)? else {
        return Ok(0);
    };
    let count: i64 =
        connection.query_row("SELECT COUNT(*) FROM openbutler_schedules", [], |row| {
            row.get(0)
        })?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// Write the whole list: rows replace rows inside one transaction, so a
/// partial list never exists. A missing store is created here.
pub(crate) fn replace(data_dir: &Path, schedules: &[ScheduleRow]) -> Result<(), ScheduleError> {
    let connection = crate::ledger::open_writable(data_dir)?;
    let transaction = connection.unchecked_transaction()?;
    transaction.execute("DELETE FROM openbutler_schedules", [])?;
    for row in schedules {
        transaction.execute(
            "INSERT INTO openbutler_schedules
             (schedule_id, position, name, enabled, workspace_root, origin_session_id, instruction, provider_id, model_id, trigger_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                row.id,
                row.position,
                row.name,
                i32::from(row.enabled),
                row.workspace_root,
                row.origin_session_id,
                row.instruction,
                row.provider_id,
                row.model_id,
                row.trigger_json,
            ],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// Every stored row in list order — raw columns, no interpretation. A
/// missing store answers an empty list.
pub(crate) fn read_all(data_dir: &Path) -> Result<Vec<ScheduleRow>, ScheduleError> {
    let Some(connection) = crate::ledger::open_readonly(data_dir)? else {
        return Ok(Vec::new());
    };
    let mut statement = connection.prepare(
        "SELECT position, schedule_id, name, enabled, workspace_root, origin_session_id, instruction, provider_id, model_id, trigger_json
         FROM openbutler_schedules ORDER BY position",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(ScheduleRow {
            position: row.get(0)?,
            id: row.get(1)?,
            name: row.get(2)?,
            enabled: row.get::<_, i64>(3)? != 0,
            workspace_root: row.get(4)?,
            origin_session_id: row.get(5)?,
            instruction: row.get(6)?,
            provider_id: row.get(7)?,
            model_id: row.get(8)?,
            trigger_json: row.get(9)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
