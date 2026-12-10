//! Credential scrubbing: key-name and shape-based redaction.

use serde_json::{Map, Value, json};

const SECRET_KEY: &[&str] = &[
    "key",
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "cookie",
    "credential",
];

/// Replaces anything that looks like a credential, by key name or shape.
pub fn redact(value: &Value, key: Option<&str>) -> Value {
    if let Some(key) = key
        && SECRET_KEY
            .iter()
            .any(|secret| key.to_lowercase().contains(secret))
    {
        return json!("[redacted]");
    }
    match value {
        Value::String(text) => json!(redact_text(text)),
        Value::Array(items) => Value::Array(items.iter().map(|item| redact(item, None)).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (entry_key, entry_value) in map {
                out.insert(entry_key.clone(), redact(entry_value, Some(entry_key)));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub(super) fn redact_object(map: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in map {
        out.insert(key.clone(), redact(value, Some(key)));
    }
    out
}

/// The value shapes the source scrubs: provider keys, bearer [redacted], the web
/// cookie, and any bare 32+ character run.
fn redact_text(text: &str) -> String {
    let mut out = text.to_owned();
    for prefix in ["sk-", "pk-", "rk-"] {
        out = scrub_prefixed(&out, prefix);
    }
    out = scrub_bearer(&out);
    out = scrub_cookie(&out);
    scrub_long_run(&out)
}

fn is_token_char(char: char) -> bool {
    char.is_ascii_alphanumeric() || char == '_' || char == '-'
}

fn scrub_prefixed(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(prefix) {
        let boundary = index == 0 || !rest[..index].chars().next_back().is_some_and(is_token_char);
        out.push_str(&rest[..index]);
        let tail = &rest[index + prefix.len()..];
        let length = tail.chars().take_while(|char| is_token_char(*char)).count();
        if boundary && length >= 8 {
            out.push_str("[redacted]");
            rest = &tail[length..];
        } else {
            out.push_str(prefix);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn scrub_bearer(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(index) = lower[cursor..].find("bearer ") {
        let start = cursor + index;
        out.push_str(&text[cursor..start]);
        let tail = &text[start + "bearer ".len()..];
        let length = tail
            .chars()
            .take_while(|char| is_token_char(*char) || *char == '.')
            .count();
        if length >= 8 {
            out.push_str("[redacted]");
            cursor = start + "bearer ".len() + length;
        } else {
            out.push_str(&text[start..start + "bearer ".len()]);
            cursor = start + "bearer ".len();
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn scrub_cookie(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("openbutler_web=") {
        out.push_str(&rest[..index]);
        let tail = &rest[index + "openbutler_web=".len()..];
        let length = tail
            .chars()
            .take_while(|char| !char.is_whitespace() && *char != ';')
            .count();
        out.push_str("openbutler_web=[redacted]");
        rest = &tail[length..];
    }
    out.push_str(rest);
    out
}

fn scrub_long_run(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for char in text.chars() {
        if is_token_char(char) {
            run.push(char);
            continue;
        }
        if run.chars().count() >= 32 {
            out.push_str("[redacted]");
        } else {
            out.push_str(&run);
        }
        run.clear();
        out.push(char);
    }
    if run.chars().count() >= 32 {
        out.push_str("[redacted]");
    } else {
        out.push_str(&run);
    }
    out
}
