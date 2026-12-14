use super::scope::resolve_abs;
use super::*;

impl RemoteExecutorBackend {
    pub(super) async fn exec_write(&self, ctx: &ToolCallContext) -> Value {
        let root = self.root_of(&ctx.workspace_root);
        let source = ctx
            .input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if source.is_empty() {
            return json!({ "status": "invalid", "error": "path must be a non-empty string." });
        }
        let Some(content) = ctx.input.get("content").and_then(Value::as_str) else {
            return json!({ "status": "invalid", "error": "content must be a string." });
        };
        let content = content.to_owned();
        let (size_bytes, sha256) = match validate_text_write(&content) {
            Ok(validated) => validated,
            Err(failure) => return failure,
        };
        let abs = resolve_abs(&root, &source);
        let path = std::path::PathBuf::from(&abs);
        // Previous content for integrity/diff, when the file is there.
        let probe = match self.probe(&abs, &root).await {
            Ok(probe) => probe,
            Err(value) => return value,
        };
        let existed = matches!(probe, Some(Probe::File(_)));
        let previous: Option<String> = if existed {
            match self.read_bytes(&abs, &root).await {
                Ok(bytes) if bytes.len() <= MAX_WRITE_BYTES => String::from_utf8(bytes).ok(),
                _ => None,
            }
        } else {
            None
        };
        let (errors, warnings) = inspect_integrity(previous.as_deref(), &content);
        if !errors.is_empty() {
            return json!({
                "status": "integrity",
                "path": clip_path(&path),
                "errors": errors,
                "error": "The write would damage the file; nothing was written.",
            });
        }
        if let Err(error) = self.write_bytes(&abs, content.as_bytes(), &root).await {
            return json!({
                "status": "failed",
                "path": clip_path(&path),
                "error": format!("The file could not be written: {error}"),
            });
        }
        let line_count = split_lines(&content).len();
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
                if let Some((added, removed)) = diff_stat(previous, &content) {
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

    pub(super) async fn exec_edit(&self, ctx: &ToolCallContext) -> Value {
        let root = self.root_of(&ctx.workspace_root);
        let source = ctx
            .input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if source.is_empty() {
            return json!({ "status": "invalid", "error": "path must be a non-empty string." });
        }
        let abs = resolve_abs(&root, &source);
        let path = std::path::PathBuf::from(&abs);
        let probe = match self.probe(&abs, &root).await {
            Ok(probe) => probe,
            Err(value) => return value,
        };
        let size = match probe {
            Some(Probe::File(size)) => size,
            Some(Probe::Dir) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&path),
                    "error": "path must refer to a regular file.",
                });
            }
            _ => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&path),
                    "error": "file_edit needs an existing file; use file_write to create it.",
                });
            }
        };
        if size > MAX_WRITE_BYTES as u64 {
            return json!({
                "status": "too_large",
                "path": clip_path(&path),
                "sizeBytes": size,
                "maxBytes": MAX_WRITE_BYTES,
            });
        }
        let bytes = match self.read_bytes(&abs, &root).await {
            Ok(bytes) => bytes,
            Err(value) => return value,
        };
        let content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(_) => {
                return json!({
                    "status": "unsupported",
                    "path": clip_path(&path),
                    "error": "Only UTF-8 text files can be edited.",
                });
            }
        };
        if has_binary_controls(&content) {
            return json!({
                "status": "unsupported",
                "path": clip_path(&path),
                "error": "Only UTF-8 text files can be edited.",
            });
        }
        let (next, mode, details) =
            match crate::tools::file_edit::apply_edit_modes(&content, &ctx.input) {
                Ok(applied) => applied,
                Err(mut failure) => {
                    if failure.get("path").is_none() {
                        failure["path"] = json!(clip_path(&path));
                    }
                    return failure;
                }
            };
        let (size_bytes, sha256) = match validate_text_write(&next) {
            Ok(validated) => validated,
            Err(mut failure) => {
                if failure.get("path").is_none() {
                    failure["path"] = json!(clip_path(&path));
                }
                return failure;
            }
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
        if let Err(error) = self.write_bytes(&abs, next.as_bytes(), &root).await {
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
}
