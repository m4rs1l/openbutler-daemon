use super::scope::resolve_abs;
use super::*;

impl RemoteExecutorBackend {
    pub(super) async fn exec_glob(&self, ctx: &ToolCallContext) -> Value {
        use crate::tools::file_search::{
            GLOB_DEFAULT_RESULTS, GLOB_MAX_RESULTS, GlobMatcher, MAX_FILES_SCANNED,
            SKIPPED_DIRECTORY_NAMES,
        };
        let root = self.root_of(&ctx.workspace_root);
        let pattern = ctx
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if pattern.is_empty() {
            return json!({ "status": "invalid", "error": "pattern must be a non-empty glob string." });
        }
        let limit = match ctx.input.get("max_results") {
            None => GLOB_DEFAULT_RESULTS,
            Some(raw) => match raw.as_i64() {
                Some(v) if v >= 1 && v <= GLOB_MAX_RESULTS as i64 => v as usize,
                _ => {
                    return json!({
                        "status": "invalid",
                        "error": format!("max_results must be between 1 and {GLOB_MAX_RESULTS}."),
                    });
                }
            },
        };
        let abs_root = match ctx.input.get("path").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => resolve_abs(&root, p),
            _ => root.clone(),
        };
        let root_path = std::path::PathBuf::from(&abs_root);
        match self.probe(&abs_root, &root).await {
            Ok(Some(Probe::Dir)) => {}
            Ok(Some(Probe::File(_))) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&root_path),
                    "error": "glob needs a directory to search.",
                });
            }
            Ok(_) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&root_path),
                    "error": "path does not exist.",
                });
            }
            Err(value) => return value,
        }
        let Some(matcher) = GlobMatcher::new(&pattern) else {
            return json!({ "status": "invalid", "error": "pattern must be a non-empty glob string." });
        };
        let collected = match self
            .run_cmd(
                self.dialect.list_files_cmd(&abs_root),
                abs_root.clone(),
                root.clone(),
                120,
            )
            .await
        {
            Ok(c) => c,
            Err(value) => return value,
        };
        if !collected.ok() {
            return json!({
                "status": "failed",
                "path": clip_path(&root_path),
                "error": format!("The file search stopped unexpectedly ({}).", collected.failure_text()),
            });
        }
        let mut files: Vec<String> = Vec::new();
        let mut scanned = 0usize;
        let mut truncated = false;
        for line in collected.stdout.lines() {
            scanned += 1;
            if scanned > MAX_FILES_SCANNED {
                truncated = true;
                break;
            }
            let abs = line.to_owned();
            let relative = abs
                .strip_prefix(&abs_root)
                .map(|rest| rest.trim_start_matches('/').to_owned())
                .unwrap_or_else(|| abs.clone());
            if relative
                .split('/')
                .any(|segment| SKIPPED_DIRECTORY_NAMES.contains(&segment))
            {
                continue;
            }
            if !matcher.matches(&relative) {
                continue;
            }
            files.push(clip_path(std::path::Path::new(&abs)));
            if files.len() >= limit {
                truncated = true;
                break;
            }
        }
        files.sort();
        json!({
            "status": "completed",
            "path": clip_path(&root_path),
            "pattern": pattern,
            "files": files,
            "count": files.len(),
            "scanned": scanned,
            "truncated": truncated,
        })
    }
}
