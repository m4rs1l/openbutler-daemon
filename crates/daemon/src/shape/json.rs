use serde_json::{Map, Value};

/// The record check behind every `typeof x === 'object' && x !== null &&
/// !Array.isArray(x)` in the source.
pub(crate) fn as_record(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// JS `String.length`: UTF-16 code units — the one authority lives in
/// the protocol crate (`envelope::js_length`); this alias keeps the
/// daemon's 17 call sites reading the shared name.
pub(crate) use openbutler_protocol::envelope::js_length as js_len;

/// The compact JSON size the source measures with `JSON.stringify`.
pub(crate) fn json_size(value: &Value) -> Result<usize, String> {
    serde_json::to_string(value)
        .map(|text| text.len())
        .map_err(|error| error.to_string())
}
