//! The informed root choice (spec: "User-facing language"): sharing a
//! whole drive or the user's folder with the agent is a decision worth
//! stating once. The predicate is pure; the attach answer and the ack
//! live in the workspace record (phase 6 tasks 2 and 3).

use std::path::Path;

/// The spec's sentence, byte-for-byte: what the client shows once for
/// a root that shares the whole drive or the user's folder.
pub const ROOT_WARNING_SENTENCE: &str = "You are sharing your whole drive (or your user folder) with the agent. Everything in it can be read and changed. Share anyway?";

/// The one rule for an attach answer: the sentence rides along when the
/// root warns and the owner has not acknowledged it yet. The answer
/// itself never changes - the warning informs, it never blocks.
pub fn root_warning_for(view: &serde_json::Value) -> Option<&'static str> {
    let acked = view.get("rootWarningAck").is_some();
    if acked {
        return None;
    }
    let root = view.get("root").and_then(serde_json::Value::as_str)?;
    needs_root_warning(std::path::Path::new(root)).then_some(ROOT_WARNING_SENTENCE)
}

/// True for the two shapes the spec names - the whole drive/filesystem
/// root and the current user's home folder - and false for every
/// ordinary project choice.
pub fn needs_root_warning(root: &Path) -> bool {
    is_filesystem_root(root) || is_user_home(root)
}

/// `C:\`, `/`, a bare drive letter with or without a trailing
/// separator, and a macOS volume root (`/Volumes/Name`).
fn is_filesystem_root(root: &Path) -> bool {
    let text = root.to_string_lossy();
    let trimmed = text.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        // `/` or `\`
        return true;
    }
    // A bare drive letter: `C:` / `C:\`.
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    // macOS volumes live under /Volumes/<name>; sharing one is sharing
    // the whole volume.
    if trimmed == "/Volumes" {
        return false;
    }
    trimmed
        .strip_prefix("/Volumes/")
        .is_some_and(|rest| !rest.contains('/'))
}

/// The current user's home folder (either platform's variable, with a
/// trailing separator treated as the same folder).
fn is_user_home(root: &Path) -> bool {
    let Some(home) = home_dir() else {
        return false;
    };
    let normalize = |path: &Path| -> std::path::PathBuf {
        let text = path.to_string_lossy();
        let trimmed = text.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            path.to_path_buf()
        } else {
            std::path::PathBuf::from(trimmed)
        }
    };
    normalize(root) == normalize(&home)
}

fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
}
