use super::scope::resolve_abs;
use super::*;

impl RemoteExecutorBackend {
    pub(super) async fn exec_grep(&self, ctx: &ToolCallContext) -> Value {
        use crate::tools::file_search::{
            GREP_DEFAULT_RESULTS, GREP_MAX_RESULTS, MAX_MATCH_LINE_CHARS,
        };
        let root = self.root_of(&ctx.workspace_root);
        let pattern = ctx
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if pattern.is_empty() {
            return json!({ "status": "invalid", "error": "pattern must be a non-empty string." });
        }
        let limit = match ctx.input.get("max_results") {
            None => GREP_DEFAULT_RESULTS,
            Some(raw) => match raw.as_i64() {
                Some(v) if v >= 1 && v <= GREP_MAX_RESULTS as i64 => v as usize,
                _ => {
                    return json!({
                        "status": "invalid",
                        "error": format!("max_results must be between 1 and {GREP_MAX_RESULTS}."),
                    });
                }
            },
        };
        let use_regex = ctx
            .input
            .get("regex")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if use_regex && let Err(error) = regex::Regex::new(&pattern) {
            // The local tool answers its own invalid-regex sentence;
            // validate daemon-side so the shape matches exactly.
            return json!({ "status": "invalid", "error": format!("Invalid regular expression: {error}") });
        }
        let abs_root = match ctx.input.get("path").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => resolve_abs(&root, p),
            _ => root.clone(),
        };
        let root_path = std::path::PathBuf::from(&abs_root);
        let is_file = match self.probe(&abs_root, &root).await {
            Ok(Some(Probe::File(_))) => true,
            Ok(Some(Probe::Dir)) => false,
            Ok(_) => {
                return json!({
                    "status": "invalid",
                    "path": clip_path(&root_path),
                    "error": "path does not exist.",
                });
            }
            Err(value) => return value,
        };
        let collected = match self
            .run_cmd(
                self.dialect
                    .search_cmd(&abs_root, is_file, &pattern, use_regex),
                abs_root.clone(),
                root.clone(),
                120,
            )
            .await
        {
            Ok(c) => c,
            Err(value) => return value,
        };
        // grep exits 1 when nothing matched — that is a completed
        // empty search, not a failure.
        if !collected.ok() && collected.exit_code != Some(1) {
            return json!({
                "status": "failed",
                "path": clip_path(&root_path),
                "error": format!("The file search stopped unexpectedly ({}).", collected.failure_text()),
            });
        }
        let mut matches: Vec<Value> = Vec::new();
        let mut seen_files: Vec<String> = Vec::new();
        let mut truncated = false;
        for line in collected.stdout.lines() {
            if line.starts_with("Binary file") {
                continue;
            }
            let Some((path, lineno, text)) = parse_grep_line(line) else {
                continue;
            };
            let text = if text.chars().count() > MAX_MATCH_LINE_CHARS {
                format!(
                    "{}…",
                    text.chars().take(MAX_MATCH_LINE_CHARS).collect::<String>()
                )
            } else {
                text.to_owned()
            };
            if !seen_files.contains(&path) {
                seen_files.push(path.clone());
            }
            matches.push(json!({
                "path": clip_path(std::path::Path::new(&path)),
                "line": lineno,
                "text": text,
            }));
            if matches.len() >= limit {
                truncated = true;
                break;
            }
        }
        let mut result = json!({
            "status": "completed",
            "path": clip_path(&root_path),
            "pattern": pattern,
            "matches": matches,
            "matchCount": matches.len(),
            "regex": use_regex,
            "filesSearched": seen_files.len(),
            "truncated": truncated,
        });
        if let Some(glob) = ctx
            .input
            .get("glob")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            result["glob"] = json!(glob);
        }
        result
    }
}
/// Parses one `path:line:text` search line (the line number is the
/// last numeric colon segment; Windows drives keep their colon).
pub(super) fn parse_grep_line(line: &str) -> Option<(String, u64, &str)> {
    let mut idx = line.rfind(':')?;
    loop {
        let (head, tail) = line.split_at(idx);
        let after = &tail[1..];
        if let Some((path, lineno)) = head.rsplit_once(':')
            && let Ok(number) = lineno.parse::<u64>()
        {
            return Some((path.to_owned(), number, after));
        }
        idx = head.rfind(':')?;
    }
}
