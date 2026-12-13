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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub trigger: ScheduleTrigger,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
/// The trigger: adapter name plus its options object.
pub struct ScheduleTrigger {
    pub adapter: String,
    pub options: serde_json::Value,
}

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

/// The schedule record's closed key set (`parseScheduleState`).
const SCHEDULE_KEYS: [&str; 9] = [
    "id",
    "name",
    "enabled",
    "workspaceRoot",
    "originSessionId",
    "instruction",
    "providerId",
    "modelId",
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
        if crate::store::schedules::count(data_dir)? == 0 {
            let text = std::fs::read_to_string(&legacy).map_err(ScheduleError::Io)?;
            let schedules = parse_document(&text)?;
            let rows: Vec<ScheduleRow> = schedules
                .iter()
                .enumerate()
                .map(|(position, schedule)| to_row(position as i64, schedule))
                .collect::<Result<_, ScheduleError>>()?;
            crate::store::schedules::replace(data_dir, &rows)?;
        }
        retire(&legacy)?;
    }
    if crate::store::schedules::count(data_dir)? > MAX_SCHEDULES {
        return Err(ScheduleError::Refusal(list_refusal()));
    }
    crate::store::schedules::read_all(data_dir)?
        .into_iter()
        .map(from_row)
        .collect()
}

/// Write the whole list: the host's store lock, then the one writable
/// open — rows replace rows inside one transaction, so a partial list
/// never exists.
pub fn save(data_dir: &Path, schedules: &[ScheduleState]) -> Result<(), ScheduleError> {
    let _lock = transaction::acquire(data_dir, transaction::default_wait())
        .map_err(|error| ScheduleError::Refusal(error.to_string()))?;
    let rows: Vec<ScheduleRow> = schedules
        .iter()
        .enumerate()
        .map(|(position, schedule)| to_row(position as i64, schedule))
        .collect::<Result<_, ScheduleError>>()?;
    crate::store::schedules::replace(data_dir, &rows)?;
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

/// The row a schedule becomes: the trigger keeps its shape as JSON —
/// options are an open mapping. Serialisation is the document half's
/// refusal, so it happens before any store call.
fn to_row(position: i64, schedule: &ScheduleState) -> Result<ScheduleRow, ScheduleError> {
    let trigger_json = serde_json::to_string(&schedule.trigger)
        .map_err(|error| ScheduleError::Refusal(error.to_string()))?;
    Ok(ScheduleRow {
        position,
        id: schedule.id.clone(),
        name: schedule.name.clone(),
        enabled: schedule.enabled,
        workspace_root: schedule.workspace_root.clone(),
        origin_session_id: schedule.origin_session_id.clone(),
        instruction: schedule.instruction.clone(),
        provider_id: schedule.provider_id.clone(),
        model_id: schedule.model_id.clone(),
        trigger_json,
    })
}

/// The schedule a row becomes: the size refusal is the caller's read
/// guard, and a corrupt trigger row is refused by message rather than
/// guessed at.
fn from_row(row: ScheduleRow) -> Result<ScheduleState, ScheduleError> {
    let trigger: ScheduleTrigger = serde_json::from_str(&row.trigger_json).map_err(|error| {
        ScheduleError::Refusal(format!(
            "Schedule {} has a corrupt trigger: {error}",
            row.id
        ))
    })?;
    Ok(ScheduleState {
        id: row.id,
        name: row.name,
        enabled: row.enabled,
        workspace_root: row.workspace_root,
        origin_session_id: row.origin_session_id,
        instruction: row.instruction,
        provider_id: row.provider_id,
        model_id: row.model_id,
        trigger,
    })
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
    // The firing session's pair is the schedule's own explicit
    // choice (both halves or neither) — never a default.
    let pair_text = |key: &str, cap: usize| -> Result<Option<String>, ScheduleError> {
        match record.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(text))
                if !text.trim().is_empty() && js_len(text) <= cap =>
            {
                Ok(Some(text.trim().to_owned()))
            }
            Some(_) => Err(refused(&format!(
                "Schedule {key} must be a non-empty string under {cap} characters."
            ))),
        }
    };
    let provider_id = pair_text("providerId", 256)?;
    let model_id = pair_text("modelId", 512)?;
    if provider_id.is_some() != model_id.is_some() {
        return Err(refused(
            "Schedule providerId and modelId must be given together.",
        ));
    }
    Ok(ScheduleState {
        id: id.to_owned(),
        name: name.to_owned(),
        enabled,
        workspace_root: workspace_root.to_owned(),
        origin_session_id,
        instruction: instruction.to_owned(),
        provider_id,
        model_id,
        trigger: ScheduleTrigger {
            adapter: adapter.to_owned(),
            options: serde_json::Value::Object(options.clone()),
        },
    })
}
