//! `file_read`: a bounded directory listing or a paged read of a UTF-8
//! text file, including pattern mode.
//!
//! Source: legacy `src/tools/file-read.ts` (read 2026-11-28). Deliberate
//! scope for this port: text and directories only. The source also handed
//! images, audio, video and PDFs to a modality-aware model, resolved
//! clipboard/URL sources, and pre-authorised memory and skill files; none of
//! those inputs exist in this build, so a binary file is refused with the
//! source's own sentence instead of being silently mis-read.

use std::fs;
use std::path::Path;

use regex::Regex;
use serde_json::{Value, json};

use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tools::file_text::{
    MAX_OTHER_MEDIA_BYTES, MAX_TEXT_FILE_BYTES, read_text_file, resolve_file_path,
    slice_code_points, split_lines, target_scope,
};

/// The source's per-call line/entry ceiling.
const MAX_FILE_READ_LINES: usize = 5_000;
/// One page never carries more than this many code points.
const MAX_CONTENT_CODE_POINTS: usize = 30_000;
/// A directory listing page defaults to (and never exceeds) this many entries.
const MAX_DIRECTORY_ENTRIES: usize = 500;
/// Shallow child stat cap for a directory entry's `filesBytes`.
const MAX_DIR_CHILD_STAT: usize = 500;
/// Pattern mode returns at most this many matching lines per call.
const MAX_PATTERN_MATCHES: usize = 100;
/// A matched line longer than this is clipped, so one minified file cannot flood the result.
const MAX_PATTERN_LINE_CHARS: usize = 400;
/// The inline budget this tool raises above the pipeline default: it pages
/// its own output, so the generic cut must not shorten a requested page.
pub const MAX_READ_RESULT_CHARS: usize = 64_000;

/// Builds the tool. The description carries the live workspace, like the
/// command tool's does.
pub fn create_file_read_tool(workspace_root: &Path) -> ToolDefinition {
    let description = format!(
        "Read a directory listing or a bounded range of a local UTF-8 text file. offset is a \
         1-based line/entry number and limit is a line/entry count. Directory entries carry sizes \
         and modification times; directories additionally report the byte total of their direct \
         files (filesBytes, capped scan) and child entry counts. If a text result has \
         nextCharacterOffset, continue by repeating the same offset/limit and passing that value \
         as characterOffset; when nextOffset is returned, continue at that line with \
         characterOffset 0. sha256 always covers the complete on-disk text file, even when content \
         is paged. Paths resolve against the session workspace ({}). Use pattern mode instead of \
         shelling out to grep: it reports where the matches are and shows their neighbourhood in \
         one call.",
        workspace_root.display()
    );
    ToolDefinition {
        provider_id: "host".into(),
        name: "file_read".into(),
        description,
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "An absolute or workspace-relative file or directory path.",
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional 1-based line or directory-entry offset; defaults to 1.",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_FILE_READ_LINES,
                    "description": "Optional maximum number of lines or directory entries to return.",
                },
                "characterOffset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional 0-based Unicode code-point offset within the selected text line range; use nextCharacterOffset to continue the same range without losing long-line content.",
                },
                "lineNumbers": {
                    "type": "boolean",
                    "description": "Optional. When true, each returned line is prefixed with its 1-based number and a \"→\" marker, so a region can be cited or edited by line. The prefix is display only: never include it in an edit anchor. Ignored while characterOffset is non-zero, because the page then holds part of one line.",
                },
                "pattern": {
                    "type": "string",
                    "description": "Optional. Return only the lines that match this text, with surrounding context and line numbers. Literal substring by default; set regex to use a regular expression. Do not combine with offset or characterOffset.",
                },
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 200,
                    "description": "Pattern mode: lines of context to include around each match; defaults to 3.",
                },
                "regex": {
                    "type": "boolean",
                    "description": "Pattern mode: treat pattern as a regular expression.",
                },
                "ignoreCase": {
                    "type": "boolean",
                    "description": "Pattern mode: match case-insensitively.",
                },
            },
            "required": ["path"],
            "additionalProperties": false,
        }),
        effect_json: r#"{"change":"none","data":"sensitive","network":"none","reversible":"full","outbound":"model"}"#,
        max_result_chars: MAX_READ_RESULT_CHARS,
        scope: target_scope,
        execute: |context| -> ToolFuture {
            let context = context.clone();
            Box::pin(async move {
                match tokio::task::spawn_blocking(move || read_directory_or_file(&context)).await {
                    Ok(result) => result,
                    Err(error) => json!({
                        "status": "error",
                        "error": format!("The file reader stopped unexpectedly ({error})."),
                    }),
                }
            })
        },
    }
}

fn read_directory_or_file(context: &ToolCallContext) -> Value {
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
    let offset = context.input.get("offset");
    if offset.is_some_and(|value| !is_positive_integer(value)) {
        return json!({
            "status": "invalid",
            "error": "offset must be a positive 1-based line or entry number.",
        });
    }
    let limit = context.input.get("limit");
    if limit.is_some_and(|value| {
        !is_positive_integer(value) || integer_value(value) > MAX_FILE_READ_LINES as i64
    }) {
        return json!({
            "status": "invalid",
            "error": format!("limit must be between 1 and {MAX_FILE_READ_LINES}."),
        });
    }
    let character_offset = context.input.get("characterOffset");
    if character_offset.is_some_and(|value| !is_non_negative_integer(value)) {
        return json!({
            "status": "invalid",
            "error": "characterOffset must be a non-negative Unicode code-point offset.",
        });
    }

    let path = resolve_file_path(&source, &context.workspace_root);
    if let Some(failure) = crate::tools::file_text::refuse_resolved_state(context, &path) {
        return failure;
    }
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return json!({
                "status": "invalid",
                "path": crate::tools::file_text::clip_path(&path),
                "error": "path does not exist.",
            });
        }
    };
    if metadata.is_dir() {
        return read_directory(context, &path, character_offset.is_some());
    }
    if !metadata.is_file() {
        return json!({
            "status": "invalid",
            "error": "path must refer to a regular file or directory.",
        });
    }
    if usize::try_from(metadata.len()).unwrap_or(usize::MAX) > MAX_OTHER_MEDIA_BYTES {
        return json!({
            "status": "too_large",
            "path": crate::tools::file_text::clip_path(&path),
            "sizeBytes": metadata.len(),
            "maxBytes": MAX_OTHER_MEDIA_BYTES,
        });
    }
    let text = match read_text_file(&context.data_dir, &path, MAX_TEXT_FILE_BYTES) {
        Ok(text) => text,
        Err(failure) => return failure,
    };

    let pattern = context
        .input
        .get("pattern")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match pattern {
        Some(pattern) => {
            if offset.is_some() || character_offset.is_some() {
                return json!({
                    "status": "invalid",
                    "path": crate::tools::file_text::clip_path(&path),
                    "error": "pattern returns its own window; do not combine it with offset or characterOffset.",
                });
            }
            let context_lines = context
                .input
                .get("context")
                .and_then(integer_value_opt)
                .unwrap_or(3)
                .clamp(0, 200);
            let requested_limit = context
                .input
                .get("limit")
                .and_then(integer_value_opt)
                .map(|value| value.clamp(1, MAX_PATTERN_MATCHES as i64) as usize)
                .unwrap_or(MAX_PATTERN_MATCHES);
            search_content(
                &text.content,
                &path,
                text.size_bytes,
                &text.sha256,
                &pattern,
                context_lines as usize,
                context
                    .input
                    .get("regex")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                context
                    .input
                    .get("ignoreCase")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                requested_limit,
            )
        }
        None => read_lines(
            context,
            &text.content,
            &path,
            text.size_bytes,
            &text.sha256,
            offset,
            limit,
        ),
    }
}

fn read_directory(context: &ToolCallContext, path: &Path, character_offset: bool) -> Value {
    if character_offset {
        return json!({
            "status": "invalid",
            "path": crate::tools::file_text::clip_path(path),
            "error": "characterOffset applies only to text files.",
        });
    }
    let mut entries: Vec<fs::DirEntry> = match fs::read_dir(path) {
        Ok(reader) => reader.filter_map(Result::ok).collect(),
        Err(error) => {
            return json!({
                "status": "invalid",
                "path": crate::tools::file_text::clip_path(path),
                "error": format!("The directory could not be read: {error}"),
            });
        }
    };
    entries.sort_by_key(|entry| entry.file_name());
    let offset = context
        .input
        .get("offset")
        .and_then(integer_value_opt)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = context
        .input
        .get("limit")
        .and_then(integer_value_opt)
        .map(|value| value.clamp(1, MAX_DIRECTORY_ENTRIES as i64) as usize)
        .unwrap_or(MAX_DIRECTORY_ENTRIES)
        .min(MAX_DIRECTORY_ENTRIES);
    let total = entries.len();
    if offset > total && total > 0 {
        return json!({
            "status": "invalid",
            "path": crate::tools::file_text::clip_path(path),
            "entryCount": total,
            "error": "offset is beyond the end of the directory listing.",
        });
    }
    let start = offset.saturating_sub(1).min(total);
    let end = start.saturating_add(limit).min(total);
    let page: Vec<Value> = entries[start..end]
        .iter()
        .map(|entry| describe_entry(path, entry))
        .collect();
    json!({
        "status": "completed",
        "path": crate::tools::file_text::clip_path(path),
        "offset": offset,
        "limit": limit,
        "entries": page,
        "totalEntries": total,
        "truncated": start + page.len() < total,
    })
}

fn describe_entry(root: &Path, entry: &fs::DirEntry) -> Value {
    let name = entry.file_name().to_string_lossy().into_owned();
    let path = root.join(&name);
    let file_type = entry.file_type().ok();
    let metadata = fs::symlink_metadata(&path).ok();
    let mtime = metadata
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .map(|time| {
            chrono::DateTime::<chrono::Utc>::from(time)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
    let Some(file_type) = file_type else {
        return json!({ "name": name, "type": "other", "sizeBytes": Value::Null, "mtime": mtime });
    };
    if file_type.is_file() {
        return json!({
            "name": name,
            "type": "file",
            "sizeBytes": metadata.as_ref().map(|metadata| metadata.len()),
            "mtime": mtime,
        });
    }
    if !file_type.is_dir() {
        return json!({
            "name": name,
            "type": if file_type.is_symlink() { "symlink" } else { "other" },
            "sizeBytes": Value::Null,
            "mtime": mtime,
        });
    }
    let mut children: Vec<fs::DirEntry> = Vec::new();
    if let Ok(reader) = fs::read_dir(&path) {
        children = reader.filter_map(Result::ok).collect();
    }
    let scanned = children.len().min(MAX_DIR_CHILD_STAT);
    let mut files_bytes: u64 = 0;
    for child in &children[..scanned] {
        if let Ok(metadata) = child.metadata()
            && metadata.is_file()
        {
            files_bytes = files_bytes.saturating_add(metadata.len());
        }
    }
    json!({
        "name": name,
        "type": "directory",
        "sizeBytes": Value::Null,
        "filesBytes": files_bytes,
        "childEntries": children.len(),
        "truncated": children.len() > scanned,
        "mtime": mtime,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_lines(
    context: &ToolCallContext,
    content: &str,
    path: &Path,
    size_bytes: usize,
    sha256: &str,
    offset: Option<&Value>,
    limit: Option<&Value>,
) -> Value {
    let lines = split_lines(content);
    let offset = offset.and_then(integer_value_opt).unwrap_or(1).max(1) as usize;
    let limit = limit
        .and_then(integer_value_opt)
        .map(|value| value.clamp(1, MAX_FILE_READ_LINES as i64) as usize)
        .unwrap_or(MAX_FILE_READ_LINES);
    if offset > lines.len() {
        return json!({
            "status": "invalid",
            "path": crate::tools::file_text::clip_path(path),
            "lineCount": lines.len(),
            "error": "offset is beyond the end of the file.",
        });
    }
    let end = offset
        .saturating_sub(1)
        .saturating_add(limit)
        .min(lines.len());
    let selected = &lines[offset - 1..end];
    let end_line = offset + selected.len() - 1;
    let selected_content = selected.join("\n");
    let character_offset = context
        .input
        .get("characterOffset")
        .and_then(integer_value_opt)
        .unwrap_or(0)
        .max(0) as usize;
    let Some((page, total_characters, next_character)) =
        slice_code_points(&selected_content, character_offset, MAX_CONTENT_CODE_POINTS)
    else {
        return json!({
            "status": "invalid",
            "path": crate::tools::file_text::clip_path(path),
            "offset": offset,
            "limit": limit,
            "totalCharacters": selected_content.chars().count(),
            "error": "characterOffset is beyond the end of this selected line range.",
        });
    };
    let has_more_lines = end_line < lines.len();
    let truncated = next_character.is_some() || has_more_lines;
    let numbered = context
        .input
        .get("lineNumbers")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && character_offset == 0;
    let page_content = if numbered {
        let width = end_line.to_string().len();
        page.split('\n')
            .enumerate()
            .map(|(index, line)| format!("{:>width$}→{line}", offset + index, width = width))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        page.clone()
    };
    let mut result = json!({
        "status": "completed",
        "path": crate::tools::file_text::clip_path(path),
        "sizeBytes": size_bytes,
        "sha256": sha256,
        "offset": offset,
        "limit": limit,
        "endLine": end_line,
        "characterOffset": character_offset,
        "content": page_content,
        "truncated": truncated,
        "hasMore": truncated,
    });
    if numbered {
        result["lineNumbers"] = json!(true);
    }
    match next_character {
        Some(next) => {
            result["nextCharacterOffset"] = json!(next);
            result["totalCharacters"] = json!(total_characters);
        }
        None => {
            if has_more_lines {
                result["nextOffset"] = json!(end_line + 1);
            }
            if truncated {
                result["totalCharacters"] = json!(total_characters);
            }
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_content(
    content: &str,
    path: &Path,
    size_bytes: usize,
    sha256: &str,
    pattern: &str,
    context_lines: usize,
    regex: bool,
    ignore_case: bool,
    limit: usize,
) -> Value {
    let lines = split_lines(content);
    let matcher: Box<dyn Fn(&str) -> bool> = if regex {
        let source = if ignore_case {
            format!("(?i){pattern}")
        } else {
            pattern.to_owned()
        };
        match Regex::new(&source) {
            Ok(compiled) => Box::new(move |line: &str| compiled.is_match(line)),
            Err(error) => {
                return json!({
                    "status": "invalid",
                    "path": crate::tools::file_text::clip_path(path),
                    "error": format!("pattern is not a valid regular expression: {error}"),
                });
            }
        }
    } else if ignore_case {
        let needle = pattern.to_lowercase();
        Box::new(move |line: &str| line.to_lowercase().contains(&needle))
    } else {
        let needle = pattern.to_owned();
        Box::new(move |line: &str| line.contains(&needle))
    };
    let matched: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| matcher(line))
        .map(|(index, _)| index + 1)
        .collect();
    if matched.is_empty() {
        return json!({
            "status": "no_matches",
            "path": crate::tools::file_text::clip_path(path),
            "pattern": pattern,
            "matchCount": 0,
            "lineCount": lines.len(),
        });
    }
    let limit = limit.clamp(1, MAX_PATTERN_MATCHES);
    let shown = &matched[..matched.len().min(limit)];
    let truncated = matched.len() > shown.len();
    // Merge overlapping neighbourhoods so a cluster of matches is printed
    // once.
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for line in shown {
        let start = line.saturating_sub(context_lines).max(1);
        let end = (line + context_lines).min(lines.len());
        match windows.last_mut() {
            Some(last) if start <= last.1 + 1 => last.1 = last.1.max(end),
            _ => windows.push((start, end)),
        }
    }
    let width = windows
        .last()
        .map(|(_, end)| end.to_string().len())
        .unwrap_or(1);
    let clip = |line: &str| -> String {
        if line.chars().count() > MAX_PATTERN_LINE_CHARS {
            format!(
                "{}…",
                line.chars()
                    .take(MAX_PATTERN_LINE_CHARS)
                    .collect::<String>()
            )
        } else {
            line.to_owned()
        }
    };
    let rendered = windows
        .iter()
        .map(|(start, end)| {
            lines[start - 1..*end]
                .iter()
                .enumerate()
                .map(|(index, line)| {
                    format!("{:>width$}→{}", start + index, clip(line), width = width)
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n…\n");
    let matches: Vec<Value> = shown
        .iter()
        .map(|line| {
            json!({
                "line": line,
                "text": clip(lines[line - 1]),
            })
        })
        .collect();
    let window_values: Vec<Value> = windows
        .iter()
        .map(|(start, end)| json!({ "startLine": start, "endLine": end }))
        .collect();
    let mut result = json!({
        "status": "completed",
        "path": crate::tools::file_text::clip_path(path),
        "sizeBytes": size_bytes,
        "sha256": sha256,
        "pattern": pattern,
        "matchCount": matched.len(),
        "matches": matches,
        "windows": window_values,
        "content": rendered,
        "lineNumbers": true,
    });
    if truncated {
        result["truncated"] = json!(true);
        result["hasMore"] = json!(true);
        result["note"] = json!(format!(
            "Only the first {limit} of {} matches are shown; narrow the pattern to see the rest.",
            matched.len()
        ));
    }
    result
}

fn integer_value(value: &Value) -> i64 {
    integer_value_opt(value).unwrap_or_default()
}

fn integer_value_opt(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.fract() == 0.0)
            .map(|number| number as i64)
    })
}

fn is_positive_integer(value: &Value) -> bool {
    integer_value_opt(value).is_some_and(|number| number >= 1)
}

fn is_non_negative_integer(value: &Value) -> bool {
    integer_value_opt(value).is_some_and(|number| number >= 0)
}
