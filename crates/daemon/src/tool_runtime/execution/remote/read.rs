use super::scope::resolve_abs;
use super::*;

impl RemoteExecutorBackend {
    pub(super) async fn exec_read(&self, ctx: &ToolCallContext) -> Value {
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
        // The local reader's input validation, shared — one statement
        // of the paging rules for both backends.
        let offset = ctx.input.get("offset");
        let limit = ctx.input.get("limit");
        let character_offset = ctx.input.get("characterOffset");
        if let Some(refusal) = validate_read_paging(&ctx.input) {
            return refusal;
        }

        let abs = resolve_abs(&root, &source);
        let path = std::path::PathBuf::from(&abs);
        let probe = match self.probe(&abs, &root).await {
            Ok(probe) => probe,
            Err(value) => return value,
        };
        match probe {
            None | Some(Probe::Missing) => json!({
                "status": "invalid",
                "path": clip_path(&path),
                "error": "path does not exist.",
            }),
            Some(Probe::Dir) => {
                if character_offset.is_some() {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(&path),
                        "error": "characterOffset applies only to text files.",
                    });
                }
                let collected = match self
                    .run_cmd(
                        self.dialect.list_names_cmd(&abs),
                        abs.clone(),
                        root.clone(),
                        60,
                    )
                    .await
                {
                    Ok(c) => c,
                    Err(value) => return value,
                };
                if !collected.ok() {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(&path),
                        "error": format!("The directory could not be read: {}", collected.failure_text()),
                    });
                }
                let mut names: Vec<String> = collected.stdout.lines().map(str::to_owned).collect();
                names.sort();
                let total = names.len();
                let offset_num = offset.and_then(integer_value_opt).unwrap_or(1).max(1) as usize;
                let limit_num = limit
                    .and_then(integer_value_opt)
                    .map(|v| v.clamp(1, 500) as usize)
                    .unwrap_or(500)
                    .min(500);
                if offset_num > total && total > 0 {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(&path),
                        "entryCount": total,
                        "error": "offset is beyond the end of the directory listing.",
                    });
                }
                let start = offset_num.saturating_sub(1).min(total);
                let end = start.saturating_add(limit_num).min(total);
                // Remote entries carry names only: type/size/mtime
                // statting stays a local-read affordance.
                let entries: Vec<Value> = names[start..end]
                    .iter()
                    .map(|name| {
                        json!({ "name": name, "type": "other", "sizeBytes": Value::Null, "mtime": Value::Null })
                    })
                    .collect();
                json!({
                    "status": "completed",
                    "path": clip_path(&path),
                    "offset": offset_num,
                    "limit": limit_num,
                    "entries": entries,
                    "totalEntries": total,
                    "truncated": start + entries.len() < total,
                })
            }
            Some(Probe::File(size)) => {
                if size > MAX_OTHER_MEDIA_BYTES as u64 {
                    return json!({
                        "status": "too_large",
                        "path": clip_path(&path),
                        "sizeBytes": size,
                        "maxBytes": MAX_OTHER_MEDIA_BYTES,
                    });
                }
                let bytes = match self.read_bytes(&abs, &root).await {
                    Ok(bytes) => bytes,
                    Err(value) => return value,
                };
                self.format_read(ctx, &path, bytes)
            }
        }
    }

    /// Shapes fetched bytes into the local reader's results:
    /// size gates, strict UTF-8, control gate, then the shared
    /// paging/search formatters.
    pub(super) fn format_read(
        &self,
        ctx: &ToolCallContext,
        path: &std::path::Path,
        bytes: Vec<u8>,
    ) -> Value {
        if bytes.len() > MAX_TEXT_FILE_BYTES {
            return json!({
                "status": "too_large",
                "path": clip_path(path),
                "sizeBytes": bytes.len(),
                "maxBytes": MAX_TEXT_FILE_BYTES,
            });
        }
        let content = match String::from_utf8(bytes.clone()) {
            Ok(content) => content,
            Err(_) => {
                return json!({
                    "status": "unsupported",
                    "path": clip_path(path),
                    "error": "Only UTF-8 text files and supported images are supported.",
                });
            }
        };
        if has_binary_controls(&content) {
            return json!({
                "status": "unsupported",
                "path": clip_path(path),
                "error": "Binary or control-character files are not supported.",
            });
        }
        let sha256 = sha256_hex(&bytes);
        let size_bytes = bytes.len();
        match ctx
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            Some(pattern) => {
                if ctx.input.get("offset").is_some() || ctx.input.get("characterOffset").is_some() {
                    return json!({
                        "status": "invalid",
                        "path": clip_path(path),
                        "error": "pattern returns its own window; do not combine it with offset or characterOffset.",
                    });
                }
                let context_lines = ctx
                    .input
                    .get("context")
                    .and_then(integer_value_opt)
                    .unwrap_or(3)
                    .clamp(0, 200);
                let requested_limit = ctx
                    .input
                    .get("limit")
                    .and_then(integer_value_opt)
                    .map(|v| v.clamp(1, 100) as usize)
                    .unwrap_or(100);
                crate::tools::file_read::search_content(
                    &content,
                    path,
                    size_bytes,
                    &sha256,
                    &pattern,
                    context_lines as usize,
                    ctx.input
                        .get("regex")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    ctx.input
                        .get("ignoreCase")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    requested_limit,
                )
            }
            None => crate::tools::file_read::read_lines(
                ctx,
                &content,
                path,
                size_bytes,
                &sha256,
                ctx.input.get("offset"),
                ctx.input.get("limit"),
            ),
        }
    }
}
