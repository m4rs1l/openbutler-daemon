//! Shared value-shape utilities, organized by concern.
//!
//! The leaf checks both the settings schema and the schedule store
//! validate against, split by what they shape: JSON values (`json`),
//! id tokens and paths (`ids`), number/byte formatting (`format`),
//! screen lines (`screen`) and grapheme-safe text cuts (`text`).
//! Re-exported flat at `crate::shape::*` so call sites read one home;
//! `tests` pin the formatting rules.

mod format;
mod ids;
mod json;
mod screen;
mod text;

pub(crate) use format::{format_bytes, to_fixed};
pub(crate) use ids::{is_absolute_path, is_id_token};
pub(crate) use json::{as_record, js_len, json_size};
pub(crate) use screen::{kv_line, screen_line, section_line, table_lines};
pub(crate) use text::{slice_chars, slice_utf16};

#[cfg(test)]
mod tests;
