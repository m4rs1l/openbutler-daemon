//! Workspace scope classification: what a command may reach, from where.

use std::path::{Path, PathBuf};

use super::ExecuteEnvironment;
use super::patterns::{
    cd_regex, install_regexes, path_patterns, piped_shell_regex, remote_regex, url_mask_regex,
};
use super::tokens::path_tokens;
use crate::state::home_dir;
use crate::tool_runtime::workspace_scope::{WorkspaceScope, classify_trusted_path};

// --- workspace scope ---------------------------------------------------------

/// The scope hook for this tool: the working directory first, then the
/// command text itself against the trusted roots. `State` propagates
/// from every layer — the state set is never downgraded into an
/// approval prompt (the invariant: not approvable).
pub fn command_scope(command: &str, cwd: &Path, env: &ExecuteEnvironment) -> WorkspaceScope {
    let roots = vec![env.workspace_root.clone(), env.scratch_root.clone()];
    let cwd_scope = classify_trusted_path(cwd, &roots, &env.data_dir);
    if cwd_scope != WorkspaceScope::Workspace {
        return cwd_scope;
    }
    let (cd_scope, effective) = classify_cd(command, cwd, &roots, &env.data_dir);
    if cd_scope != WorkspaceScope::Workspace {
        return cd_scope;
    }
    classify_command_access(command, cwd, &effective, &roots, &env.data_dir)
}

/// The paths one command would touch, for the outside whitelist only
/// (spec: the exception list for the outside layer). The same walk the
/// scope uses: the effective `cd` target plus every path-shaped token,
/// resolved against it. The gate consults this only when the scope
/// already said `Outside` - a refusal never reaches it.
pub fn outside_candidates(command: &str, cwd: &Path, env: &ExecuteEnvironment) -> Vec<PathBuf> {
    let roots = vec![env.workspace_root.clone(), env.scratch_root.clone()];
    let (_, effective) = classify_cd(command, cwd, &roots, &env.data_dir);
    // The cwd itself is the scope layer's own first check (it decides
    // Workspace/Outside before any prompt); the whitelist covers only
    // the targets the command text reaches for.
    let mut candidates: Vec<PathBuf> = Vec::new();
    for token in path_tokens(command) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let path = if token.starts_with('~') {
            // `~` resolves to home in the classifier; candidates only
            // need a shape the matcher can compare, so keep it literal.
            PathBuf::from(token)
        } else if Path::new(token).is_absolute() || Path::new(token).has_root() {
            PathBuf::from(token)
        } else if token.contains(['/', '\\']) || token.starts_with("..") {
            effective.join(token)
        } else {
            continue;
        };
        candidates.push(path);
    }
    candidates
}

fn is_within_directory(root: &Path, target: &Path) -> bool {
    let root = normalize(root);
    let target = normalize(target);
    target.starts_with(&root)
}

fn normalize(path: &Path) -> PathBuf {
    let absolute = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(absolute.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        absolute
    }
}

/// What the command's `cd` chain claims, plus where the shell ends up.
/// `State` the moment an effective directory lands in the state set —
/// checked per step, because a `cd` into state is itself an access;
/// `Outside` for shapes that cannot prove insideness (unknown
/// variables, quotes, popd). The second element is the walked final
/// directory for the token pass to classify against.
fn classify_cd(
    command: &str,
    cwd: &Path,
    roots: &[PathBuf],
    data_dir: &Path,
) -> (WorkspaceScope, PathBuf) {
    let segments = segment_split(command);
    let cd = cd_regex();
    let mut current_directory = cwd.to_path_buf();
    for segment in segments {
        let Some(captures) = cd.captures(segment) else {
            continue;
        };
        let operation = captures[1].to_ascii_lowercase();
        if operation == "popd" || operation == "pop-location" {
            return (WorkspaceScope::Outside, current_directory);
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
        if let Some(rest) = strip_variable(&target, "$OPENBUTLER_DATA_DIR") {
            let base = data_dir.to_path_buf();
            current_directory = match rest {
                None => base,
                Some(rest) => base.join(rest),
            };
        } else if let Some(rest) = strip_variable(&target, "%OPENBUTLER_DATA_DIR%") {
            let base = data_dir.to_path_buf();
            current_directory = match rest {
                None => base,
                Some(rest) => base.join(rest),
            };
        } else if target.is_empty() || target.contains(['$', '%', '~']) {
            return (WorkspaceScope::Outside, current_directory);
        } else {
            let target = if let Some(quoted) = quoted_path(&target) {
                quoted
            } else if target.contains(' ') {
                return (WorkspaceScope::Outside, current_directory);
            } else {
                target
            };
            let absolute = PathBuf::from(&target);
            let absolute = if absolute.is_absolute() {
                absolute
            } else {
                current_directory.join(&target)
            };
            current_directory = std::fs::canonicalize(&absolute).unwrap_or(absolute);
        }
        if crate::self_protected::is_state_path_in(data_dir, &current_directory) {
            return (WorkspaceScope::State, current_directory);
        }
        if !roots
            .iter()
            .any(|root| is_within_directory(root, &current_directory))
        {
            return (WorkspaceScope::Outside, current_directory);
        }
    }
    (WorkspaceScope::Workspace, current_directory)
}

/// What the command's own text claims: `State` as soon as one path
/// candidate lands in the state set (never downgraded to an approval
/// prompt), `Outside` for the shapes that cannot prove insideness,
/// `Workspace` otherwise. Tokens classify against the initial cwd and
/// — when a `cd` moved the shell — against the effective directory
/// too. Arbitrary interpreter code and shell assignments are outside
/// this transitional layer's claims: they cannot be proven from text
/// and ask as ordinary outside paths until a sandbox boundary exists.
fn classify_command_access(
    command: &str,
    cwd: &Path,
    effective: &Path,
    roots: &[PathBuf],
    data_dir: &Path,
) -> WorkspaceScope {
    for pattern in install_regexes() {
        if pattern.is_match(command) {
            return WorkspaceScope::Outside;
        }
    }
    // Remote fetchers and piped interpreters: code from an unreviewed
    // producer, never bounded by the workspace.
    if remote_regex().is_match(command) || piped_shell_regex().is_match(command) {
        return WorkspaceScope::Outside;
    }
    // The regex layers see absolute shapes and fixed prefixes; the
    // token pass sees everything else a shell would expand — an
    // embedded `..`, a variable prefix, a bare parent reference.
    // Backticks are stripped for the pattern pass too (PowerShell
    // escapes), so an escaped absolute path matches its real shape.
    let stripped = command.replace('`', "");
    let text = url_mask_regex().replace_all(&stripped, " ");
    let mut answer = WorkspaceScope::Workspace;
    for pattern in path_patterns() {
        for captures in pattern.captures_iter(&text) {
            let Some(candidate) = captures.get(1) else {
                continue;
            };
            let candidate = candidate.as_str();
            let expanded = if let Some(rest) = candidate.strip_prefix('~') {
                home_dir().join(rest)
            } else if Path::new(candidate).is_absolute() {
                PathBuf::from(candidate)
            } else {
                cwd.join(candidate)
            };
            match classify_trusted_path(&expanded, roots, data_dir) {
                WorkspaceScope::State => return WorkspaceScope::State,
                WorkspaceScope::Workspace => {}
                _ => answer = WorkspaceScope::Outside,
            }
        }
    }
    // The regex layers see absolute shapes and fixed prefixes; the
    // token pass sees everything else a shell would expand — an
    // embedded `..`, a variable prefix, a bare parent reference.
    for token in path_tokens(command) {
        let initial = classify_token(&token, cwd, roots, data_dir);
        let scope = if effective != cwd {
            let moved = classify_token(&token, effective, roots, data_dir);
            // State wins from either vantage point; otherwise the
            // directory the shell is actually in decides, with the
            // initial answer kept when it already proved a claim.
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
            WorkspaceScope::State => return WorkspaceScope::State,
            WorkspaceScope::Workspace => {}
            _ => answer = WorkspaceScope::Outside,
        }
    }
    answer
}

/// What one path token claims about a root: `Outside`/`Unknown` for the
/// shapes that cannot prove insideness, `State` when it lands in the
/// application's own data, and the classifier's answer otherwise.
/// Non-path tokens (empty, bare names) claim nothing: `Workspace`.
pub(super) fn classify_token(
    token: &str,
    cwd: &Path,
    roots: &[PathBuf],
    data_dir: &Path,
) -> WorkspaceScope {
    let token = token.trim();
    // PowerShell's backtick is its escape character: `` `C:\data ``
    // and mid-token `` C:\dat`a `` reach the same files as their
    // unescaped spellings. Classify the unescaped token so the
    // escape cannot launder a path past the state check (the
    // execution guard runs this same classifier). Other shells'
    // backquotes (command substitution) classify by their inner
    // text either way — the transitional layer's documented limit.
    let stripped = token.replace('`', "");
    let token = stripped.as_str();
    if token.is_empty() {
        return WorkspaceScope::Workspace;
    }
    let expanded: PathBuf = if token == "~" || token.starts_with("~/") || token.starts_with("~\\") {
        home_dir().join(&token[1..])
    } else if token.starts_with('~') {
        // `~someone`: another account's home is unknown from here.
        return WorkspaceScope::Outside;
    } else if let Some(rest) = strip_variable(token, "$PWD") {
        match rest {
            None => cwd.to_path_buf(),
            Some(rest) => cwd.join(rest),
        }
    } else if let Some(rest) = strip_variable(token, "%CD%") {
        match rest {
            None => cwd.to_path_buf(),
            Some(rest) => cwd.join(rest),
        }
    } else if let Some(rest) = strip_variable(token, "$OPENBUTLER_DATA_DIR") {
        // The daemon's own data directory: knowable, so it classifies
        // as state instead of an unknown variable.
        match rest {
            None => data_dir.to_path_buf(),
            Some(rest) => data_dir.join(rest),
        }
    } else if let Some(rest) = strip_variable(token, "%OPENBUTLER_DATA_DIR%") {
        match rest {
            None => data_dir.to_path_buf(),
            Some(rest) => data_dir.join(rest),
        }
    } else if token.starts_with('$') || token.starts_with('%') {
        return WorkspaceScope::Outside;
    } else if token.contains(['/', '\\'])
        || token == ".."
        || cwd.join(token).symlink_metadata().is_ok()
    {
        // A bare name that exists here is a path claim like any other:
        // a symlink/junction named `linkfile` resolves through the
        // parents walk below, so it cannot launder state or outside
        // targets as an innocuous bare word. A name that does not
        // exist (a command verb, a file yet to be created) claims
        // nothing.
        PathBuf::from(token)
    } else {
        return WorkspaceScope::Workspace;
    };
    let joined = if expanded.is_absolute() || expanded.has_root() {
        expanded
    } else {
        cwd.join(expanded)
    };
    // Collapse `.`/`..` first: the classifier's walk reads parents
    // lexically, and a `..` sitting in an intermediate segment would
    // otherwise make it give up as `Unknown`.
    classify_trusted_path(&collapse(&joined), roots, data_dir)
}

/// `Some(rest)` when the token is exactly `prefix` (`None`) or `prefix`
/// followed by a path separator; `None` when the token only starts
/// with the letters (`$PWDfoo` is a different variable).
pub(crate) fn strip_variable<'a>(token: &'a str, prefix: &str) -> Option<Option<&'a str>> {
    let rest = token.strip_prefix(prefix)?;
    if rest.is_empty() {
        return Some(None);
    }
    rest.starts_with(['/', '\\']).then_some(Some(&rest[1..]))
}

/// Lexical `.`/`..` resolution over the joined path: the target may
/// not exist yet, so the segments collapse before the classifier
/// walks the filesystem.
fn collapse(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `command.split(/&&|\|\||[;&|\n]/)` — the segment boundaries the cd
/// walk respects.
pub(crate) fn segment_split(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut rest = command;
    while !rest.is_empty() {
        let boundary = rest
            .find("&&")
            .map(|index| (index, 2))
            .or_else(|| rest.find("||").map(|index| (index, 2)))
            .or_else(|| rest.find(['&', ';', '|', '\n']).map(|index| (index, 1)));
        match boundary {
            Some((index, width)) => {
                segments.push(&rest[..index]);
                rest = &rest[index + width..];
            }
            None => {
                segments.push(rest);
                break;
            }
        }
    }
    segments
}

pub(crate) fn quoted_path(target: &str) -> Option<String> {
    let bytes = target.as_bytes();
    if bytes.first() == Some(&b'"') && bytes.last() == Some(&b'"') && target.len() >= 2 {
        return Some(target[1..target.len() - 1].to_owned());
    }
    if bytes.first() == Some(&b'\'') && bytes.last() == Some(&b'\'') && target.len() >= 2 {
        return Some(target[1..target.len() - 1].to_owned());
    }
    None
}
