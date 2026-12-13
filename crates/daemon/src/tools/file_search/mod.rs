//! `glob` and `grep`: find files by path pattern, and search text files for
//! a string or regular expression.
//!
//! Source: legacy `src/tools/file-search.ts` (read 2026-11-28). Recursion
//! skips `.git` and `node_modules`, never follows symlinks, and every scan
//! is capped so one call cannot walk an unbounded tree.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use regex::Regex;
use serde_json::{Value, json};

use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};
use crate::tools::file_text::{clip_path, resolve_file_path, search_scope};

pub(crate) const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_FILES_SCANNED: usize = 20_000;
pub(crate) const MAX_MATCH_LINE_CHARS: usize = 300;
pub(crate) const GREP_DEFAULT_RESULTS: usize = 50;
pub(crate) const GREP_MAX_RESULTS: usize = 200;
pub(crate) const GLOB_DEFAULT_RESULTS: usize = 100;
pub(crate) const GLOB_MAX_RESULTS: usize = 500;

/// Dependency trees and repository metadata are near-universal noise; an
/// explicit root inside them still works.
pub(crate) const SKIPPED_DIRECTORY_NAMES: [&str; 2] = [".git", "node_modules"];

pub fn create_glob_tool(workspace_root: &Path) -> ToolDefinition {
    let description = format!(
        "Find files by glob pattern under a directory and return their paths. `pattern` supports \
         `**` (any depth), `*` (within one path segment), and `?`; a pattern without `/` matches \
         the file name at any depth, for example `*.ts` or `src/**/test_*.py`. Recursion skips \
         `.git` and `node_modules` and never follows symlinks. Results are capped by \
         `max_results` and a `truncated` flag reports when the cap was hit. Use it to locate \
         files; use grep to search their content and file_read to read them. Paths resolve \
         against the session workspace ({}).",
        workspace_root.display()
    );
    ToolDefinition {
        provider_id: "host".into(),
        name: "glob".into(),
        description,
        parameters: json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern such as `src/**/*.ts`, `**/Dockerfile`, or `*.json`.",
                },
                "path": {
                    "type": "string",
                    "description": "Optional absolute or workspace-relative directory (or file) to search under; defaults to the workspace root.",
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": GLOB_MAX_RESULTS,
                    "description": format!("Optional result cap; defaults to {GLOB_DEFAULT_RESULTS}."),
                },
            },
            "required": ["pattern"],
            "additionalProperties": false,
        }),
        effect_json: r#"{"change":"none","data":"sensitive","network":"none","reversible":"full","outbound":"model"}"#,
        max_result_chars: 16_000,
        scope: search_scope,
        execute: |context| -> ToolFuture {
            let context = context.clone();
            Box::pin(async move {
                match tokio::task::spawn_blocking(move || run_glob(&context)).await {
                    Ok(result) => result,
                    Err(error) => json!({
                        "status": "error",
                        "error": format!("The file search stopped unexpectedly ({error})."),
                    }),
                }
            })
        },
    }
}

pub fn create_grep_tool(workspace_root: &Path) -> ToolDefinition {
    let description = format!(
        "Search local text files for a string or regular expression and return matching lines as \
         file, 1-based line number, and line text. `pattern` is a regular expression by default; \
         pass `regex: false` for a literal string. Recursion skips `.git` and `node_modules`, \
         ignores binary files, and never follows symlinks. `glob` filters candidate files \
         (`*.ts`, `src/**/*.js`, a name without `/` matches at any depth). Matching is \
         case-sensitive in both modes. Results are capped by `max_results` and a `truncated` flag \
         reports when the cap was hit. Treat matches as pointers and read the cited range with \
         file_read before relying on surrounding context or editing. Paths resolve against the \
         session workspace ({}).",
        workspace_root.display()
    );
    ToolDefinition {
        provider_id: "host".into(),
        name: "grep".into(),
        description,
        parameters: json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regular expression to find; a literal string when `regex` is false.",
                },
                "path": {
                    "type": "string",
                    "description": "Optional absolute or workspace-relative file or directory to search; defaults to the workspace root.",
                },
                "glob": {
                    "type": "string",
                    "description": "Optional file filter such as `*.ts` or `src/**/*.js`.",
                },
                "regex": {
                    "type": "boolean",
                    "description": "Defaults to true (regular expression); set false to match `pattern` as a literal string.",
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": GREP_MAX_RESULTS,
                    "description": format!("Optional match cap; defaults to {GREP_DEFAULT_RESULTS}."),
                },
            },
            "required": ["pattern"],
            "additionalProperties": false,
        }),
        effect_json: r#"{"change":"none","data":"sensitive","network":"none","reversible":"full","outbound":"model"}"#,
        max_result_chars: 16_000,
        scope: search_scope,
        execute: |context| -> ToolFuture {
            let context = context.clone();
            Box::pin(async move {
                match tokio::task::spawn_blocking(move || run_grep(&context)).await {
                    Ok(result) => result,
                    Err(error) => json!({
                        "status": "error",
                        "error": format!("The content search stopped unexpectedly ({error})."),
                    }),
                }
            })
        },
    }
}

/// The search root: the input path, or the workspace root.
fn search_root(context: &ToolCallContext) -> PathBuf {
    let source = context
        .input
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(".");
    resolve_file_path(source, &context.workspace_root)
}

fn run_glob(context: &ToolCallContext) -> Value {
    let pattern = context
        .input
        .get("pattern")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if pattern.is_empty() {
        return json!({ "status": "invalid", "error": "pattern must be a non-empty glob string." });
    }
    let limit = match limit_input(context, GLOB_MAX_RESULTS, "max_results") {
        Ok(limit) => limit.unwrap_or(GLOB_DEFAULT_RESULTS),
        Err(failure) => return failure,
    };
    let root = search_root(context);
    if let Some(failure) = crate::tools::file_text::refuse_resolved_state(context, &root) {
        return failure;
    }
    let metadata = match fs::metadata(&root) {
        Ok(metadata) => metadata,
        Err(_) => {
            return json!({
                "status": "invalid",
                "path": clip_path(&root),
                "error": "path does not exist.",
            });
        }
    };
    if !metadata.is_dir() {
        return json!({
            "status": "invalid",
            "path": clip_path(&root),
            "error": "glob needs a directory to search.",
        });
    }
    let Some(matcher) = GlobMatcher::new(&pattern) else {
        return json!({
            "status": "invalid",
            "error": "pattern must be a non-empty glob string.",
        });
    };
    let mut files: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    for (path, relative) in walk_files(&root, &mut scanned, &context.data_dir) {
        if scanned > MAX_FILES_SCANNED {
            truncated = true;
            break;
        }
        if !matcher.matches(&relative) {
            continue;
        }
        files.push(clip_path(&path));
        if files.len() >= limit {
            truncated = true;
            break;
        }
    }
    files.sort();
    json!({
        "status": "completed",
        "path": clip_path(&root),
        "pattern": pattern,
        "files": files,
        "count": files.len(),
        "scanned": scanned,
        "truncated": truncated,
    })
}

fn run_grep(context: &ToolCallContext) -> Value {
    let pattern = context
        .input
        .get("pattern")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if pattern.is_empty() {
        return json!({ "status": "invalid", "error": "pattern must be a non-empty string." });
    }
    let limit = match limit_input(context, GREP_MAX_RESULTS, "max_results") {
        Ok(limit) => limit.unwrap_or(GREP_DEFAULT_RESULTS),
        Err(failure) => return failure,
    };
    let use_regex = context
        .input
        .get("regex")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let matcher: Box<dyn Fn(&str) -> bool> = if use_regex {
        match Regex::new(&pattern) {
            Ok(compiled) => Box::new(move |line: &str| compiled.is_match(line)),
            Err(error) => {
                return json!({
                    "status": "invalid",
                    "error": format!("Invalid regular expression: {error}"),
                });
            }
        }
    } else {
        let needle = pattern.clone();
        Box::new(move |line: &str| line.contains(&needle))
    };
    let glob = context
        .input
        .get("glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let glob_matcher = match glob {
        Some(glob) => match GlobMatcher::new(glob) {
            Some(matcher) => Some(matcher),
            None => {
                return json!({
                    "status": "invalid",
                    "error": "glob must be a non-empty glob string.",
                });
            }
        },
        None => None,
    };
    let root = search_root(context);
    if let Some(failure) = crate::tools::file_text::refuse_resolved_state(context, &root) {
        return failure;
    }
    let metadata = match fs::metadata(&root) {
        Ok(metadata) => metadata,
        Err(_) => {
            return json!({
                "status": "invalid",
                "path": clip_path(&root),
                "error": "path does not exist.",
            });
        }
    };
    if !metadata.is_dir() && !metadata.is_file() {
        return json!({
            "status": "invalid",
            "path": clip_path(&root),
            "error": "path must refer to a regular file or directory.",
        });
    }

    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    let mut scan_capped = false;
    if metadata.is_file() {
        let name = root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        candidates.push((root.clone(), name));
    } else {
        let mut scanned = 0usize;
        for (path, relative) in walk_files(&root, &mut scanned, &context.data_dir) {
            if scanned > MAX_FILES_SCANNED {
                scan_capped = true;
                break;
            }
            if let Some(matcher) = glob_matcher.as_ref()
                && !matcher.matches(&relative)
            {
                continue;
            }
            candidates.push((path, relative));
        }
        candidates.sort_by(|left, right| left.1.cmp(&right.1));
    }

    let mut matches: Vec<Value> = Vec::new();
    let mut files_searched = 0usize;
    let mut truncated = scan_capped;
    let identity_guard = crate::self_protected::StateIdentityGuard::new(&context.data_dir);
    for (path, _) in &candidates {
        if context
            .stop
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::SeqCst))
        {
            return json!({
                "status": "stopped",
                "error": "The run was stopped by the user.",
            });
        }
        if matches.len() >= limit {
            truncated = true;
            break;
        }
        // Size before read (a sparse multi-GB candidate must not be
        // materialized to learn it is too large), and the identity
        // refusal: a hardlink into the state set reads as its state
        // target no matter what name the walk found it under.
        if identity_guard.shares(path) {
            continue;
        }
        let Ok(metadata) = fs::metadata(path) else {
            continue;
        };
        if metadata.len() > MAX_FILE_BYTES as u64 {
            continue;
        }
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        if bytes.len() > MAX_FILE_BYTES || bytes.contains(&0) {
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };
        files_searched += 1;
        for (index, line) in content.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if !matcher(line) {
                continue;
            }
            let text = if line.chars().count() > MAX_MATCH_LINE_CHARS {
                format!(
                    "{}…",
                    line.chars().take(MAX_MATCH_LINE_CHARS).collect::<String>()
                )
            } else {
                line.to_owned()
            };
            matches.push(json!({
                "path": clip_path(path),
                "line": index + 1,
                "text": text,
            }));
            if matches.len() >= limit {
                truncated = true;
                break;
            }
        }
    }
    let mut result = json!({
        "status": "completed",
        "path": clip_path(&root),
        "pattern": pattern,
        "matches": matches,
        "matchCount": matches.len(),
        "regex": use_regex,
        "filesSearched": files_searched,
        "truncated": truncated,
    });
    if let Some(glob) = glob {
        result["glob"] = json!(glob);
    }
    result
}

fn limit_input(
    context: &ToolCallContext,
    maximum: usize,
    field: &str,
) -> Result<Option<usize>, Value> {
    let Some(raw) = context.input.get(field) else {
        return Ok(None);
    };
    match raw.as_i64() {
        Some(value) if value >= 1 && value <= maximum as i64 => Ok(Some(value as usize)),
        _ => Err(json!({
            "status": "invalid",
            "error": format!("{field} must be between 1 and {maximum}."),
        })),
    }
}

/// A depth-first walk that skips noise directories and symlinks and never
/// escapes the root. `scanned` counts files seen so a caller can cap the scan.
fn walk_files(root: &Path, scanned: &mut usize, data_dir: &Path) -> Vec<(PathBuf, String)> {
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    while let Some((directory, relative)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut children: Vec<(PathBuf, String)> = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_relative = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            let path = directory.join(&name);
            // The state set is pruned from every walk: a parent root
            // may be a legitimate search while its state subtree stays
            // unread (review High — traversal by search).
            if crate::self_protected::is_state_path_in(data_dir, &path) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if !SKIPPED_DIRECTORY_NAMES.contains(&name.as_str()) {
                    children.push((path, child_relative));
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            *scanned += 1;
            if *scanned > MAX_FILES_SCANNED {
                return files;
            }
            files.push((path, child_relative));
        }
        stack.extend(children.into_iter().rev());
    }
    files
}
/// Compiles a glob into a path matcher. `**` crosses directory boundaries,
/// `*` and `?` stay inside one segment, and a pattern without `/` also
/// matches the file's base name.
pub(crate) struct GlobMatcher {
    expression: Regex,
    match_base_name: bool,
}

impl GlobMatcher {
    pub(crate) fn new(pattern: &str) -> Option<Self> {
        if pattern.is_empty() {
            return None;
        }
        let normalized = pattern.replace('\\', "/");
        let source = format!("^{}$", glob_to_regex(&normalized));
        let expression = Regex::new(&source).ok()?;
        Some(Self {
            expression,
            match_base_name: !normalized.contains('/'),
        })
    }

    pub(crate) fn matches(&self, relative: &str) -> bool {
        self.expression.is_match(relative)
            || (self.match_base_name
                && relative
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| self.expression.is_match(name)))
    }
}

fn glob_to_regex(glob: &str) -> String {
    let characters: Vec<char> = glob.chars().collect();
    let mut source = String::new();
    let mut index = 0usize;
    while index < characters.len() {
        let character = characters[index];
        if character == '*' {
            if characters.get(index + 1) == Some(&'*') {
                index += 1;
                if characters.get(index + 1) == Some(&'/') {
                    index += 1;
                    source.push_str("(?:[^/]+/)*");
                } else {
                    source.push_str(".*");
                }
            } else {
                source.push_str("[^/]*");
            }
        } else if character == '?' {
            source.push_str("[^/]");
        } else if matches!(
            character,
            '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
        ) {
            source.push('\\');
            source.push(character);
        } else {
            source.push(character);
        }
        index += 1;
    }
    source
}
