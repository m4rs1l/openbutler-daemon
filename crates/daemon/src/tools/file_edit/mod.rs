//! `file_edit`: replace exact text or a whole line range inside an
//! existing UTF-8 text file, without rewriting it whole.
//!
//! Source: legacy `src/tools/file-edit.ts` (read 2026-11-28). Three modes,
//! exactly one per call; every edit is matched against the original content
//! and the write is atomic, so either all replacements land or the file is
//! untouched.

use std::path::Path;

use serde_json::{Value, json};

use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tools::file_text::{
    MAX_WRITE_BYTES, clip_path, diff_stat, inspect_integrity, read_text_file, resolve_file_path,
    split_lines, target_scope, validate_text_write, write_text_atomically,
};

const MAX_REPLACEMENTS: usize = 100;
const MAX_OCCURRENCE: i64 = 100_000;

pub fn create_file_edit_tool(workspace_root: &Path) -> ToolDefinition {
    let description = format!(
        "Edit an existing local UTF-8 text file without rewriting it whole. Three modes, exactly \
         one per call. (1) One replacement: `old` and `new`; `old` must match the current content \
         exactly, including whitespace. (2) Several replacements in one atomic write: `edits: \
         [{{old, new, occurrence?}}]`, all matched against the original content; an edit whose \
         `old` matches more than one place must name `occurrence`, and overlapping edits are \
         refused, so either every edit lands or the file is untouched. (3) A line range: \
         `startLine`, optional `endLine`, `anchor` (the exact current text of the start line) and \
         `newText` (1-based, inclusive) replaces those whole lines without reproducing their text. \
         Every mode reports the edited line(s), line counts, added/removed lines, and the sha256 \
         of the written text. Relative paths resolve against the session workspace ({}). Prefer \
         file_edit over file_write for targeted changes; use file_write only to create a file or \
         replace it completely.",
        workspace_root.display()
    );
    ToolDefinition {
        provider_id: "host".into(),
        name: "file_edit".into(),
        description,
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute or workspace-relative path of the existing file to edit." },
                "old": { "type": "string", "description": "Mode 1: exact text to find in the current file content, including whitespace." },
                "new": { "type": "string", "description": "Mode 1: replacement text; an empty string deletes the matched text." },
                "occurrence": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Mode 1: which 1-based occurrence of `old` to replace; defaults to the first.",
                },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_REPLACEMENTS,
                    "description": "Mode 2: replacements applied together. Each old is matched against the original content, and an old that appears more than once needs its own occurrence.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old": { "type": "string", "description": "Exact text to find." },
                            "new": { "type": "string", "description": "Replacement text; an empty string deletes it." },
                            "occurrence": { "type": "integer", "minimum": 1, "description": "Which 1-based match, when old is ambiguous." },
                        },
                        "required": ["old", "new"],
                        "additionalProperties": false,
                    },
                },
                "startLine": { "type": "integer", "minimum": 1, "description": "Mode 3: first line to replace, 1-based." },
                "endLine": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Mode 3: last line to replace, 1-based and inclusive; defaults to startLine.",
                },
                "anchor": {
                    "type": "string",
                    "description": "Mode 3, required: the exact current text of the startLine, without its line ending. It is checked before writing, so a stale line number cannot replace the wrong lines.",
                },
                "newText": { "type": "string", "description": "Mode 3: text that replaces those lines; empty deletes them." },
            },
            "required": ["path"],
            "additionalProperties": false,
        }),
        effect_json: r#"{"change":"modify","data":"sensitive","network":"none","reversible":"compensating","outbound":"none"}"#,
        max_result_chars: 16_000,
        scope: target_scope,
        execute: |context| -> ToolFuture {
            let context = context.clone();
            Box::pin(async move {
                match tokio::task::spawn_blocking(move || edit_file(&context)).await {
                    Ok(result) => result,
                    Err(error) => json!({
                        "status": "failed",
                        "error": format!("The file editor stopped unexpectedly ({error})."),
                    }),
                }
            })
        },
    }
}

struct Replacement {
    old: String,
    new: String,
    occurrence: Option<i64>,
    index: usize,
}

struct Resolved {
    start: usize,
    end: usize,
    text: String,
    index: usize,
    occurrence: i64,
    occurrences: usize,
}

fn edit_file(context: &ToolCallContext) -> Value {
    let source = context
        .input
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if source.is_empty() {
        return json!({ "status": "invalid", "error": "path must be a non-empty string." });
    }

    let single = context.input.get("old").is_some_and(Value::is_string)
        || context.input.get("new").is_some_and(Value::is_string)
        || context.input.get("occurrence").is_some();
    let ranged = context.input.get("startLine").is_some()
        || context.input.get("endLine").is_some()
        || context.input.get("newText").is_some();
    let multi = context.input.get("edits").is_some();
    if [single, ranged, multi]
        .iter()
        .filter(|chosen| **chosen)
        .count()
        != 1
    {
        return json!({
            "status": "invalid",
            "error": "Use exactly one mode: `old` with `new`, or `edits: [{old, new}]`, or `startLine`/`endLine` with `newText`.",
        });
    }

    let path = resolve_file_path(&source, &context.workspace_root);
    if let Some(failure) = crate::tools::file_text::refuse_resolved_state(context, &path) {
        return failure;
    }
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return json!({
                "status": "invalid",
                "path": clip_path(&path),
                "error": "file_edit needs an existing file; use file_write to create it.",
            });
        }
    };
    if !metadata.is_file() {
        return json!({
            "status": "invalid",
            "path": clip_path(&path),
            "error": "path must refer to a regular file.",
        });
    }
    if usize::try_from(metadata.len()).unwrap_or(usize::MAX) > MAX_WRITE_BYTES {
        return json!({
            "status": "too_large",
            "path": clip_path(&path),
            "sizeBytes": metadata.len(),
            "maxBytes": MAX_WRITE_BYTES,
        });
    }
    let original = match read_text_file(&context.data_dir, &path, MAX_WRITE_BYTES) {
        Ok(text) => text,
        Err(mut failure) => {
            // The edit path has its own sentence for a non-UTF-8 file.
            if failure.get("status").and_then(Value::as_str) == Some("unsupported") {
                failure["error"] = json!("Only UTF-8 text files can be edited.");
            }
            return failure;
        }
    };
    let content = original.content;

    let (next, mode, details) = if multi {
        match apply_edits(&content, context.input.get("edits")) {
            Ok((next, details)) => (next, "edits", details),
            Err(failure) => return with_path(failure, &path),
        }
    } else if ranged {
        match apply_range(&content, &context.input) {
            Ok((next, details)) => (next, "range", details),
            Err(failure) => return with_path(failure, &path),
        }
    } else {
        match apply_single(&content, &context.input) {
            Ok((next, details)) => (next, "replace", details),
            Err(failure) => return with_path(failure, &path),
        }
    };

    let (size_bytes, sha256) = match validate_text_write(&next) {
        Ok(validated) => validated,
        Err(failure) => return with_path(failure, &path),
    };
    let (errors, warnings) = inspect_integrity(Some(&content), &next);
    if !errors.is_empty() {
        return json!({
            "status": "integrity",
            "path": clip_path(&path),
            "errors": errors,
            "error": "The edit would damage the file; nothing was written.",
        });
    }
    if let Err(error) = write_text_atomically(&path, &next) {
        return json!({
            "status": "failed",
            "path": clip_path(&path),
            "error": format!("The file could not be written: {error}"),
        });
    }
    let mut result = json!({
        "status": "completed",
        "path": clip_path(&path),
        "mode": mode,
        "sizeBytes": size_bytes,
        "sha256": sha256,
        "oldLineCount": split_lines(&content).len(),
        "lineCount": split_lines(&next).len(),
    });
    if let Some(details) = details.as_object() {
        for (key, value) in details {
            result[key] = value.clone();
        }
    }
    if !warnings.is_empty() {
        result["integrityWarnings"] = json!(warnings);
    }
    if let Some((added, removed)) = diff_stat(&content, &next) {
        result["addedLines"] = json!(added);
        result["removedLines"] = json!(removed);
    }
    result
}

/// The mode dispatch of [`edit_file`] over already-read content:
/// exactly one of replace / edits / range, with the source's
/// validation sentences. The remote executor's translation layer
/// reuses it on content fetched from the origin, so the edit
/// semantics exist once.
pub(crate) fn apply_edit_modes(
    content: &str,
    input: &Value,
) -> Result<(String, &'static str, Value), Value> {
    let single = input.get("old").is_some_and(Value::is_string)
        || input.get("new").is_some_and(Value::is_string)
        || input.get("occurrence").is_some();
    let ranged = input.get("startLine").is_some()
        || input.get("endLine").is_some()
        || input.get("newText").is_some();
    let multi = input.get("edits").is_some();
    if [single, ranged, multi]
        .iter()
        .filter(|chosen| **chosen)
        .count()
        != 1
    {
        return Err(json!({
            "status": "invalid",
            "error": "Use exactly one mode: `old` with `new`, or `edits: [{old, new}]`, or `startLine`/`endLine` with `newText`.",
        }));
    }
    if multi {
        apply_edits(content, input.get("edits")).map(|(next, details)| (next, "edits", details))
    } else if ranged {
        apply_range(content, input).map(|(next, details)| (next, "range", details))
    } else {
        apply_single(content, input).map(|(next, details)| (next, "replace", details))
    }
}

/// Every position `needle` occurs at, in file order.
fn match_positions(content: &str, needle: &str) -> Vec<usize> {
    let mut positions = Vec::new();
    let mut start = 0usize;
    while let Some(found) = content[start..].find(needle) {
        let position = start + found;
        positions.push(position);
        start = position + needle.len();
    }
    positions
}

/// The 1-based line the first replaced character sits on.
fn line_at(content: &str, position: usize) -> usize {
    content[..position].matches('\n').count() + 1
}

fn with_path(mut failure: Value, path: &Path) -> Value {
    if failure.get("path").is_none() {
        failure["path"] = json!(clip_path(path));
    }
    failure
}

fn apply_single(content: &str, input: &Value) -> Result<(String, Value), Value> {
    let old = match input.get("old").and_then(Value::as_str) {
        Some(old) => old.to_owned(),
        None => return Err(json!({ "status": "invalid", "error": "old must be a string." })),
    };
    if old.is_empty() {
        return Err(json!({
            "status": "invalid",
            "error": "old must not be empty; file_write creates or replaces a whole file.",
        }));
    }
    let replacement = match input.get("new").and_then(Value::as_str) {
        Some(replacement) => replacement.to_owned(),
        None => return Err(json!({ "status": "invalid", "error": "new must be a string." })),
    };
    let occurrence = match input.get("occurrence") {
        Some(raw) => match raw.as_i64() {
            Some(value) if (1..=MAX_OCCURRENCE).contains(&value) => value,
            _ => {
                return Err(json!({
                    "status": "invalid",
                    "error": "occurrence must be a positive 1-based match number.",
                }));
            }
        },
        None => 1,
    };
    let positions = match_positions(content, &old);
    if positions.is_empty() {
        return Err(json!({
            "status": "no_match",
            "occurrences": 0,
            "error": "The exact `old` text was not found. file_read the current content and retry with text copied from it.",
        }));
    }
    if occurrence > positions.len() as i64 {
        return Err(json!({
            "status": "occurrence_out_of_range",
            "occurrences": positions.len(),
            "error": format!(
                "The file contains {} matching occurrence(s), so occurrence {occurrence} does not exist.",
                positions.len()
            ),
        }));
    }
    let position = positions[occurrence as usize - 1];
    let mut next = String::with_capacity(content.len());
    next.push_str(&content[..position]);
    next.push_str(&replacement);
    next.push_str(&content[position + old.len()..]);
    Ok((
        next,
        json!({
            "line": line_at(content, position),
            "occurrence": occurrence,
            "occurrences": positions.len(),
        }),
    ))
}

fn parse_replacements(value: Option<&Value>) -> Result<Vec<Replacement>, Value> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Err(json!({ "status": "invalid", "error": "edits must be a non-empty array." }));
    };
    if items.is_empty() {
        return Err(json!({ "status": "invalid", "error": "edits must be a non-empty array." }));
    }
    if items.len() > MAX_REPLACEMENTS {
        return Err(json!({
            "status": "invalid",
            "error": format!("edits holds at most {MAX_REPLACEMENTS} replacements."),
        }));
    }
    let mut parsed = Vec::with_capacity(items.len());
    for (index, raw) in items.iter().enumerate() {
        let Some(record) = raw.as_object() else {
            return Err(json!({
                "status": "invalid",
                "error": format!("edits[{index}] must be an object with old and new."),
            }));
        };
        let Some(old) = record.get("old").and_then(Value::as_str) else {
            return Err(json!({
                "status": "invalid",
                "error": format!("edits[{index}].old must be a non-empty string."),
            }));
        };
        if old.is_empty() {
            return Err(json!({
                "status": "invalid",
                "error": format!("edits[{index}].old must be a non-empty string."),
            }));
        }
        let Some(new) = record.get("new").and_then(Value::as_str) else {
            return Err(json!({
                "status": "invalid",
                "error": format!("edits[{index}].new must be a string."),
            }));
        };
        let occurrence = match record.get("occurrence") {
            None => None,
            Some(raw) => match raw.as_i64() {
                Some(value) if (1..=MAX_OCCURRENCE).contains(&value) => Some(value),
                _ => {
                    return Err(json!({
                        "status": "invalid",
                        "error": format!(
                            "edits[{index}].occurrence must be a positive 1-based match number."
                        ),
                    }));
                }
            },
        };
        parsed.push(Replacement {
            old: old.to_owned(),
            new: new.to_owned(),
            occurrence,
            index,
        });
    }
    Ok(parsed)
}

fn apply_edits(content: &str, raw: Option<&Value>) -> Result<(String, Value), Value> {
    let edits = parse_replacements(raw)?;
    let mut resolved: Vec<Resolved> = Vec::with_capacity(edits.len());
    for edit in edits {
        let positions = match_positions(content, &edit.old);
        if positions.is_empty() {
            return Err(json!({
                "status": "no_match",
                "edit": edit.index + 1,
                "occurrences": 0,
                "error": format!(
                    "edits[{}] was not found in the current content. file_read the file and retry with text copied from it. Nothing was written.",
                    edit.index
                ),
            }));
        }
        if edit.occurrence.is_none() && positions.len() > 1 {
            return Err(json!({
                "status": "ambiguous",
                "edit": edit.index + 1,
                "occurrences": positions.len(),
                "error": format!(
                    "edits[{}] matches {} places; add its occurrence so the edit is unambiguous. Nothing was written.",
                    edit.index,
                    positions.len()
                ),
            }));
        }
        let occurrence = edit.occurrence.unwrap_or(1);
        if occurrence > positions.len() as i64 {
            return Err(json!({
                "status": "occurrence_out_of_range",
                "edit": edit.index + 1,
                "occurrences": positions.len(),
                "error": format!(
                    "edits[{}] names occurrence {occurrence}, but the file has {} match(es). Nothing was written.",
                    edit.index,
                    positions.len()
                ),
            }));
        }
        let start = positions[occurrence as usize - 1];
        resolved.push(Resolved {
            start,
            end: start + edit.old.len(),
            text: edit.new,
            index: edit.index,
            occurrence,
            occurrences: positions.len(),
        });
    }
    // Overlapping edits are ambiguous: the second would apply to text the
    // first already replaced.
    let mut by_position: Vec<usize> = (0..resolved.len()).collect();
    by_position.sort_by_key(|index| resolved[*index].start);
    for window in by_position.windows(2) {
        let previous = &resolved[window[0]];
        let current = &resolved[window[1]];
        if current.start < previous.end {
            return Err(json!({
                "status": "invalid",
                "error": format!(
                    "edits[{}] and edits[{}] overlap. Nothing was written.",
                    previous.index, current.index
                ),
            }));
        }
    }
    let mut next = content.to_owned();
    for index in by_position.iter().rev() {
        let edit = &resolved[*index];
        next.replace_range(edit.start..edit.end, &edit.text);
    }
    let applied: Vec<Value> = by_position
        .iter()
        .map(|index| {
            let edit = &resolved[*index];
            json!({
                "edit": edit.index + 1,
                "line": line_at(content, edit.start),
                "occurrence": edit.occurrence,
                "occurrences": edit.occurrences,
            })
        })
        .collect();
    Ok((next, json!({ "applied": resolved.len(), "edits": applied })))
}

fn apply_range(content: &str, input: &Value) -> Result<(String, Value), Value> {
    let Some(start_line) = input.get("startLine") else {
        return Err(json!({
            "status": "invalid",
            "error": "startLine must be a positive 1-based line number.",
        }));
    };
    let Some(first) = start_line.as_i64().filter(|value| *value >= 1) else {
        return Err(json!({
            "status": "invalid",
            "error": "startLine must be a positive 1-based line number.",
        }));
    };
    let Some(new_text) = input.get("newText").and_then(Value::as_str) else {
        return Err(json!({
            "status": "invalid",
            "error": "newText must be a string; use \"\" to delete the lines.",
        }));
    };
    let last = match input.get("endLine") {
        None => first,
        Some(raw) => match raw.as_i64() {
            Some(value) if value >= first => value,
            _ => {
                return Err(json!({
                    "status": "invalid",
                    "error": "endLine must be a line number at or after startLine.",
                }));
            }
        },
    };
    let Some(anchor) = input
        .get("anchor")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Err(json!({
            "status": "invalid",
            "error": "Range edits need `anchor`: the exact current text of the startLine. Line numbers alone can point at the wrong lines after an earlier change.",
        }));
    };
    // Replace whole lines in the file's own line ending, so a CRLF file
    // stays CRLF and the replacement text never mixes conventions.
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let lines: Vec<&str> = content.split(eol).collect();
    if first > lines.len() as i64 {
        return Err(json!({
            "status": "line_out_of_range",
            "lineCount": lines.len(),
            "error": format!(
                "startLine {first} is past the last line ({}). Nothing was written.",
                lines.len()
            ),
        }));
    }
    if last > lines.len() as i64 {
        return Err(json!({
            "status": "line_out_of_range",
            "lineCount": lines.len(),
            "error": format!(
                "endLine {last} is past the last line ({}). Nothing was written.",
                lines.len()
            ),
        }));
    }
    let actual = lines[first as usize - 1];
    if actual != anchor {
        return Err(json!({
            "status": "stale_range",
            "line": first,
            "actual": actual.chars().take(300).collect::<String>(),
            "error": format!(
                "Line {first} is not the anchor text; the file changed since it was read. Nothing was written."
            ),
        }));
    }
    let replacement: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        split_lines(new_text)
    };
    let mut next_lines: Vec<&str> = Vec::new();
    next_lines.extend_from_slice(&lines[..first as usize - 1]);
    next_lines.extend_from_slice(&replacement);
    next_lines.extend_from_slice(&lines[last as usize..]);
    Ok((
        next_lines.join(eol),
        json!({
            "startLine": first,
            "endLine": last,
            "linesReplaced": last - first + 1,
            "line": first,
        }),
    ))
}
