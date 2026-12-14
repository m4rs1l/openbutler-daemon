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

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Byte length of the token-char run at the start of `bytes`. Token
/// chars are ASCII, and ASCII bytes never occur inside a multibyte
/// UTF-8 sequence, so the run end is always a char boundary.
/// Every offset in this module is a byte offset into the string it
/// slices — never a char count, never an index into a transformed
/// (e.g. lowercased) copy, whose byte lengths can differ.
fn token_run_bytes(bytes: &[u8], extra: impl Fn(u8) -> bool) -> usize {
    bytes
        .iter()
        .position(|byte| !(is_token_byte(*byte) || extra(*byte)))
        .unwrap_or(bytes.len())
}

/// First occurrence of an ASCII `needle` in `haystack`, compared
/// case-insensitively, at or after byte `from`. ASCII bytes never
/// occur inside a multibyte UTF-8 sequence, so a match starts and
/// ends on char boundaries of the original text.
fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack[from..]
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|offset| offset + from)
}

fn scrub_prefixed(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(prefix) {
        let boundary = index == 0 || !rest[..index].chars().next_back().is_some_and(is_token_char);
        out.push_str(&rest[..index]);
        let tail = &rest[index + prefix.len()..];
        let length = token_run_bytes(tail.as_bytes(), |_| false);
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
    const BEARER: &[u8] = b"bearer ";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(start) = find_ascii_case_insensitive(bytes, BEARER, cursor) {
        out.push_str(&text[cursor..start]);
        let tail_start = start + BEARER.len();
        let length = token_run_bytes(&bytes[tail_start..], |byte| byte == b'.');
        if length >= 8 {
            out.push_str("[redacted]");
            cursor = tail_start + length;
        } else {
            out.push_str(&text[start..tail_start]);
            cursor = tail_start;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn scrub_cookie(text: &str) -> String {
    const COOKIE: &str = "openbutler_web=";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(COOKIE) {
        out.push_str(&rest[..index]);
        let tail = &rest[index + COOKIE.len()..];
        // The value runs to the next `;` or whitespace; `find` yields
        // its byte length directly, multibyte values included.
        let end = tail
            .find(|char: char| char.is_whitespace() || char == ';')
            .unwrap_or(tail.len());
        out.push_str("openbutler_web=[redacted]");
        rest = &tail[end..];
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
