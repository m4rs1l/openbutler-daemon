//! `schedule.manage`: the schedule actions over their own store.
//!
//! Source: `daemon-host.ts` `schedule.manage` → `schedule-service.ts`
//! `executeBackground` (read 2026-11-16, the runtime half re-read
//! 2026-11-18). This slice owns every action: capabilities, the CRUD
//! persisted as rows in `openbutler_schedules` (a legacy `schedules.json`
//! imports once; schedules left the settings file entirely — design ruling
//! 2026-11-18), and the runtime half `run`,
//! `list`, `log`. The pump that consumes a queued `run` event is the
//! next slice.

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use serde_json::{Map, Value, json};

use super::Host;
use crate::dispatch::{envelope_failure, envelope_success};
use crate::ledger::{self, EventInput, LedgerWriter, StateReader};
use crate::schedule as engine;
use crate::shape::is_absolute_path;
use crate::state::schedules::{
    ScheduleState, ScheduleTrigger, load as load_schedules, parse_schedule_state,
    save as save_schedules,
};

use openbutler_protocol::payload::require_string;
use openbutler_protocol::{DaemonRequest, DaemonResponse};

mod capabilities;
mod crud;
mod lifecycle;
mod list;
mod log_run;
mod validate;

pub(crate) use lifecycle::{cancel_pending_schedule_events, persistent_lane_key};
pub(crate) use validate::validate_schedule_trigger;

use capabilities::capabilities;
use crud::add_or_update;
use list::list_schedules;
use log_run::{log_schedule, run_schedule};
/// The single dispatch point for `schedule.manage`.
pub(crate) fn handle_schedule_manage(
    host: &Host,
    data_dir: &Path,
    request: &DaemonRequest,
) -> DaemonResponse {
    let Some(input) = request.get("input").and_then(Value::as_object) else {
        return fail(request, "input must be an object.".to_owned());
    };
    let action = input_action(input);
    if action == "capabilities" {
        return success(request, json!({ "adapters": capabilities() }));
    }
    // The runtime half, in the source's order: list, log, then the
    // scheduleId-gated run — before the CRUD below.
    if action == "list" {
        return list_schedules(host, data_dir, request);
    }
    if action == "log" {
        return log_schedule(data_dir, request, input);
    }
    if action == "run" {
        return run_schedule(host, data_dir, request, input);
    }

    let mut schedules = match load_schedules(data_dir) {
        Ok(schedules) => schedules,
        Err(error) => return fail(request, error.to_string()),
    };

    match action.as_str() {
        "add" | "update" => match add_or_update(&mut schedules, input, data_dir) {
            Ok(schedule) => {
                if let Err(error) = save_schedules(data_dir, &schedules) {
                    return fail(request, error.to_string());
                }
                reload_runner(host, &schedules);
                let schedule_id = schedule
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let runtime = runtime_status(host, &schedule_id);
                // The source prints `describe(saved).human` in its save
                // sentence; compose it here so no client does.
                let human = match StateReader::open(data_dir) {
                    Ok(reader) => schedules
                        .iter()
                        .find(|candidate| candidate.id == schedule_id)
                        .map(|stored| {
                            engine::describe_schedule(
                                stored,
                                chrono::Utc::now().timestamp_millis(),
                                engine::read_trigger_due(stored, |key| reader.get(key)),
                            )
                            .human
                        })
                        .unwrap_or_default(),
                    Err(_) => String::new(),
                };
                let mut body = json!({
                    "status": status_word(&runtime),
                    "schedule": schedule,
                    "saved": true,
                    "lines": [crate::shape::screen_line(
                        "success",
                        format!("Schedule {schedule_id} saved ({human}). Timers are live."),
                    )],
                });
                attach_runtime(&mut body, runtime);
                success(request, body)
            }
            Err(error) => fail(request, error),
        },
        "remove" | "enable" | "disable" => {
            let schedule_id = match require_string(input.get("scheduleId"), "scheduleId", 64) {
                Ok(id) => id,
                Err(error) => return fail(request, error.to_string()),
            };
            let Some(index) = schedules
                .iter()
                .position(|candidate| candidate.id == schedule_id)
            else {
                return fail(request, "Schedule does not exist.".to_owned());
            };
            match action.as_str() {
                "remove" => {
                    schedules.remove(index);
                }
                "enable" => schedules[index].enabled = true,
                _ => schedules[index].enabled = false,
            }
            if let Err(error) = save_schedules(data_dir, &schedules) {
                return fail(request, error.to_string());
            }
            reload_runner(host, &schedules);
            let sentence = match action.as_str() {
                "remove" => {
                    format!("Schedule {schedule_id} removed. Run history stays in the ledger.")
                }
                "enable" => format!("Schedule {schedule_id} enabled."),
                _ => format!("Schedule {schedule_id} disabled."),
            };
            let runtime = runtime_status(host, &schedule_id);
            let mut body = json!({ "status": status_word(&runtime), "scheduleId": schedule_id, "saved": true, "lines": [crate::shape::screen_line("success", sentence)] });
            attach_runtime(&mut body, runtime);
            success(request, body)
        }
        other => fail(request, format!("Unknown schedule action: {other}")),
    }
}
/// `String(input.action ?? '')` — a missing action is the empty string,
/// which falls through every branch below and names itself.
fn input_action(input: &Map<String, Value>) -> String {
    match input.get("action") {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}
fn success(request: &DaemonRequest, result: Value) -> DaemonResponse {
    envelope_success(&request.id, result)
}

fn fail(request: &DaemonRequest, error: String) -> DaemonResponse {
    envelope_failure(&request.id, &error)
}

// ------------------------------------------------------- the runtime half

/// Reload the installed runner after a store change (the source awaits
/// `scheduler.reload` before reading the status back). No runner yet:
/// nothing to reload — the response then carries no `runtime`, which is
/// the source's JSON for `undefined`.
fn reload_runner(host: &Host, schedules: &[ScheduleState]) {
    let installed = host.scheduler();
    if let Some(runner) = installed.as_ref() {
        runner.reload(schedules.to_vec());
    }
}

/// The runner's status for one schedule, if the boot wired one.
fn runtime_status(host: &Host, schedule_id: &str) -> Option<engine::ScheduleStatus> {
    let installed = host.scheduler();
    installed
        .as_ref()?
        .list_statuses()
        .into_iter()
        .find(|entry| entry.id == schedule_id)
}

/// `status: runtime?.state === 'error' ? 'error' : 'completed'`.
fn status_word(runtime: &Option<engine::ScheduleStatus>) -> &'static str {
    match runtime.as_ref().map(|entry| entry.state) {
        Some(engine::TriggerState::Error) => "error",
        _ => "completed",
    }
}

/// The source's `runtime` property: present when the runner knows the
/// id, absent (undefined) when it does not.
fn attach_runtime(body: &mut Value, runtime: Option<engine::ScheduleStatus>) {
    if let Some(runtime) = runtime
        && let Ok(serialized) = serde_json::to_value(runtime)
    {
        body["runtime"] = serialized;
    }
}
