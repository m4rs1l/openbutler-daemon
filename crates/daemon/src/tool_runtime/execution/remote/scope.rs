use super::*;

/// Lexically resolves `.`/`..` segments (string math only — the
/// daemon cannot touch the origin filesystem).
fn normalize_lexical(path: &str) -> String {
    let drive =
        path.len() >= 2 && path.as_bytes()[1] == b':' && path.as_bytes()[0].is_ascii_alphabetic();
    let rest = if drive { &path[2..] } else { path };
    let absolute = rest.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in rest.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if segment == ".." {
            if parts.last().is_some_and(|last| *last != "..") {
                parts.pop();
            } else if !absolute && !drive {
                parts.push(segment);
            }
        } else {
            parts.push(segment);
        }
    }
    let joined = parts.join("/");
    if drive {
        format!("{}/{joined}", &path[..2])
    } else if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Resolves a tool input path against the workspace root string:
/// absolute inputs pass through, relative ones join.
pub(super) fn resolve_abs(workspace_root: &str, source: &str) -> String {
    let source = source.replace('\\', "/");
    let root = workspace_root.replace('\\', "/");
    let is_absolute = source.starts_with('/')
        || (source.len() >= 2
            && source.as_bytes()[1] == b':'
            && source.as_bytes()[0].is_ascii_alphabetic());
    let joined = if is_absolute {
        source
    } else {
        format!("{root}/{source}")
    };
    normalize_lexical(&joined)
}

/// Lexical classification of one already-normalized target string
/// against the trusted roots: `State` (the data directory) ahead of
/// every root, `Workspace` inside any root, else `Outside`.
fn lex_classify(
    target: &str,
    roots: &[String],
    data_dir: &str,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    let target = normalize_lexical(target);
    if target == data_dir || target.starts_with(&format!("{data_dir}/")) {
        return WorkspaceScope::State;
    }
    for root in roots {
        if target == root.as_str() || target.starts_with(&format!("{root}/")) {
            return WorkspaceScope::Workspace;
        }
    }
    WorkspaceScope::Outside
}

/// One command token's lexical claim on the origin, mirroring the
/// local classifier's token layer without touching either
/// filesystem: bare names claim nothing (the lexical limit — a
/// bare symlink name on the origin is invisible from here), `~`
/// claims outside (the origin's home is unknowable; the daemon's
/// home would be the wrong machine's), and the daemon-data
/// variables claim `State` (on the origin they name ITS state set).
fn lex_token_scope(
    token: &str,
    cwd: &str,
    roots: &[String],
    data_dir: &str,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    use crate::tools::execute_command::classify::strip_variable;
    let stripped = token.replace('`', "");
    let token = stripped.as_str();
    if token.is_empty() {
        return WorkspaceScope::Workspace;
    }
    if token.starts_with('~') {
        return WorkspaceScope::Outside;
    }
    if strip_variable(token, "$OPENBUTLER_DATA_DIR").is_some()
        || strip_variable(token, "%OPENBUTLER_DATA_DIR%").is_some()
    {
        return WorkspaceScope::State;
    }
    let joined = if let Some(rest) = strip_variable(token, "$PWD") {
        match rest {
            None => cwd.to_owned(),
            Some(rest) => resolve_abs(cwd, rest),
        }
    } else if let Some(rest) = strip_variable(token, "%CD%") {
        match rest {
            None => cwd.to_owned(),
            Some(rest) => resolve_abs(cwd, rest),
        }
    } else if token.starts_with('$') || token.starts_with('%') {
        return WorkspaceScope::Outside;
    } else if token.contains(['/', '\\']) || token == ".." {
        resolve_abs(cwd, token)
    } else {
        return WorkspaceScope::Workspace;
    };
    lex_classify(&joined, roots, data_dir)
}

/// The lexical twin of the local `command_scope`: cwd first, then
/// the `cd` chain, then the command text's own claims — same
/// regex layers and token walk, resolved against strings instead
/// of either filesystem. `State` propagates from every layer.
fn command_scope_remote(
    command: &str,
    cwd: &str,
    roots: &[String],
    data_dir: &str,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    use crate::tools::execute_command::classify::{quoted_path, segment_split, strip_variable};
    use crate::tools::execute_command::patterns::{
        cd_regex, install_regexes, path_patterns, piped_shell_regex, remote_regex, url_mask_regex,
    };
    use crate::tools::execute_command::tokens::path_tokens;

    let cwd_scope = lex_classify(cwd, roots, data_dir);
    if cwd_scope != WorkspaceScope::Workspace {
        return cwd_scope;
    }
    let mut effective = cwd.to_owned();
    for segment in segment_split(command) {
        let Some(captures) = cd_regex().captures(segment) else {
            continue;
        };
        let operation = captures[1].to_ascii_lowercase();
        if operation == "popd" || operation == "pop-location" {
            return WorkspaceScope::Outside;
        }
        let target = captures[2].trim().replace('`', "");
        let target = {
            let stripped = target
                .strip_prefix("--")
                .or_else(|| {
                    target
                        .strip_prefix("-path")
                        .or_else(|| target.strip_prefix("-literalpath"))
                })
                .map(str::trim_start)
                .unwrap_or(&target);
            stripped.to_owned()
        };
        if strip_variable(&target, "$OPENBUTLER_DATA_DIR").is_some()
            || strip_variable(&target, "%OPENBUTLER_DATA_DIR%").is_some()
        {
            return WorkspaceScope::State;
        }
        if target.is_empty() || target.contains(['$', '%', '~']) {
            return WorkspaceScope::Outside;
        }
        let target = if let Some(quoted) = quoted_path(&target) {
            quoted
        } else if target.contains(' ') {
            return WorkspaceScope::Outside;
        } else {
            target
        };
        effective = resolve_abs(&effective, &target);
        match lex_classify(&effective, roots, data_dir) {
            WorkspaceScope::Workspace => {}
            other => return other,
        }
    }
    for pattern in install_regexes() {
        if pattern.is_match(command) {
            return WorkspaceScope::Outside;
        }
    }
    if remote_regex().is_match(command) || piped_shell_regex().is_match(command) {
        return WorkspaceScope::Outside;
    }
    let stripped = command.replace('`', "");
    let text = url_mask_regex().replace_all(&stripped, " ");
    let mut answer = WorkspaceScope::Workspace;
    for pattern in path_patterns() {
        for captures in pattern.captures_iter(&text) {
            let Some(candidate) = captures.get(1) else {
                continue;
            };
            let candidate = candidate.as_str();
            let scope = if candidate.starts_with('~') {
                WorkspaceScope::Outside
            } else {
                lex_classify(&resolve_abs(cwd, candidate), roots, data_dir)
            };
            match scope {
                WorkspaceScope::Workspace => {}
                WorkspaceScope::State => return WorkspaceScope::State,
                _ => answer = WorkspaceScope::Outside,
            }
        }
    }
    for token in path_tokens(command) {
        let initial = lex_token_scope(&token, cwd, roots, data_dir);
        let scope = if effective != cwd {
            let moved = lex_token_scope(&token, &effective, roots, data_dir);
            if initial == WorkspaceScope::State || moved == WorkspaceScope::State {
                WorkspaceScope::State
            } else if initial != WorkspaceScope::Workspace {
                initial
            } else {
                moved
            }
        } else {
            initial
        };
        match scope {
            WorkspaceScope::Workspace => {}
            WorkspaceScope::State => return WorkspaceScope::State,
            _ => answer = WorkspaceScope::Outside,
        }
    }
    answer
}

/// The origin-side scope of one call, computed lexically: the
/// daemon classifies against the declared workspace root (and the
/// owner's trusted paths) without touching the origin filesystem.
/// `execute_command` runs the full lexical command walk (cwd, cd
/// chain, command-text tokens) so a `cd` out of the workspace or a
/// state path inside the text classifies exactly as it would
/// locally; the file tools classify their one target path.
pub fn remote_scope(
    definition_name: &str,
    context: &ToolCallContext,
) -> crate::tool_runtime::workspace_scope::WorkspaceScope {
    use crate::tool_runtime::workspace_scope::WorkspaceScope;
    let root = normalize_lexical(
        &context
            .workspace_root
            .display()
            .to_string()
            .replace('\\', "/"),
    );
    let data_dir = normalize_lexical(&context.data_dir.display().to_string().replace('\\', "/"));
    let mut roots: Vec<String> = vec![root.clone()];
    for trusted in &context.trusted_paths {
        roots.push(normalize_lexical(&trusted.replace('\\', "/")));
    }
    if definition_name == "execute_command" {
        let cwd_source = context
            .input
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| root.clone());
        let cwd = resolve_abs(&root, &cwd_source);
        let command = context
            .input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        return command_scope_remote(command, &cwd, &roots, &data_dir);
    }
    let target_source = match definition_name {
        "file_read" | "file_write" | "file_edit" | "glob" | "grep" => context
            .input
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        _ => None,
    };
    let Some(source) = target_source else {
        return WorkspaceScope::Unknown;
    };
    let target = resolve_abs(&root, &source);
    lex_classify(&target, &roots, &data_dir)
}
