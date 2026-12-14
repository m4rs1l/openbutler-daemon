//! Shared core for the file tools: path resolution, the one text-write
//! gate, atomic writes, the line diff stat and the post-write integrity
//! checks. Read, write and edit all go through these functions, so a rule
//! is stated once and cannot drift between them.
//!
//! Sources: legacy `src/file-write-core.ts` (`MAX_WRITE_BYTES`,
//! `resolveFilePath`, `validateTextWrite`, `writeTextAtomically`,
//! `diffStat`) and `src/text-integrity.ts` (`inspectTextIntegrity`), read
//! 2026-11-28. The regexes are the source's, with JS `\w` spelled out as
//! `[A-Za-z0-9_]` (the Rust regex crate is Unicode-aware by default).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::state::home_dir;
use crate::tool_runtime::pipeline::ToolCallContext;
use crate::tool_runtime::workspace_scope::{WorkspaceScope, classify_trusted_path};

/// The largest file the write tools accept (source: 2 MiB).
pub const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
/// The largest text file `file_read` decodes (source: 2 MiB).
pub const MAX_TEXT_FILE_BYTES: usize = 2 * 1024 * 1024;
/// The largest non-text file `file_read` will even stat into a refusal.
pub const MAX_OTHER_MEDIA_BYTES: usize = 10 * 1024 * 1024;
/// Paths in results are clipped so one absurd name cannot flood a transcript.
pub const MAX_PATH_CHARS: usize = 512;
/// The source's per-call line/entry ceiling for `file_read`, shared by
/// the local reader and the remote backend so the two cannot drift.
pub const MAX_FILE_READ_LINES: usize = 5_000;

/// A decoded text file: the content, the on-disk byte length and the hash
/// of the exact bytes (hashing the raw bytes is the tool's contract).
pub struct TextFile {
    pub content: String,
    pub size_bytes: usize,
    pub sha256: String,
}

/// Clips a path for a result the way the source does (`slice(0, 512)`).
pub fn clip_path(path: &Path) -> String {
    path.display()
        .to_string()
        .chars()
        .take(MAX_PATH_CHARS)
        .collect()
}

/// `resolveFilePath`: `file:` URLs, `~` expansion, absolute paths, and
/// everything else relative to the workspace root.
/// The refusal every file tool applies right after resolving: the
/// state set is closed even in full-access mode (spec:
/// self-protected enforcement point 3), so the check lives at the
/// resolve, not at the approval gate. `None` lets the call continue.
pub fn refuse_resolved_state(context: &ToolCallContext, path: &Path) -> Option<Value> {
    crate::self_protected::refuse_state_path_in(&context.data_dir, path)
        .err()
        .map(|message| json!({ "status": "error", "error": message }))
}

pub fn resolve_file_path(source: &str, workspace_root: &Path) -> PathBuf {
    if source.len() >= 5
        && source[..5].eq_ignore_ascii_case("file:")
        && let Ok(url) = url::Url::parse(source)
        && let Ok(path) = url.to_file_path()
    {
        return path;
    }
    let expanded = expand_home(source);
    let path = Path::new(&expanded);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    }
}

/// Expands a leading `~` to the owner's home directory.
fn expand_home(source: &str) -> String {
    let home = home_dir();
    if source == "~" {
        return home.display().to_string();
    }
    if let Some(rest) = source
        .strip_prefix("~/")
        .or_else(|| source.strip_prefix("~\\"))
    {
        return home.join(rest).display().to_string();
    }
    source.to_owned()
}

/// The scope of a path the tool requires: an empty or unresolvable path is
/// `Unknown`, never silently treated as inside.
pub fn target_scope(context: &ToolCallContext) -> WorkspaceScope {
    let source = context
        .input
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if source.is_empty() {
        return WorkspaceScope::Unknown;
    }
    let target = resolve_file_path(source, &context.workspace_root);
    classify_trusted_path(
        &target,
        std::slice::from_ref(&context.workspace_root),
        &context.data_dir,
    )
}

/// The scope of a search root: an absent path means the workspace root
/// itself, like the source's `.` default.
pub fn search_scope(context: &ToolCallContext) -> WorkspaceScope {
    let source = context
        .input
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(".");
    let target = resolve_file_path(source, &context.workspace_root);
    classify_trusted_path(
        &target,
        std::slice::from_ref(&context.workspace_root),
        &context.data_dir,
    )
}

/// The integral value of a JSON number, or `None` when it is not an
/// integer: integral floats (`2.0`) count, fractional ones do not —
/// the one integer reading every file tool shares.
pub fn integer_value_opt(value: &Value) -> Option<i64> {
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

/// The paging-input validation both `file_read` backends apply before
/// anything else: `offset`/`limit`/`characterOffset` sentences are
/// stated once here, so the local reader and the remote translation
/// refuse identically. `Some` is the refusal result to answer with.
pub fn validate_read_paging(input: &Value) -> Option<Value> {
    let offset = input.get("offset");
    if offset.is_some_and(|value| !is_positive_integer(value)) {
        return Some(json!({
            "status": "invalid",
            "error": "offset must be a positive 1-based line or entry number.",
        }));
    }
    let limit = input.get("limit");
    if limit.is_some_and(|value| {
        !is_positive_integer(value)
            || integer_value_opt(value).unwrap_or_default() > MAX_FILE_READ_LINES as i64
    }) {
        return Some(json!({
            "status": "invalid",
            "error": format!("limit must be between 1 and {MAX_FILE_READ_LINES}."),
        }));
    }
    let character_offset = input.get("characterOffset");
    if character_offset.is_some_and(|value| !is_non_negative_integer(value)) {
        return Some(json!({
            "status": "invalid",
            "error": "characterOffset must be a non-negative Unicode code-point offset.",
        }));
    }
    None
}

/// True for the control bytes no text tool accepts: NUL through backspace,
/// vertical tab, form feed and the escape block (the source's read gate).
pub fn has_binary_controls(value: &str) -> bool {
    value.chars().any(|character| {
        matches!(character,
            '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}')
    })
}

/// The same gate for writes, which additionally refuses DEL.
fn has_write_controls(value: &str) -> bool {
    has_binary_controls(value) || value.contains('\u{7f}')
}

/// Reads a text file under the source's gate: size first, then strict
/// UTF-8, then control characters. A refusal is a shaped result, never a
/// panic or a half-read string. A hardlink into the state set refuses
/// by file identity before any byte is read — name classification
/// cannot see that shape.
pub fn read_text_file(data_dir: &Path, path: &Path, max_bytes: usize) -> Result<TextFile, Value> {
    if crate::self_protected::shares_state_identity(data_dir, path) {
        return Err(json!({
            "status": "error",
            "path": clip_path(path),
            "error": crate::self_protected::REFUSAL,
        }));
    }
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Err(json!({
                "status": "invalid",
                "path": clip_path(path),
                "error": format!("The file could not be read: {error}"),
            }));
        }
    };
    let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if size > max_bytes {
        return Err(json!({
            "status": "too_large",
            "path": clip_path(path),
            "sizeBytes": size,
            "maxBytes": max_bytes,
        }));
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(json!({
                "status": "invalid",
                "path": clip_path(path),
                "error": format!("The file could not be read: {error}"),
            }));
        }
    };
    if bytes.len() > max_bytes {
        return Err(json!({
            "status": "too_large",
            "path": clip_path(path),
            "sizeBytes": bytes.len(),
            "maxBytes": max_bytes,
        }));
    }
    let content = match String::from_utf8(bytes.clone()) {
        Ok(content) => content,
        Err(_) => {
            return Err(json!({
                "status": "unsupported",
                "path": clip_path(path),
                "error": "Only UTF-8 text files and supported images are supported.",
            }));
        }
    };
    if has_binary_controls(&content) {
        return Err(json!({
            "status": "unsupported",
            "path": clip_path(path),
            "error": "Binary or control-character files are not supported.",
        }));
    }
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let sha256 = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(TextFile {
        content,
        size_bytes: bytes.len(),
        sha256,
    })
}

/// The single content gate every whole-file or edited-file write passes:
/// size and control characters. Callers write only after this returns.
pub fn validate_text_write(content: &str) -> Result<(usize, String), Value> {
    let size_bytes = content.len();
    if size_bytes > MAX_WRITE_BYTES {
        return Err(json!({
            "status": "too_large",
            "sizeBytes": size_bytes,
            "maxBytes": MAX_WRITE_BYTES,
        }));
    }
    if has_write_controls(content) {
        return Err(json!({
            "status": "invalid",
            "error": "content must not contain binary control characters.",
        }));
    }
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let sha256 = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((size_bytes, sha256))
}

/// Temp file plus rename so a crash cannot leave a half-written target.
/// The temporary carries a fresh id and is created exclusively, so two
/// writers can never land in the same one.
pub fn write_text_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let temporary = directory.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// `split(/\r?\n/)`: a trailing newline still yields a final empty line,
/// which is what line counts and offsets in the source count.
pub fn split_lines(value: &str) -> Vec<&str> {
    let bytes = value.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        let end = if index > start && bytes[index - 1] == b'\r' {
            index - 1
        } else {
            index
        };
        lines.push(&value[start..end]);
        start = index + 1;
    }
    lines.push(&value[start..]);
    lines
}

/// The byte offset of the n-th character (the end of the string when `n`
/// reaches the length).
fn byte_at(value: &str, characters: usize) -> usize {
    if characters == 0 {
        return 0;
    }
    match value.char_indices().nth(characters) {
        Some((byte, _)) => byte,
        None => value.len(),
    }
}

/// `sliceUnicodeCodePoints`: a page of at most `limit` code points
/// starting at `offset`, the total count, and where the next page starts.
pub fn slice_code_points(
    value: &str,
    offset: usize,
    limit: usize,
) -> Option<(String, usize, Option<usize>)> {
    let total = value.chars().count();
    if offset > total {
        return None;
    }
    let end_index = offset.saturating_add(limit).min(total);
    let start = byte_at(value, offset);
    let end = byte_at(value, end_index);
    let next = if end_index < total {
        Some(end_index)
    } else {
        None
    };
    Some((value[start..end].to_owned(), total, next))
}

const MAX_DIFF_INPUT_LINES: usize = 4_000;
const MAX_DIFF_COMPLEXITY: usize = 8_000;
const MAX_DIFF_TRACE: usize = 3_000;

/// `diffStat`: exact added/removed line counts from a small Myers diff.
/// `None` when either side is too large to diff safely; callers then fall
/// back to plain line counts.
pub fn diff_stat(old_text: &str, new_text: &str) -> Option<(usize, usize)> {
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    if old_lines.len() > MAX_DIFF_INPUT_LINES || new_lines.len() > MAX_DIFF_INPUT_LINES {
        return None;
    }
    if old_lines.len() + new_lines.len() > MAX_DIFF_COMPLEXITY {
        return None;
    }
    let ops = myers_ops(&old_lines, &new_lines)?;
    let mut added = 0usize;
    let mut removed = 0usize;
    for op in ops {
        match op {
            DiffOp::Insert => added += 1,
            DiffOp::Delete => removed += 1,
            DiffOp::Equal => {}
        }
    }
    Some((added, removed))
}

#[derive(Clone, Copy)]
enum DiffOp {
    Equal,
    Delete,
    Insert,
}

fn myers_ops(a: &[&str], b: &[&str]) -> Option<Vec<DiffOp>> {
    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < a.len() - prefix
        && suffix < b.len() - prefix
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let mut ops = Vec::new();
    ops.extend(std::iter::repeat_n(DiffOp::Equal, prefix));
    ops.extend(myers_middle(
        &a[prefix..a.len() - suffix],
        &b[prefix..b.len() - suffix],
    )?);
    ops.extend(std::iter::repeat_n(DiffOp::Equal, suffix));
    Some(ops)
}

fn myers_middle(a: &[&str], b: &[&str]) -> Option<Vec<DiffOp>> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    if n == 0 {
        return Some(std::iter::repeat_n(DiffOp::Insert, b.len()).collect());
    }
    if m == 0 {
        return Some(std::iter::repeat_n(DiffOp::Delete, a.len()).collect());
    }
    let max = n + m;
    let missing = isize::MIN / 2;
    let mut v: HashMap<isize, isize> = HashMap::new();
    v.insert(1, 0);
    let mut trace: Vec<HashMap<isize, isize>> = Vec::new();
    let mut d = 0isize;
    while d <= max {
        let previous = v.clone();
        let mut snapshot: HashMap<isize, isize> = HashMap::new();
        let mut k = -d;
        while k <= d {
            let down = k == -d
                || (k != d
                    && previous.get(&(k - 1)).copied().unwrap_or(missing)
                        < previous.get(&(k + 1)).copied().unwrap_or(missing));
            let mut x = if down {
                previous.get(&(k + 1)).copied().unwrap_or(0)
            } else {
                previous.get(&(k - 1)).copied().unwrap_or(-1) + 1
            };
            let mut y = x - k;
            while x < n && y >= 0 && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            snapshot.insert(k, x);
            if x >= n && y >= m {
                trace.push(snapshot);
                return Some(backtrack(&trace, a, b));
            }
            k += 2;
        }
        v = snapshot.clone();
        trace.push(snapshot);
        if trace.len() > MAX_DIFF_TRACE {
            return None;
        }
        d += 1;
    }
    None
}

fn backtrack(trace: &[HashMap<isize, isize>], a: &[&str], b: &[&str]) -> Vec<DiffOp> {
    let missing = isize::MIN / 2;
    let mut ops: Vec<DiffOp> = Vec::new();
    let mut x = a.len() as isize;
    let mut y = b.len() as isize;
    let mut depth = trace.len() as isize - 1;
    while depth >= 1 {
        let v = &trace[depth as usize - 1];
        let k = x - y;
        let down = k == -depth
            || (k != depth
                && v.get(&(k - 1)).copied().unwrap_or(missing)
                    < v.get(&(k + 1)).copied().unwrap_or(missing));
        let previous_k = if down { k + 1 } else { k - 1 };
        let previous_x = v.get(&previous_k).copied().unwrap_or(0);
        let previous_y = previous_x - previous_k;
        while x > previous_x && y > previous_y {
            x -= 1;
            y -= 1;
            ops.push(DiffOp::Equal);
        }
        if x == previous_x {
            y -= 1;
            ops.push(DiffOp::Insert);
        } else {
            x -= 1;
            ops.push(DiffOp::Delete);
        }
        depth -= 1;
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        ops.push(DiffOp::Equal);
    }
    ops.reverse();
    ops
}

/// `inspectTextIntegrity`: damage that must never be written (errors) and
/// suspicious shapes that are reported but written (warnings).
pub fn inspect_integrity(before: Option<&str>, after: &str) -> (Vec<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    // Encoding damage: a BOM or doubled encoding the previous content did
    // not have is the shell round-trip signature.
    let had_bom = before.is_some_and(|before| before.starts_with('\u{feff}'));
    if !had_bom && after.starts_with('\u{feff}') {
        errors
            .push("the new content starts with a UTF-8 BOM that the file did not have".to_owned());
    }
    let mojibake = Regex::new(
        "\u{00C2}[\u{0080}-\u{00BF}\u{00B7}]|\u{00C3}[\u{0080}-\u{00BF}]|\u{00E2}\u{20AC}[\u{0161}\u{009C}\u{009D}]|\u{00E2}\u{2020}\u{2019}",
    );
    if let Ok(mojibake) = mojibake {
        let before_hits = before.map_or(0, |before| mojibake.find_iter(before).count());
        let after_hits = mojibake.find_iter(after).count();
        if after_hits > before_hits {
            errors.push(format!(
                "the new content contains {} doubled-encoded character sequence(s); a UTF-8 file was probably rewritten through a tool that read it as ANSI",
                after_hits - before_hits
            ));
        }
    }

    // Structure: a file that balanced its brackets before must still
    // balance them.
    if let Some(before) = before {
        let previous = balance(before);
        let next = balance(after);
        let was_balanced = previous == (0, 0, 0);
        if was_balanced && next != (0, 0, 0) {
            let mut parts = Vec::new();
            if next.0 != 0 {
                parts.push(format!(
                    "{} brace(s) ({})",
                    if next.0 > 0 { "unclosed" } else { "extra" },
                    next.0
                ));
            }
            if next.1 != 0 {
                parts.push(format!(
                    "{} parenthesis/parentheses ({})",
                    if next.1 > 0 { "unclosed" } else { "extra" },
                    next.1
                ));
            }
            if next.2 != 0 {
                parts.push(format!(
                    "{} bracket(s) ({})",
                    if next.2 > 0 { "unclosed" } else { "extra" },
                    next.2
                ));
            }
            errors.push(format!("the edit leaves {}", parts.join(", ")));
        }
    }

    // A declaration that disappeared while its name still appears is the
    // signature of an anchor that swallowed the line.
    let before_names = before.map(declared_names).unwrap_or_default();
    let after_names = declared_names(after);
    let mut removed: Vec<String> = Vec::new();
    for name in before_names.keys() {
        if after_names.contains_key(name) {
            continue;
        }
        let pattern = format!(r"\b{}\b", regex::escape(name));
        let references = Regex::new(&pattern)
            .map(|regex| regex.find_iter(after).count())
            .unwrap_or(0);
        if references > 0 {
            removed.push(format!("{name} ({references} remaining reference(s))"));
        }
    }
    if !removed.is_empty() {
        warnings.push(format!(
            "no longer declared but still present: {}",
            removed
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // The same name declared twice, where the previous content did not.
    let mut doubled: Vec<String> = Vec::new();
    for (name, count) in &after_names {
        if *count < 2 {
            continue;
        }
        if before_names.get(name).copied().unwrap_or(0) >= 2 {
            continue;
        }
        doubled.push(name.clone());
    }
    if !doubled.is_empty() {
        warnings.push(format!(
            "declared more than once: {}",
            doubled
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // A line that now appears twice in a row: the duplicate-insert
    // signature.
    let previous_duplicates = before.map(adjacent_duplicates).unwrap_or_default();
    let fresh: Vec<String> = adjacent_duplicates(after)
        .into_iter()
        .filter(|line| !previous_duplicates.contains(line))
        .collect();
    if !fresh.is_empty() {
        warnings.push(format!(
            "a line now repeats immediately: {}",
            fresh
                .iter()
                .take(3)
                .map(|line| format!("\"{}\"", line.trim().chars().take(60).collect::<String>()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    (errors, warnings)
}

fn balance(text: &str) -> (i64, i64, i64) {
    let count = |character: char| text.chars().filter(|value| *value == character).count() as i64;
    (
        count('{') - count('}'),
        count('(') - count(')'),
        count('[') - count(']'),
    )
}

/// Names bound by the source's declaration regex plus `import { … }`.
fn declared_names(text: &str) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let declaration = Regex::new(
        r"(?:^|\n)[ \t]*(?:export[ \t]+)?(?:default[ \t]+)?(?:async[ \t]+)?(?:function|class|interface|type|enum|const|let|var)[ \t]+([A-Za-z_$][A-Za-z0-9_$]*)",
    );
    if let Ok(declaration) = declaration {
        for capture in declaration.captures_iter(text) {
            if let Some(name) = capture.get(1) {
                *counts.entry(name.as_str().to_owned()).or_insert(0) += 1;
            }
        }
    }
    let imports = Regex::new(r"import[ \t]+(?:type[ \t]+)?\{([^}]*)\}[ \t]*from");
    if let Ok(imports) = imports {
        for capture in imports.captures_iter(text) {
            let Some(list) = capture.get(1) else {
                continue;
            };
            for part in list.as_str().split(',') {
                let name = part.split_whitespace().last().unwrap_or_default().trim();
                if !name.is_empty()
                    && name.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '_' | '$')
                    })
                    && name.chars().next().is_some_and(|first| {
                        first.is_ascii_alphabetic() || matches!(first, '_' | '$')
                    })
                {
                    *counts.entry(name.to_owned()).or_insert(0) += 1;
                }
            }
        }
    }
    counts
}

/// Lines that appear twice in a row, ignoring trailing whitespace.
fn adjacent_duplicates(text: &str) -> std::collections::HashSet<String> {
    let mut duplicates = std::collections::HashSet::new();
    let mut previous: Option<&str> = None;
    for line in text.split('\n') {
        let current = line.trim_end();
        if let Some(previous) = previous
            && previous == current
            && !current.trim().is_empty()
        {
            duplicates.insert(current.to_owned());
        }
        previous = Some(current);
    }
    duplicates
}
