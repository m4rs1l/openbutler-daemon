//! The schedule store: rows in `openbutler.db` (`openbutler_schedules`) —
//! schedules are user records, not daemon configuration (design ruling
//! 2026-11-18: the settings file never carries them; a settings document
//! that still does is refused by name).
//!
//! Sources: the schedule half of `settings.ts` moved here byte-preserved —
//! the per-schedule parser messages, the list shape and size refusal, the
//! duplicate-id refusal (all read 2026-11-18). Writes take the host's
//! store lock and go through the one writable open. A legacy
//! `schedules.json` imports once on read and retires beside the store.
//!
//! This is the store only: trigger *semantics* (adapter rules, ranges,
//! timestamps) belong to `dispatch::schedule`.

use std::collections::BTreeSet;
use std::path::Path;

use crate::settings::transaction;
use crate::shape::{as_record, is_id_token, js_len, json_size};

/// One scheduled instruction (`{adapter, options}` trigger).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
/// One stored schedule (id, workspace, trigger, instructions).
pub struct ScheduleState {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub workspace_root: String,
    pub origin_session_id: String,
    pub instruction: String,
    pub trigger: ScheduleTrigger,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
/// The trigger: adapter name plus its options object.
pub struct ScheduleTrigger {
    pub adapter: String,
    pub options: serde_json::Value,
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

/// The schedule record's closed key set (`parseScheduleState`).
const SCHEDULE_KEYS: [&str; 7] = [
    "id",
    "name",
    "enabled",
    "workspaceRoot",
    "originSessionId",
    "instruction",
    "trigger",
];

/// The list limits the settings half enforced — same messages.
const MAX_SCHEDULES: usize = 256;

/// The store lives in `openbutler.db`. A legacy `schedules.json` imports
/// once on read — parsed with the source's messages, landed as rows,
/// retired to `schedules.json.migrated` with its bytes. Reading never
/// creates the database: no file and no database is an empty store, and
/// rows always win over a document that reappears.
pub fn load(data_dir: &Path) -> Result<Vec<ScheduleState>, ScheduleError> {
    let legacy = data_dir.join("schedules.json");
    if legacy.is_file() {
        let rows_before = match crate::ledger::open_readonly(data_dir)? {
            None => 0,
            Some(connection) => row_count(&connection)?,
        };
        if rows_before == 0 {
            let text = std::fs::read_to_string(&legacy).map_err(ScheduleError::Io)?;
            let schedules = parse_document(&text)?;
            let connection = crate::ledger::open_writable(data_dir)?;
            let transaction = connection.unchecked_transaction()?;
            for (position, schedule) in schedules.iter().enumerate() {
                insert_row(&transaction, position as i64, schedule)?;
            }
            transaction.commit()?;
        }
        retire(&legacy)?;
    }
    let Some(connection) = crate::ledger::open_readonly(data_dir)? else {
        return Ok(Vec::new());
    };
    read_rows(&connection)
}

/// Write the whole list: the host's store lock, then the one writable
/// open — rows replace rows inside one transaction, so a partial list
/// never exists.
pub fn save(data_dir: &Path, schedules: &[ScheduleState]) -> Result<(), ScheduleError> {
    let _lock = transaction::acquire(data_dir, transaction::default_wait())
        .map_err(|error| ScheduleError::Refusal(error.to_string()))?;
    let connection = crate::ledger::open_writable(data_dir)?;
    let transaction = connection.unchecked_transaction()?;
    transaction.execute("DELETE FROM openbutler_schedules", [])?;
    for (position, schedule) in schedules.iter().enumerate() {
        insert_row(&transaction, position as i64, schedule)?;
    }
    transaction.commit()?;
    Ok(())
}

/// The document half: the array shape, the size refusal and the
/// duplicate-id refusal — the messages a client shows, byte-preserved.
fn parse_document(text: &str) -> Result<Vec<ScheduleState>, ScheduleError> {
    let document: serde_json::Value =
        serde_json::from_str(text).map_err(|error| ScheduleError::Refusal(error.to_string()))?;
    let Some(items) = document.as_array() else {
        return Err(ScheduleError::Refusal(list_refusal()));
    };
    if items.len() > MAX_SCHEDULES {
        return Err(ScheduleError::Refusal(list_refusal()));
    }
    let mut schedules = Vec::with_capacity(items.len());
    for item in items {
        schedules.push(parse_schedule_state(item)?);
    }
    let mut seen = BTreeSet::new();
    for schedule in &schedules {
        if !seen.insert(schedule.id.as_str()) {
            return Err(ScheduleError::Refusal(
                "schedules contains duplicate schedule ids.".to_owned(),
            ));
        }
    }
    Ok(schedules)
}

/// One row per schedule; `position` carries the list order the document
/// had. The trigger keeps its shape as JSON — options are an open mapping.
fn insert_row(
    connection: &rusqlite::Connection,
    position: i64,
    schedule: &ScheduleState,
) -> Result<(), ScheduleError> {
    let trigger = serde_json::to_string(&schedule.trigger)
        .map_err(|error| ScheduleError::Refusal(error.to_string()))?;
    connection.execute(
        "INSERT INTO openbutler_schedules
         (schedule_id, position, name, enabled, workspace_root, origin_session_id, instruction, trigger_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            schedule.id,
            position,
            schedule.name,
            i32::from(schedule.enabled),
            schedule.workspace_root,
            schedule.origin_session_id,
            schedule.instruction,
            trigger,
        ],
    )?;
    Ok(())
}

fn row_count(connection: &rusqlite::Connection) -> Result<usize, ScheduleError> {
    let count: i64 =
        connection.query_row("SELECT COUNT(*) FROM openbutler_schedules", [], |row| {
            row.get(0)
        })?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// The rows in list order: the primary key guarantees the id, the list
/// size refusal stays as a read-side guard, and a corrupt trigger row is
/// refused by message rather than guessed at.
fn read_rows(connection: &rusqlite::Connection) -> Result<Vec<ScheduleState>, ScheduleError> {
    if row_count(connection)? > MAX_SCHEDULES {
        return Err(ScheduleError::Refusal(list_refusal()));
    }
    let mut statement = connection.prepare(
        "SELECT schedule_id, name, enabled, workspace_root, origin_session_id, instruction, trigger_json
         FROM openbutler_schedules ORDER BY position",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let mut schedules = Vec::new();
    for row in rows {
        let (id, name, enabled, workspace_root, origin_session_id, instruction, trigger_json) =
            row?;
        let trigger: ScheduleTrigger = serde_json::from_str(&trigger_json).map_err(|error| {
            ScheduleError::Refusal(format!("Schedule {id} has a corrupt trigger: {error}"))
        })?;
        schedules.push(ScheduleState {
            id,
            name,
            enabled: enabled != 0,
            workspace_root,
            origin_session_id,
            instruction,
            trigger,
        });
    }
    Ok(schedules)
}

/// A retired document keeps its bytes beside the store: the import ran
/// once, and the leftover can never import again (no resurrection when
/// every schedule is later deleted).
fn retire(legacy: &Path) -> Result<(), ScheduleError> {
    let retired = legacy.with_file_name("schedules.json.migrated");
    if retired.exists() {
        std::fs::remove_file(&retired).map_err(ScheduleError::Io)?;
    }
    std::fs::rename(legacy, retired).map_err(ScheduleError::Io)?;
    Ok(())
}

fn list_refusal() -> String {
    "schedules must be a list of up to 256 schedules.".to_owned()
}

/// `parseScheduleState` — the shape rules with the source's exact messages
/// (trigger *semantics* validate elsewhere, on add/update).
pub fn parse_schedule_state(raw: &serde_json::Value) -> Result<ScheduleState, ScheduleError> {
    let refused = |message: &str| ScheduleError::Refusal(message.to_owned());
    let Some(record) = as_record(raw) else {
        return Err(refused("A Schedule must be a mapping."));
    };
    for key in record.keys() {
        if !SCHEDULE_KEYS.contains(&key.as_str()) {
            return Err(ScheduleError::Refusal(format!(
                "Schedule {key} is not a supported setting."
            )));
        }
    }
    let id = record
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !is_id_token(id, 64) {
        return Err(refused(
            "Schedule id must use 1-64 letters, digits, underscores, or dashes.",
        ));
    }
    let name = record
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if name.trim().is_empty() || js_len(name) > 128 {
        return Err(refused("Schedule name must use 1-128 characters."));
    }
    let enabled = match record.get("enabled") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(_) => return Err(refused("Schedule enabled must be a boolean.")),
    };
    let workspace_root = record
        .get("workspaceRoot")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if js_len(workspace_root) > 32_768 || !crate::shape::is_absolute_path(workspace_root) {
        return Err(refused("Schedule workspaceRoot must be an absolute path."));
    }
    let origin_session_id = match record.get("originSessionId") {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(text)) if js_len(text) <= 256 => text.clone(),
        Some(_) => {
            return Err(refused(
                "Schedule originSessionId must be a session id under 256 characters.",
            ));
        }
    };
    let instruction = record
        .get("instruction")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if instruction.trim().is_empty() || js_len(instruction) > 16_000 {
        return Err(refused("Schedule instruction must use 1-16000 characters."));
    }
    let Some(trigger) = record.get("trigger").and_then(as_record) else {
        return Err(refused(
            "Schedule trigger must contain adapter and options.",
        ));
    };
    for key in trigger.keys() {
        if key != "adapter" && key != "options" {
            return Err(refused(
                "Schedule trigger must contain adapter and options.",
            ));
        }
    }
    let adapter = trigger
        .get("adapter")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !is_id_token(adapter, 64) {
        return Err(refused("Schedule trigger adapter is invalid."));
    }
    let Some(options) = trigger.get("options").and_then(as_record) else {
        return Err(refused(
            "Schedule trigger options must be a mapping under 16000 characters.",
        ));
    };
    let size =
        json_size(&serde_json::Value::Object(options.clone())).map_err(ScheduleError::Refusal)?;
    if size > 16_000 {
        return Err(refused(
            "Schedule trigger options must be a mapping under 16000 characters.",
        ));
    }
    Ok(ScheduleState {
        id: id.to_owned(),
        name: name.to_owned(),
        enabled,
        workspace_root: workspace_root.to_owned(),
        origin_session_id,
        instruction: instruction.to_owned(),
        trigger: ScheduleTrigger {
            adapter: adapter.to_owned(),
            options: serde_json::Value::Object(options.clone()),
        },
    })
}
