use super::*;

/// `list`: every stored schedule with its adapter status, durable
/// runtime, and the one-line description.
pub(super) fn list_schedules(
    host: &Host,
    data_dir: &Path,
    request: &DaemonRequest,
) -> DaemonResponse {
    let schedules = match load_schedules(data_dir) {
        Ok(schedules) => schedules,
        Err(error) => return fail(request, error.to_string()),
    };
    let reader = match StateReader::open(data_dir) {
        Ok(reader) => reader,
        Err(error) => return fail(request, error.to_string()),
    };
    let statuses: std::collections::HashMap<String, engine::ScheduleStatus> = {
        let installed = host.scheduler();
        installed
            .as_ref()
            .map(|runner| {
                runner
                    .list_statuses()
                    .into_iter()
                    .map(|entry| (entry.id.clone(), entry))
                    .collect()
            })
            .unwrap_or_default()
    };
    let now = chrono::Utc::now().timestamp_millis();
    let entries: Vec<Value> = schedules
        .iter()
        .map(|schedule| {
            let status = statuses.get(&schedule.id);
            let runtime = engine::read_schedule_runtime(&schedule.id, |key| reader.get(key));
            let description = engine::describe_schedule(
                schedule,
                now,
                engine::read_trigger_due(schedule, |key| reader.get(key)),
            );
            let mut entry = serde_json::to_value(schedule).unwrap_or(Value::Null);
            entry["adapterState"] = status
                .map(|entry| serde_json::to_value(entry.state).unwrap_or(Value::Null))
                .unwrap_or_else(|| Value::String("idle".to_owned()));
            if let Some(error) = status.and_then(|entry| entry.error.as_ref()) {
                entry["adapterError"] = Value::String(error.clone());
            }
            if let Ok(serialized) = serde_json::to_value(runtime) {
                entry["runtime"] = serialized;
            }
            if let Ok(serialized) = serde_json::to_value(description) {
                entry["schedule"] = serialized;
            }
            entry
        })
        .collect();
    let lines = schedule_lines(&entries, now);
    success(request, json!({ "schedules": entries, "lines": lines }))
}

/// The source's schedule table (`renderScheduleRows`, cli-main.ts L1022):
/// the state derivation, `LAST` as `<result> <age> ago`, and one warn line
/// per schedule that carries a problem.
fn schedule_lines(entries: &[Value], now: i64) -> Vec<Value> {
    if entries.is_empty() {
        return vec![crate::shape::screen_line(
            "info",
            "No schedules are configured. Ask OpenButler to create one, or use `openbutler schedule add <schedule.json>`.",
        )];
    }
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            let runtime = &entry["runtime"];
            let adapter_state = entry["adapterState"].as_str().unwrap_or("idle");
            let adapter_error = entry["adapterError"].as_str();
            let status = runtime["status"].as_str().unwrap_or("idle");
            let status_error = runtime["statusError"].as_str();
            let state = if !entry["enabled"].as_bool().unwrap_or(true) {
                "disabled"
            } else if adapter_error.is_some() || status_error.is_some() {
                "error"
            } else if status == "running" {
                "running"
            } else if adapter_state == "completed" {
                "completed"
            } else {
                "idle"
            };
            let last = match (
                runtime["lastResult"].as_str(),
                runtime["lastRunAt"].as_i64(),
            ) {
                (Some(result), Some(at)) => format!("{result} {} ago", schedule_age(now - at)),
                _ => "-".to_owned(),
            };
            vec![
                entry["id"].as_str().unwrap_or_default().to_owned(),
                entry["name"].as_str().unwrap_or_default().to_owned(),
                state.to_owned(),
                entry["trigger"]["adapter"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                entry["schedule"]["human"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                last,
                runtime["runCount"].as_i64().unwrap_or(0).to_string(),
            ]
        })
        .collect();
    let mut lines = crate::shape::table_lines(
        &["ID", "NAME", "STATE", "TRIGGER", "SCHEDULE", "LAST", "RUNS"],
        &rows,
    );
    for entry in entries {
        let problem = entry["adapterError"]
            .as_str()
            .or(entry["runtime"]["statusError"].as_str())
            .or(entry["runtime"]["lastError"].as_str());
        if let Some(problem) = problem {
            lines.push(crate::shape::screen_line(
                "warn",
                format!("{}: {problem}", entry["id"].as_str().unwrap_or_default()),
            ));
        }
    }
    lines
}

/// `formatScheduleAge` (tools/schedule.ts L1): seconds, minutes, then
/// `h m`/`d h` pairs.
fn schedule_age(milliseconds: i64) -> String {
    let seconds = (milliseconds.max(0) as f64 / 1000.0).round() as i64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 48 {
        return format!("{}h {}m", hours, minutes % 60);
    }
    format!("{}d {}h", hours / 24, hours % 24)
}
