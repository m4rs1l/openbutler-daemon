use super::crud::parse_instant;
use super::*;

/// Adapter-specific trigger validation with the source's exact messages.
pub(crate) fn validate_schedule_trigger(trigger: &ScheduleTrigger) -> Result<(), String> {
    let options = match &trigger.options {
        Value::Object(options) => options.clone(),
        _ => {
            return Err(format!(
                "Unknown background trigger adapter: {}",
                trigger.adapter
            ));
        }
    };
    let allowed: &[&[&str]] = match trigger.adapter.as_str() {
        "manual" => &[&[]],
        "interval" => &[&["everySeconds"]],
        "at" => &[&["at"]],
        "window" => &[&["from", "to"]],
        "daily" => &[&["at", "days"]],
        "filesystem" => &[&["path", "recursive", "debounceSeconds"]],
        "memory_pressure" => &[&["usedPercent", "sampleSeconds", "durationSeconds"]],
        _ => {
            return Err(format!(
                "Unknown background trigger adapter: {}",
                trigger.adapter
            ));
        }
    };
    let fields = allowed[0];
    for key in options.keys() {
        if !fields.contains(&key.as_str()) {
            return Err(format!(
                "{}.{key} is not a trigger option.",
                trigger.adapter
            ));
        }
    }

    match trigger.adapter.as_str() {
        "interval" => {
            integer_in_range(&options, "everySeconds", 10, 31_536_000)?;
        }
        "at" => {
            if !options
                .get("at")
                .and_then(Value::as_str)
                .is_some_and(|value| parse_instant(value).is_some())
            {
                return Err(
                    "at must be a server-local ISO timestamp (an explicit offset is converted at creation)."
                        .to_owned(),
                );
            }
        }
        "window" => {
            let from = options.get("from").and_then(Value::as_str);
            let to = options.get("to").and_then(Value::as_str);
            let from_ms = from
                .and_then(parse_instant)
                .map(|value| value.timestamp_millis());
            let to_ms = to
                .and_then(parse_instant)
                .map(|value| value.timestamp_millis());
            if from_ms.is_none() {
                return Err("window.from must be a server-local ISO timestamp.".to_owned());
            }
            if to_ms.is_none() {
                return Err("window.to must be a server-local ISO timestamp.".to_owned());
            }
            if to_ms <= from_ms {
                return Err("window.to must be later than window.from.".to_owned());
            }
        }
        "daily" => {
            let at_ok = options
                .get("at")
                .and_then(Value::as_str)
                .is_some_and(is_hh_mm);
            if !at_ok {
                return Err("daily.at must be \"HH:MM\" in server-local wall time.".to_owned());
            }
            if let Some(days) = options.get("days") {
                let list = days.as_array().filter(|list| !list.is_empty());
                let weekdays = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
                let all_valid = list.is_some_and(|list| {
                    list.iter().all(|day| {
                        day.as_str()
                            .is_some_and(|day| weekdays.contains(&day.to_lowercase().as_str()))
                    })
                });
                if !all_valid {
                    return Err(
                        "daily.days must be a non-empty list of mon,tue,wed,thu,fri,sat,sun."
                            .to_owned(),
                    );
                }
            }
        }
        "filesystem" => {
            let path_ok = options
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(is_absolute_path);
            if !path_ok {
                return Err("filesystem.path must be an absolute path.".to_owned());
            }
            if let Some(recursive) = options.get("recursive")
                && !recursive.is_boolean()
            {
                return Err("filesystem.recursive must be a boolean.".to_owned());
            }
            if options.contains_key("debounceSeconds") {
                integer_in_range(&options, "debounceSeconds", 1, 60)?;
            }
        }
        "memory_pressure" => {
            integer_in_range(&options, "usedPercent", 50, 99)?;
            if options.contains_key("sampleSeconds") {
                integer_in_range(&options, "sampleSeconds", 10, 3_600)?;
            }
            if options.contains_key("durationSeconds") {
                integer_in_range(&options, "durationSeconds", 10, 86_400)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// `requireInteger` with the source's single message shape.
fn integer_in_range(
    options: &Map<String, Value>,
    name: &str,
    min: u64,
    max: u64,
) -> Result<(), String> {
    let ok = options.get(name).is_some_and(|value| {
        value
            .as_u64()
            .is_some_and(|number| (min..=max).contains(&number))
    });
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{name} must be an integer between {min} and {max}."
        ))
    }
}

/// `^([01]\d|2[0-3]):[0-5]\d$`
fn is_hh_mm(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 5
        && bytes[2] == b':'
        && bytes.iter().filter(|byte| byte.is_ascii_digit()).count() == 4
        && (bytes[0] == b'0' || bytes[0] == b'1' || bytes[0] == b'2')
        && (bytes[0] != b'2' || bytes[1] <= b'3')
        && bytes[1].is_ascii_digit()
        && bytes[3] <= b'5'
        && bytes[4] <= b'9'
}
