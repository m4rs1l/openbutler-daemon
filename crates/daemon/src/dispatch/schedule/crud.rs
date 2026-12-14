use super::*;

/// add/update: parse, validate, canonicalise, insert or replace — the
/// source order, so the first failing rule is the message the client sees.
pub(super) fn add_or_update(
    schedules: &mut Vec<ScheduleState>,
    input: &Map<String, Value>,
    data_dir: &std::path::Path,
) -> Result<Value, String> {
    let Some(schedule_input) = input.get("schedule").and_then(Value::as_object) else {
        return Err("schedule must be an object.".to_owned());
    };
    let workspace_root = input.get("workspaceRoot").and_then(Value::as_str);
    let mut raw = schedule_input.clone();
    if raw.get("workspaceRoot").is_none() {
        let Some(root) = workspace_root else {
            return Err("A schedule needs a directory: set workspaceRoot.".to_owned());
        };
        raw.insert("workspaceRoot".to_owned(), Value::String(root.to_owned()));
    }

    let action_is_add = input.get("action").and_then(Value::as_str) == Some("add");
    let has_id = raw
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    if action_is_add && !has_id {
        let name = raw
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let taken: BTreeSet<String> = schedules
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect();
        raw.insert(
            "id".to_owned(),
            Value::String(generate_schedule_id(&name, &taken)?),
        );
    }
    let existing = if action_is_add {
        None
    } else {
        raw.get("id")
            .and_then(Value::as_str)
            .and_then(|id| schedules.iter().find(|c| c.id == id))
    };
    if raw.get("originSessionId").is_none() {
        // No sender session on the wire in this build: the source falls
        // back to `senderSessionId ?? ''`, and there is no sender here.
        let origin = existing
            .map(|schedule| schedule.origin_session_id.clone())
            .unwrap_or_default();
        raw.insert("originSessionId".to_owned(), Value::String(origin));
    }
    // An update that names no pair keeps the schedule's own: the
    // firing session runs on the pair the schedule was created with,
    // never on a default.
    if raw.get("providerId").is_none()
        && raw.get("modelId").is_none()
        && let Some(existing) = existing
    {
        if let Some(provider) = &existing.provider_id {
            raw.insert("providerId".to_owned(), Value::String(provider.clone()));
        }
        if let Some(model) = &existing.model_id {
            raw.insert("modelId".to_owned(), Value::String(model.clone()));
        }
    }

    let record: Map<String, Value> = raw;
    let mut schedule =
        parse_schedule_state(&Value::Object(record)).map_err(|error| error.to_string())?;
    schedule.trigger = normalize_schedule_trigger(schedule.trigger);
    validate_schedule_trigger(&schedule.trigger)?;
    schedule.workspace_root =
        crate::state::canonical_scope_root(&schedule.workspace_root, data_dir)?;

    let index = schedules
        .iter()
        .position(|candidate| candidate.id == schedule.id);
    match (action_is_add, index) {
        (true, Some(_)) => return Err("A schedule with that id already exists.".to_owned()),
        (false, None) => return Err("Schedule does not exist.".to_owned()),
        (true, None) => schedules.push(schedule.clone()),
        (false, Some(at)) => schedules[at] = schedule.clone(),
    }
    serde_json::to_value(&schedule).map_err(|error| error.to_string())
}

/// `generateScheduleId`: readable slug plus four hex characters, never
/// colliding with a taken id.
fn generate_schedule_id(name: &str, taken: &BTreeSet<String>) -> Result<String, String> {
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug.truncate(32);
    let slug = if slug.is_empty() { "schedule" } else { &slug };
    loop {
        let mut bytes = [0u8; 2];
        // An OS randomness failure propagates instead of inventing an id
        // from a weaker source.
        getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
        let id = format!("{slug}-{:04x}", u16::from_be_bytes(bytes));
        if !taken.contains(&id) {
            return Ok(id);
        }
    }
}

/// Normalise a submitted trigger to its stored form: an ISO value that
/// carries an explicit offset becomes a server-local `YYYY-MM-DDTHH:MM`,
/// so every later reader compares like with like.
fn normalize_schedule_trigger(mut trigger: ScheduleTrigger) -> ScheduleTrigger {
    if let Value::Object(options) = &mut trigger.options {
        for key in ["at", "from", "to"] {
            let Some(Value::String(text)) = options.get(key).cloned() else {
                continue;
            };
            if !has_offset(text.as_str()) {
                continue;
            }
            let Some(parsed) = parse_instant(text.as_str()) else {
                continue;
            };
            let local = parsed.with_timezone(&Local);
            options.insert(
                key.to_owned(),
                Value::String(local.format("%Y-%m-%dT%H:%M").to_string()),
            );
        }
    }
    trigger
}

/// The source regex `(?:Z|[+-]\d{2}:?\d{2})$`.
fn has_offset(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.last() == Some(&b'Z') {
        return true;
    }
    bytes.len() >= 6
        && matches!(bytes[bytes.len() - 6], b'+' | b'-')
        && bytes[bytes.len() - 5..].iter().all(u8::is_ascii_digit)
}

/// `Date.parse` for the formats a schedule actually carries: RFC 3339
/// with an offset, or a naive local datetime. Anything else is not a
/// timestamp here.
pub(super) fn parse_instant(value: &str) -> Option<DateTime<Local>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Local));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(value, format) {
            return Local.from_local_datetime(&parsed).single();
        }
    }
    None
}
