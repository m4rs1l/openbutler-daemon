use super::*;

/// The log table (`action === 'log'`, cli-main.ts L1091): `TIME` is the
/// first 16 characters of the stamp with its `T` turned into a space.
pub(super) fn run_lines(schedule_id: &str, runs: &[Value]) -> Vec<Value> {
    if runs.is_empty() {
        return vec![crate::shape::screen_line(
            "info",
            format!("No runs recorded for {schedule_id}."),
        )];
    }
    let rows: Vec<Vec<String>> = runs
        .iter()
        .map(|run| {
            let time = |value: &str| -> String {
                value.chars().take(16).collect::<String>().replace('T', " ")
            };
            let detail = match run["error"].as_str() {
                Some(error) => error.to_owned(),
                None => run["scheduledAt"]
                    .as_str()
                    .map(|at| format!("scheduled {}", time(at)))
                    .unwrap_or_default(),
            };
            vec![
                time(run["occurredAt"].as_str().unwrap_or_default()),
                run["kind"].as_str().unwrap_or_default().to_owned(),
                run["status"].as_str().unwrap_or_default().to_owned(),
                detail,
            ]
        })
        .collect();
    crate::shape::table_lines(&["TIME", "EVENT", "STATUS", "DETAIL"], &rows)
}

/// `log`: the schedule's run history, newest first, with the payload's
/// `scheduledAt` surfaced when the facts carry it.
pub(super) fn log_schedule(
    data_dir: &Path,
    request: &DaemonRequest,
    input: &Map<String, Value>,
) -> DaemonResponse {
    let schedule_id = match require_string(input.get("scheduleId"), "scheduleId", 64) {
        Ok(id) => id,
        Err(error) => return fail(request, error.to_string()),
    };
    let schedules = match load_schedules(data_dir) {
        Ok(schedules) => schedules,
        Err(error) => return fail(request, error.to_string()),
    };
    if !schedules
        .iter()
        .any(|candidate| candidate.id == schedule_id)
    {
        return fail(request, "Schedule does not exist.".to_owned());
    }
    let rows = match ledger::schedule_events(data_dir, &schedule_id, 50) {
        Ok(rows) => rows,
        Err(error) => return fail(request, error.to_string()),
    };
    let runs: Vec<Value> = rows
        .into_iter()
        .map(|event| {
            let mut run = json!({
                "eventId": event.id,
                "kind": event.kind,
                "status": event.status,
                "occurredAt": event.occurred_at,
                "receivedAt": event.received_at,
            });
            if let Some(scheduled_at) = event
                .payload
                .get("facts")
                .and_then(|facts| facts.get("scheduledAt"))
            {
                run["scheduledAt"] = scheduled_at.clone();
            }
            // The source's truthiness: an empty error string is omitted.
            if let Some(error) = event.error.filter(|text| !text.is_empty()) {
                run["error"] = Value::String(error);
            }
            run
        })
        .collect();
    let lines = run_lines(&schedule_id, &runs);
    success(
        request,
        json!({ "scheduleId": schedule_id, "runs": runs, "lines": lines }),
    )
}

/// `run`: queue one manual firing. The pump (next slice) consumes it;
/// this half only writes the event, exactly as `receiveEvent` did.
pub(super) fn run_schedule(
    host: &Host,
    data_dir: &Path,
    request: &DaemonRequest,
    input: &Map<String, Value>,
) -> DaemonResponse {
    let schedule_id = match require_string(input.get("scheduleId"), "scheduleId", 64) {
        Ok(id) => id,
        Err(error) => return fail(request, error.to_string()),
    };
    let schedules = match load_schedules(data_dir) {
        Ok(schedules) => schedules,
        Err(error) => return fail(request, error.to_string()),
    };
    let Some(schedule) = schedules
        .iter()
        .find(|candidate| candidate.id == schedule_id)
    else {
        return fail(request, "Schedule does not exist.".to_owned());
    };
    if !schedule.enabled {
        return fail(request, "Enable the schedule before running it.".to_owned());
    }
    let writer = match LedgerWriter::open(data_dir) {
        Ok(writer) => writer,
        Err(error) => return fail(request, error.to_string()),
    };
    let event = EventInput {
        source: "schedule:manual".to_owned(),
        kind: "schedule.requested".to_owned(),
        dedupe_key: format!("schedule:{schedule_id}:manual:{}", uuid::Uuid::new_v4()),
        workspace_root: Some(schedule.workspace_root.clone()),
        occurred_at: None,
        payload: json!({
            "scheduleId": schedule_id,
            "facts": {
                "requestedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            },
        }),
    };
    if let Err(error) = writer.insert_event(&event) {
        return fail(request, error.to_string());
    }
    // The queued event fires now — the pump is the only consumer
    // (legacy `receiveEvent` → `pumpEvents`).
    host.spawn_schedule_pump(data_dir);
    success(
        request,
        json!({
            "status": "queued",
            "scheduleId": schedule_id,
            "lines": [crate::shape::screen_line(
                "success",
                format!("Schedule {schedule_id} queued. Watch it with: openbutler schedule log {schedule_id}"),
            )],
        }),
    )
}
