//! `file_write`: create or replace one UTF-8 text file.
//!
//! Source: legacy `src/tools/file-write.ts` (read 2026-11-28). The memory
//! index/document rules in that file belong to the memory system, which
//! this build does not have; the generic gate (size, control characters)
//! and the integrity checks are kept.

use std::path::Path;

use serde_json::{Value, json};

use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tools::file_text::{
    MAX_WRITE_BYTES, clip_path, diff_stat, inspect_integrity, resolve_file_path, split_lines,
    target_scope, validate_text_write, write_text_atomically,
};

pub fn create_file_write_tool(workspace_root: &Path) -> ToolDefinition {
    let description = format!(
        "Create or replace a local UTF-8 text file with the supplied content; this replaces the \
         entire file. A successful write returns sha256 for the exact UTF-8 bytes written, the \
         line counts, and added/removed line stats; file_read.sha256 reports the current on-disk \
         file hash. Relative paths resolve against the session workspace ({}). Writes are atomic: \
         a temporary file is renamed over the target, so a crash cannot leave a half-written file. \
         Writes go through the active permission mode; prefer file_edit for targeted changes.",
        workspace_root.display()
    );
    ToolDefinition {
        provider_id: "host".into(),
        name: "file_write".into(),
        description,
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or workspace-relative destination path.",
                },
                "content": {
                    "type": "string",
                    "description": "Complete UTF-8 text to write; replaces the current file.",
                },
            },
            "required": ["path", "content"],
            "additionalProperties": false,
        }),
        effect_json: r#"{"change":"modify","data":"sensitive","network":"none","reversible":"compensating","outbound":"none"}"#,
        max_result_chars: 16_000,
        scope: target_scope,
        execute: |context| -> ToolFuture {
            let context = context.clone();
            Box::pin(async move {
                match tokio::task::spawn_blocking(move || write_file(&context)).await {
                    Ok(result) => result,
                    Err(error) => json!({
                        "status": "failed",
                        "error": format!("The file writer stopped unexpectedly ({error})."),
                    }),
                }
            })
        },
    }
}

fn write_file(context: &ToolCallContext) -> Value {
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
    let Some(content) = context.input.get("content").and_then(Value::as_str) else {
        return json!({ "status": "invalid", "error": "content must be a string." });
    };
    let (size_bytes, sha256) = match validate_text_write(content) {
        Ok(validated) => validated,
        Err(failure) => return failure,
    };
    let path = resolve_file_path(&source, &context.workspace_root);
    if let Some(failure) = crate::tools::file_text::refuse_resolved_state(context, &path) {
        return failure;
    }
    // A hardlink into the state set is a state path by identity even
    // though its name sits in the workspace: refuse before the
    // previous-content read below can surface any of it.
    if crate::self_protected::shares_state_identity(&context.data_dir, &path) {
        return json!({
            "status": "error",
            "error": crate::self_protected::REFUSAL,
        });
    }
    let existed = path.exists();
    // Size first: an oversized previous file (a sparse multi-GB
    // target would otherwise materialize whole) reads as no
    // previous content, exactly like the post-read filter did.
    let previous = if existed {
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() <= MAX_WRITE_BYTES as u64 => std::fs::read(&path)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok()),
            _ => None,
        }
    } else {
        None
    };
    let (errors, warnings) = inspect_integrity(previous.as_deref(), content);
    if !errors.is_empty() {
        return json!({
            "status": "integrity",
            "path": clip_path(&path),
            "errors": errors,
            "error": "The write would damage the file; nothing was written.",
        });
    }
    if let Err(error) = write_text_atomically(&path, content) {
        return json!({
            "status": "failed",
            "path": clip_path(&path),
            "error": format!("The file could not be written: {error}"),
        });
    }
    let line_count = split_lines(content).len();
    let mut result = json!({
        "status": "completed",
        "path": clip_path(&path),
        "sizeBytes": size_bytes,
        "sha256": sha256,
        "created": !existed,
        "lineCount": line_count,
    });
    match (&previous, existed) {
        (Some(previous), _) => {
            result["oldLineCount"] = json!(split_lines(previous).len());
            if let Some((added, removed)) = diff_stat(previous, content) {
                result["addedLines"] = json!(added);
                result["removedLines"] = json!(removed);
            }
        }
        (None, false) => {
            result["addedLines"] = json!(line_count);
            result["removedLines"] = json!(0);
        }
        (None, true) => {}
    }
    if !warnings.is_empty() {
        result["integrityWarnings"] = json!(warnings);
    }
    result
}
