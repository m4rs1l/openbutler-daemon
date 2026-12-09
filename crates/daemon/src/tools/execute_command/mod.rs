//! `execute_command`: validation, workspace scope, and the shell run.
//!
//! Sources: legacy `src/tools/execute-command.ts` (read 2026-11-17),
//! `src/workspace-scope.ts`, `src/tool-output.ts`, `src/tools/shell.ts`.
//!
//! The pipeline stages around this function (approval, ledger, redaction)
//! are the registry's job and land with the batch loop; this module is
//! the tool itself: what may run, where, and what comes back.

mod child_output;
pub mod shell;

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::state::home_dir;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;

use self::shell::ResolvedShell;
use crate::tool_runtime::pipeline::{DEFAULT_TOOL_TIMEOUT_SECONDS, MAX_TOOL_TIMEOUT_SECONDS};
use crate::tool_runtime::tool_output::{
    TOOL_OUTPUT_COMMAND_CHARS, ToolOutputWriter, tool_output_notice, tool_output_root_in,
};
use crate::tool_runtime::workspace_scope::{WorkspaceScope, classify_trusted_path};

const MAX_COMMAND_CHARS: usize = 10_000;

/// Everything the tool reads from its caller: the turn's scope and the
/// configured shell, injected so tests never touch the host settings.
#[derive(Debug, Clone)]
/// Everything the tool reads from its caller (scope, shell, paths).
pub struct ExecuteEnvironment {
    pub workspace_root: PathBuf,
    pub scratch_root: PathBuf,
    pub command_shell: Option<String>,
    pub session_id: Option<String>,
    pub data_dir: PathBuf,
    /// The turn's stop flag: a running command polls it and is killed the
    /// moment the owner stops the turn, instead of waiting out the timeout.
    pub stop: Option<Arc<AtomicBool>>,
}

/// Whether the owner has asked the running turn to stop.
fn stop_requested(stop: Option<&Arc<AtomicBool>>) -> bool {
    stop.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// `execute` for `execute_command`: never throws — every refusal is a
/// status object the model reads, exactly like the source.
pub fn execute_command(
    input: &Value,
    env: &ExecuteEnvironment,
    target: Option<&Path>,
    timeout_seconds: Option<u64>,
) -> Value {
    let Some(raw) = input.get("command") else {
        return invalid("command must be a string.");
    };
    let Some(raw) = raw.as_str() else {
        return invalid("command must be a string.");
    };
    let command = raw.trim().replace("\r\n", "\n");
    if command.is_empty()
        || command.encode_utf16().count() > MAX_COMMAND_CHARS
        || command.chars().any(is_control_rejected)
    {
        return invalid("command must be 1-10000 characters and contain no control characters.");
    }
    let target = match target {
        Some(target) => target.to_path_buf(),
        None => resolve_command_directory(input.get("cwd"), &env.workspace_root),
    };
    // Execution-time refusals (spec: self-protected enforcement point 4):
    // full access never reaches a state path - the cwd and the command's
    // own path tokens refuse outright, not merely approval-gated.
    if let Err(message) = crate::self_protected::refuse_state_path_in(&env.data_dir, &target) {
        return json!({ "status": "error", "error": message });
    }
    let roots = vec![env.workspace_root.clone(), env.scratch_root.clone()];
    for token in path_tokens(&command) {
        if classify_token(&token, &target, &roots, &env.data_dir) == WorkspaceScope::State {
            return json!({ "status": "error", "error": crate::self_protected::REFUSAL });
        }
    }
    let timeout = timeout_seconds
        .filter(|seconds| (1..=MAX_TOOL_TIMEOUT_SECONDS).contains(seconds))
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECONDS);
    run_shell(&command, &target, env, Duration::from_secs(timeout))
}

/// Legacy control-character class: tab, newline and CR survive, the rest
/// of C0 plus DEL never reaches a shell.
fn is_control_rejected(ch: char) -> bool {
    let code = ch as u32;
    code <= 0x08 || (0x0B..=0x1F).contains(&code) || code == 0x7F
}

fn invalid(message: &str) -> Value {
    json!({ "status": "invalid", "error": message })
}

/// `resolveCommandDirectory`: relative paths resolve from the session
/// workspace, then canonicalised through existing parents. The catalog's
/// scope and execute hooks both resolve their target through it.
pub fn resolve_command_directory(value: Option<&Value>, workspace_root: &Path) -> PathBuf {
    let requested = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.to_path_buf());
    let absolute = if requested.is_absolute() {
        requested
    } else {
        workspace_root.join(requested)
    };
    std::fs::canonicalize(&absolute).unwrap_or(absolute)
}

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
        let target = captures[2].trim().to_owned();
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
    let text = url_mask_regex().replace_all(command, " ");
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
/// The command as a shell groups it: whitespace and metacharacters
/// separate, quotes keep words together and never survive into the
/// token, and a backslash is an ordinary character — a path separator
/// on Windows and a harmless fragment elsewhere.
fn path_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(delimiter) => {
                if ch == delimiter {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                ch if ch.is_whitespace()
                    || matches!(ch, '&' | '|' | ';' | '<' | '>' | '(' | ')') =>
                {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(ch),
            },
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// What one path token claims about a root: `Outside`/`Unknown` for the
/// shapes that cannot prove insideness, `State` when it lands in the
/// application's own data, and the classifier's answer otherwise.
/// Non-path tokens (empty, bare names) claim nothing: `Workspace`.
fn classify_token(token: &str, cwd: &Path, roots: &[PathBuf], data_dir: &Path) -> WorkspaceScope {
    let token = token.trim();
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
    } else if token.contains(['/', '\\']) || token == ".." {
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
fn strip_variable<'a>(token: &'a str, prefix: &str) -> Option<Option<&'a str>> {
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
fn segment_split(command: &str) -> Vec<&str> {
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

fn quoted_path(target: &str) -> Option<String> {
    let bytes = target.as_bytes();
    if bytes.first() == Some(&b'"') && bytes.last() == Some(&b'"') && target.len() >= 2 {
        return Some(target[1..target.len() - 1].to_owned());
    }
    if bytes.first() == Some(&b'\'') && bytes.last() == Some(&b'\'') && target.len() >= 2 {
        return Some(target[1..target.len() - 1].to_owned());
    }
    None
}

fn regex(pattern: &str) -> Regex {
    // Every pattern here is a static constant verified by
    // `static_patterns_compile`; a failure is a programmer error.
    Regex::new(pattern)
        .unwrap_or_else(|error| panic!("static pattern `{pattern}` is valid: {error}"))
}

fn cd_regex() -> &'static Regex {
    static CD: OnceLock<Regex> = OnceLock::new();
    CD.get_or_init(|| {
        regex(r"(?i)\b(cd|chdir|pushd|push-location|popd|pop-location|set-location|sl)\b(.*)$")
    })
}

/// The install/privilege/home/environment access rules, verbatim from
/// the source (one pattern per rule).
fn install_regexes() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)\b(?:npm|pnpm|bun)\s+(?:install|i|add)\b[^&;|]*(?:\s-g\b|\s--global\b|\s--location=global\b|\s--prefix(?:=|\s))",
            r"(?i)\b(?:npm|pnpm|bun)\s+link\b|\byarn\s+global\s+(?:add|remove|upgrade)\b",
            r"(?i)\b(?:pip\d*|python(?:\d+(?:\.\d+)?)?)\s+(?:-m\s+pip\s+)?(?:install|uninstall)\b",
            r"(?i)\b(?:brew|apt|apt-get|dnf|yum|pacman|zypper|choco|scoop|winget)\s+(?:install|remove|uninstall|upgrade|update|link|tap)\b",
            r"(?:^|[;&|\s])(?:sudo|doas)\s|\b(?:Invoke-Expression|iex)\b",
            r"(?i)\$\(|`[^`]*`|\$\{[^}]+\}|\$(?:HOME|USERPROFILE|APPDATA|LOCALAPPDATA)\b|\$env:(?:USERPROFILE|APPDATA|LOCALAPPDATA|HOMEDRIVE|HOMEPATH)\b|%(?:USERPROFILE|APPDATA|LOCALAPPDATA)%",
        ]
        .iter()
        .map(|pattern| regex(pattern))
        .collect()
    })
}

fn remote_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex(
            r"(?i)\b(?:curl|wget|iwr|Invoke-WebRequest|irm|Invoke-RestMethod|Start-BitsTransfer|bitsadmin)\b",
        )
    })
}

fn piped_shell_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex(
            r"(?i)\|\s*(?:[^\s|;&]*[\\/])?(?:sh|bash|zsh|dash|ksh|csh|tcsh|fish|python\d*|node|perl|ruby|php|lua|osascript|iex|Invoke-Expression|cmd|powershell|pwsh)\b",
        )
    })
}

fn url_mask_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| regex(r#"(?i)https?://[^\s"'`<>|;&,\)\]\}]*"#))
}

/// The five path shapes the source scans after URLs are masked out.
fn path_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r#"(?:^|[\s"'=:(])([A-Za-z]:[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            r#"(?:^|[\s"'=:(])(\\\\[^\\/\s]+[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            r#"(?:^|[\s"'=:(])((?:\.\.|\.\.?)[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            r#"(?:^|[\s"'=:(])(~[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            // The source uses a negative lookahead (`/(?!/)`); the Rust
            // engine has none, so the alternation states it directly: a
            // slash leading a token, or a lone slash on a boundary.
            r#"(?:^|[\s"'=:(])((?:/[^/\s"'`<>|;&,\)\]\}][^\s"'`<>|;&,\)\]\}]*)|(?:/[\s"'`<>|;&,\)\]\}]|$))"#,
        ]
        .iter()
        .map(|pattern| regex(pattern))
        .collect()
    })
}

// --- the shell run ----------------------------------------------------------

/// Removes terminal escape sequences and control bytes — the one rule
/// for what the model may see. Kept public as a pure function so the
/// cleaning is tested without a shell.
pub fn clean_output(raw: &str) -> String {
    static OSC: OnceLock<Regex> = OnceLock::new();
    static CSI: OnceLock<Regex> = OnceLock::new();
    static FE: OnceLock<Regex> = OnceLock::new();
    let osc = OSC.get_or_init(|| regex(r"\x1b\][^\x07]*(?:\x07|\x1b\\)"));
    let csi = CSI.get_or_init(|| regex(r"\x1b\[[0-?]*[ -/]*[@-~]"));
    let fe = FE.get_or_init(|| regex(r"\x1b[@-_]"));
    let cleaned = osc.replace_all(raw, "");
    let cleaned = csi.replace_all(&cleaned, "");
    let cleaned = fe.replace_all(&cleaned, "");
    cleaned
        .chars()
        .filter(|ch| {
            let code = *ch as u32;
            !(code <= 0x08
                || (0x0B..=0x0C).contains(&code)
                || (0x0E..=0x1F).contains(&code)
                || code == 0x7F)
        })
        .collect()
}

/// Terminates everything the shell started, not just the shell — best
/// effort by design: a timeout must not be delayed by a process that
/// refuses to die.
fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        // The shell was spawned in its own process group, so its pid is
        // the group id.
        let _ = Command::new("kill")
            .args(["-9", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct StreamCapture {
    root: PathBuf,
    inline: String,
    truncated: bool,
    spill: Option<ToolOutputWriter>,
    spill_channel: Option<&'static str>,
    prefix_written: bool,
}

impl StreamCapture {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            inline: String::new(),
            truncated: false,
            spill: None,
            spill_channel: None,
            prefix_written: false,
        }
    }

    fn append(&mut self, text: &str, channel: &'static str, session: Option<&str>) {
        self.inline.push_str(text);
        let overflow = self.inline.chars().count() > TOOL_OUTPUT_COMMAND_CHARS;
        if overflow {
            self.truncated = true;
        }
        if overflow || self.spill.is_some() {
            if self.spill.is_none() {
                self.spill = ToolOutputWriter::open_at(&self.root, session, "execute_command").ok();
                if let Some(spill) = self.spill.as_mut() {
                    let buffered = std::mem::take(&mut self.inline);
                    spill.write(&format!(
                        "[{channel}]\n{}{}\n",
                        buffered,
                        if buffered.ends_with('\n') || buffered.is_empty() {
                            ""
                        } else {
                            "\n"
                        }
                    ));
                    self.spill_channel = Some(channel);
                    self.prefix_written = true;
                }
            }
            if let Some(spill) = self.spill.as_mut() {
                if self.spill_channel != Some(channel) {
                    spill.write(&format!("\n[{channel}]\n"));
                    self.spill_channel = Some(channel);
                }
                spill.write(text);
            }
        }
        if self.inline.chars().count() > TOOL_OUTPUT_COMMAND_CHARS {
            let kept: String = self
                .inline
                .chars()
                .take(TOOL_OUTPUT_COMMAND_CHARS)
                .collect();
            self.inline = kept;
        }
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    capture: Arc<Mutex<StreamCapture>>,
    channel: &'static str,
    session: Option<String>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut pipe = match pipe {
            Some(pipe) => pipe,
            None => return,
        };
        let mut buffer = [0u8; 8192];
        // One decoder per pipe: UTF-8 with an incomplete tail carried
        // to the next read, and the child's ANSI code page the moment
        // a sequence is invalid (a Windows child writes its locale).
        let mut decoder = child_output::ChildOutput::new();
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let text = decoder.push(&buffer[..count]);
                    if let Ok(mut capture) = capture.lock() {
                        capture.append(&text, channel, session.as_deref());
                    }
                }
                Err(_) => break,
            }
        }
        let tail = decoder.finish();
        if !tail.is_empty()
            && let Ok(mut capture) = capture.lock()
        {
            capture.append(&tail, channel, session.as_deref());
        }
    })
}

/// The boundary wrap for one spawn: bwrap on Linux, Seatbelt on macOS,
/// the untouched spawn where the install has no native backend (which
/// is also the Windows path - MXC lands with its own task).
/// One shell run through Windows MXC (spec phase 5, the owner's
/// decision): the SDK owns the one-shot lifecycle - spawn, capture and
/// timeout - and answers the same result shape the local spawn does.
/// Network and UI stay omitted (denied by default, matching the other
/// backends); the state directory is never a granted path.
#[cfg(windows)]
fn run_shell_mxc(
    command: &str,
    cwd: &Path,
    env: &ExecuteEnvironment,
    timeout: Duration,
    shell: &shell::ResolvedShell,
) -> Value {
    use mxc_sdk::v1::policy::FilesystemPolicy;
    use mxc_sdk::v1::{ContainerRequest, RunOptions, run};

    // The command line the sandboxed shell receives: launcher flags
    // first, the command text last - the same order the local spawn
    // uses.
    let mut cmdline = format!("\"{}\"", shell.executable);
    for flag in &shell.launcher_args {
        cmdline.push_str(&format!(" \"{flag}\""));
    }
    cmdline.push_str(&format!(" \"{command}\""));

    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let mut request = ContainerRequest::new(cmdline);
    request.filesystem = Some(FilesystemPolicy {
        readwrite_paths: vec![
            env.workspace_root.display().to_string(),
            env.scratch_root.display().to_string(),
        ],
        readonly_paths: vec![format!("{system_root}\\System32")],
        denied_paths: Vec::new(),
        clear_policy_on_exit: None,
    });
    // MXC refuses Win32-prefixed paths (\\?\): hand it the plain form.
    let working_directory = cwd.display().to_string();
    let working_directory = working_directory
        .strip_prefix(r"\\?\")
        .or_else(|| working_directory.strip_prefix(r"\\.\"))
        .unwrap_or(&working_directory)
        .to_owned();
    request.working_directory = Some(working_directory);
    // MXC requires these two; TEMP/TMP keep per-user files inside the
    // granted scratch tree.
    request.environment = Some(vec![
        ("SystemRoot".to_owned(), system_root),
        (
            "LOCALAPPDATA".to_owned(),
            env.scratch_root.display().to_string(),
        ),
        ("TEMP".to_owned(), env.scratch_root.display().to_string()),
        ("TMP".to_owned(), env.scratch_root.display().to_string()),
    ]);
    request.timeout_ms = Some(timeout.as_millis().min(u128::from(u32::MAX)) as u32);

    let mut result = serde_json::Map::new();
    match run(request, RunOptions { telemetry: None }) {
        Ok(execution) => {
            let code = match execution.outcome {
                mxc_sdk::v1::WaitResult::Exited(code) => Some(code),
                _ => None,
            };
            let timed_out = !matches!(execution.outcome, mxc_sdk::v1::WaitResult::Exited(_));
            if timed_out {
                result.insert("status".into(), json!("timed_out"));
                result.insert(
                    "error".into(),
                    json!(format!(
                        "Tool exceeded {} seconds. Cancellation was requested; inspect the target before retrying because external effects may be incomplete.",
                        timeout.as_secs()
                    )),
                );
                result.insert("exitCode".into(), Value::Null);
            } else {
                result.insert(
                    "status".into(),
                    json!(if code == Some(0) {
                        "completed"
                    } else {
                        "failed"
                    }),
                );
                result.insert(
                    "exitCode".into(),
                    match code {
                        Some(code) => json!(code),
                        None => Value::Null,
                    },
                );
                result.insert("error".into(), Value::Null);
            }
            let stdout = child_output::decode_complete(&execution.stdout);
            let stderr = child_output::decode_complete(&execution.stderr);
            result.insert("stdout".into(), json!(clean_output(&stdout)));
            result.insert("stderr".into(), json!(clean_output(&stderr)));
            result.insert("truncated".into(), json!(false));
        }
        Err(error) => {
            // A backend that cannot serve the request (host prep, tier,
            // policy): the honest failure, never a silent local spawn.
            result.insert("status".into(), json!("failed"));
            result.insert("exitCode".into(), Value::Null);
            result.insert("error".into(), json!(format!("MXC: {error}")));
            result.insert("stdout".into(), json!(""));
            result.insert("stderr".into(), json!(""));
            result.insert("truncated".into(), json!(false));
        }
    }
    Value::Object(result)
}

#[cfg(unix)]
fn wrap_spawn(
    executable: &str,
    arguments: Vec<String>,
    cwd: &std::path::Path,
    workspace_root: &std::path::Path,
    scratch_root: &std::path::Path,
    data_dir: &std::path::Path,
) -> (String, Vec<String>, std::path::PathBuf) {
    // The boundary wrap (spec phase 5): wherever a native layer
    // stands for this install — whatever else the install carries —
    // the shell runs inside it: the granted roots bind, the state
    // directory never exists inside, namespaces are unshared. Without
    // a layer the spawn below is byte-identical to before (the
    // product rule: the agent's computer and the client's guard are
    // independent facts, 2026-12-10).
    if !crate::sandbox::InstallShape::read(data_dir).is_some_and(|shape| shape.has_boundary()) {
        return (executable.to_owned(), arguments, cwd.to_path_buf());
    }
    use crate::sandbox::native::NativeSandbox;
    let backend = NativeSandbox::detect();

    #[cfg(target_os = "linux")]
    if backend == NativeSandbox::Bwrap {
        let argv = crate::sandbox::native::bwrap_shell_argv(
            executable,
            &arguments,
            cwd,
            workspace_root,
            scratch_root,
        );
        let sandbox_cwd = std::path::PathBuf::from(
            argv.iter()
                .position(|arg| arg == "--chdir")
                .and_then(|index| argv.get(index + 1))
                .cloned()
                .unwrap_or_else(|| "/workspace".to_owned()),
        );
        return ("bwrap".to_owned(), argv, sandbox_cwd);
    }

    #[cfg(target_os = "macos")]
    if backend == NativeSandbox::Seatbelt {
        let profile = crate::sandbox::native::seatbelt_profile(workspace_root, scratch_root);
        let argv = crate::sandbox::native::seatbelt_shell_argv(&profile, executable, &arguments);
        return ("sandbox-exec".to_owned(), argv, cwd.to_path_buf());
    }

    let _ = backend;
    (executable.to_owned(), arguments, cwd.to_path_buf())
}

fn run_shell(command: &str, cwd: &Path, env: &ExecuteEnvironment, timeout: Duration) -> Value {
    // Defence in depth (spec: self-protected enforcement point 6): the
    // spawn itself refuses a state cwd, so a future caller that skips
    // the resolver still cannot land a process in the state set.
    if let Err(message) = crate::self_protected::refuse_state_path_in(&env.data_dir, cwd) {
        return json!({ "status": "error", "error": message });
    }
    let shell: ResolvedShell = match shell::resolve_shell(env.command_shell.as_deref()) {
        Ok(shell) => shell,
        Err(error) => {
            return json!({
                "status": "failed",
                "exitCode": Value::Null,
                "stdout": "",
                "stderr": "",
                "error": format!("Shell configuration: {error}"),
                "truncated": false,
            });
        }
    };
    let mut arguments = shell.launcher_args.clone();
    arguments.push(command.to_owned());

    // The boundary wrap (spec phase 5): on an install with a native
    // backend the shell runs inside it - the granted roots bind, the
    // state directory never exists inside, namespaces are unshared.
    // Without a backend the spawn below is byte-identical to before.
    #[cfg(unix)]
    let (program, arguments, spawn_cwd) = wrap_spawn(
        &shell.executable,
        arguments,
        cwd,
        &env.workspace_root,
        &env.scratch_root,
        &env.data_dir,
    );
    #[cfg(windows)]
    let (program, arguments, spawn_cwd) = {
        use crate::sandbox::native::NativeSandbox;
        let native_install = crate::sandbox::InstallShape::read(&env.data_dir)
            .is_some_and(|shape| shape.has_boundary());
        if native_install && NativeSandbox::detect() == NativeSandbox::Mxc {
            // MXC owns the whole one-shot lifecycle (spawn, capture,
            // timeout): the shell never reaches Command::spawn.
            return run_shell_mxc(command, cwd, env, timeout, &shell);
        }
        (shell.executable.clone(), arguments, cwd.to_path_buf())
    };

    let mut command_builder = Command::new(&program);
    command_builder
        .args(&arguments)
        .current_dir(spawn_cwd)
        // The daemon's own configuration never reaches a child shell:
        // `$OPENBUTLER_DATA_DIR` must not become an expansion channel
        // the classifier cannot see.
        .env_remove("OPENBUTLER_DATA_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Never flash a console window for a background tool call.
        command_builder.creation_flags(0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group so a stop can signal the whole group.
        command_builder.process_group(0);
    }

    let mut child = match command_builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return json!({
                "status": "failed",
                "exitCode": Value::Null,
                "stdout": "",
                "stderr": "",
                "error": error.to_string(),
                "truncated": false,
            });
        }
    };
    let pid = child.id();

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let session = env.session_id.clone();
    // Spill files and the retention sweep that runs when one closes both
    // work on this directory, so it must be the dedicated one: the data
    // directory itself holds settings, tokens and schedules.
    let spill_root = tool_output_root_in(&env.data_dir);
    let stdout_capture = Arc::new(Mutex::new(StreamCapture::new(spill_root.clone())));
    let stderr_capture = Arc::new(Mutex::new(StreamCapture::new(spill_root)));
    let readers = [
        spawn_reader(
            stdout_pipe,
            Arc::clone(&stdout_capture),
            "stdout",
            session.clone(),
        ),
        spawn_reader(stderr_pipe, Arc::clone(&stderr_capture), "stderr", session),
    ];

    // One absolute deadline for the whole tree.
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut interrupted = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                // The owner's stop reaches a running command: the tree is
                // killed where it stands and the result names the
                // interruption instead of waiting out the deadline.
                if stop_requested(env.stop.as_ref()) {
                    interrupted = true;
                    kill_process_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.wait();
                break None;
            }
        }
    };
    for reader in readers {
        let _ = reader.join();
    }

    let mut stdout = stdout_capture.lock().unwrap_or_else(|p| p.into_inner());
    let mut stderr = stderr_capture.lock().unwrap_or_else(|p| p.into_inner());
    let mut result = serde_json::Map::new();
    if interrupted {
        result.insert("status".into(), json!("stopped"));
        result.insert(
            "error".into(),
            json!("The command was stopped by the user."),
        );
        result.insert("exitCode".into(), Value::Null);
    } else if timed_out {
        result.insert("status".into(), json!("timed_out"));
        result.insert(
            "error".into(),
            json!(format!(
                "Tool exceeded {} seconds. Cancellation was requested; inspect the target before retrying because external effects may be incomplete.",
                timeout.as_secs()
            )),
        );
        result.insert("exitCode".into(), Value::Null);
    } else {
        let code = status.and_then(|status| status.code());
        result.insert(
            "status".into(),
            json!(if code == Some(0) {
                "completed"
            } else {
                "failed"
            }),
        );
        result.insert(
            "exitCode".into(),
            match code {
                Some(code) => json!(code),
                None => Value::Null,
            },
        );
        result.insert("error".into(), Value::Null);
    }
    result.insert("stdout".into(), json!(clean_output(&stdout.inline)));
    result.insert("stderr".into(), json!(clean_output(&stderr.inline)));
    result.insert(
        "truncated".into(),
        json!(stdout.truncated || stderr.truncated),
    );

    let spill = stdout
        .spill
        .as_mut()
        .map(|writer| writer.close())
        .or_else(|| stderr.spill.as_mut().map(|writer| writer.close()));
    if let Some((path, saved_chars, dropped_chars)) = spill {
        let total = stdout.inline.chars().count() + stderr.inline.chars().count() + saved_chars;
        result.insert("spilledTo".into(), json!(path.display().to_string()));
        result.insert(
            "note".into(),
            json!(tool_output_notice(&path, total, dropped_chars)),
        );
    }
    Value::Object(result)
}

#[cfg(test)]
mod spawn_guard_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn the_spawn_refuses_a_state_cwd_even_if_the_resolver_lagged() {
        let dir = std::env::temp_dir().join(format!(
            "ob-test-spawn-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let env = ExecuteEnvironment {
            workspace_root: dir.clone(),
            scratch_root: dir.join("scratch"),
            command_shell: None,
            session_id: None,
            data_dir: dir.clone(),
            stop: None,
        };
        // Bypass every resolver: the spawn gets the state directory
        // itself as its cwd (defence in depth, enforcement point 6).
        let value = run_shell("echo should-not-run", &dir, &env, Duration::from_secs(5));
        assert_eq!(value["status"], "error", "{value}");
        assert_eq!(value["error"], crate::self_protected::REFUSAL, "{value}");
        assert!(
            !value["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("should-not-run"),
            "no process ever started"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
