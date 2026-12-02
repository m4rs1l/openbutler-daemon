//! Denials and the one-shot approval that lifts one.
//!
//! Source: `review-overrides.ts` (read 2026-11-27) — `recordDeniedAction`,
//! `listDeniedActions`, `approveDeniedAction`, `consumeApproval`. A denial is
//! remembered by a fingerprint of the call (tool, input, workspace), so the
//! same command in the same place is recognised when it comes back; approving
//! it stores a marker that the gate consumes **once**, which is what makes
//! `approve` a retry rather than a standing permission.
//!
//! The stores are rows in `openbutler.db` (`openbutler_denials`,
//! `openbutler_approvals`); a legacy versioned document imports once on
//! read and retires to `.migrated` with its bytes. A legacy file that no
//! longer parses is moved aside (`.corrupt`) instead of being deleted or
//! trusted: losing the list is recoverable, acting on a half-read list
//! is not.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// How many denials are kept; the oldest fall off the end.
pub(crate) const MAX_DENIALS: usize = 50;
/// The version both files carry.
const VERSION: u32 = 1;

/// One remembered denial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Denial {
    pub fingerprint: String,
    pub tool: String,
    /// The input as one line, bounded — enough to recognise the call.
    pub input_preview: String,
    pub workspace: String,
    pub reason: String,
    pub denied_at_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct DenialFile {
    version: u32,
    denials: Vec<Denial>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ApprovalFile {
    version: u32,
    approved: Vec<String>,
}

/// The stable identity of one call: the same tool, the same input and the same
/// workspace always hash the same.
pub fn fingerprint(tool: &str, input: &Value, workspace: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tool.as_bytes());
    hasher.update(b"\0");
    hasher.update(canonical(input).as_bytes());
    hasher.update(b"\0");
    hasher.update(workspace.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// A JSON value with sorted object keys, so two equal inputs never hash
/// differently because a map iterated in another order.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let body = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::Value::String(key.clone()),
                        canonical(&map[key])
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

fn denials_path(data_dir: &Path) -> PathBuf {
    data_dir.join("auto-review-denials.json")
}

fn approvals_path(data_dir: &Path) -> PathBuf {
    data_dir.join("auto-review-approvals.json")
}

/// Remembers one denial, newest last, capped: the insert and the
/// overflow falling off the end share one transaction.
pub fn record_denial(data_dir: &Path, denial: Denial) -> Result<(), String> {
    import_denials_once(data_dir);
    crate::store::review::record_denial(data_dir, &denial)
}

/// The remembered denials, oldest first.
pub fn list_denials(data_dir: &Path) -> Vec<Denial> {
    import_denials_once(data_dir);
    crate::store::review::list_denials(data_dir)
}

/// Marks the denial at `index` (1-based, as the list prints it) approved once.
/// Returns the denial so the caller can say what was approved.
pub fn approve_denial(data_dir: &Path, index: usize) -> Result<Denial, String> {
    import_denials_once(data_dir);
    let offset = i64::try_from(index.saturating_sub(1)).unwrap_or(i64::MAX);
    let Some(denial) = crate::store::review::denial_at(data_dir, offset)? else {
        return Err(format!(
            "There is no denial {index}. List them with `openbutler approve`."
        ));
    };
    import_approvals_once(data_dir);
    crate::store::review::mark_approval(data_dir, &denial.fingerprint)?;
    Ok(denial)
}

/// Takes the marker for this fingerprint, if one is waiting: the call may run
/// this once, and the next attempt needs a fresh approval.
pub fn consume_approval(data_dir: &Path, fingerprint: &str) -> bool {
    import_approvals_once(data_dir);
    crate::store::review::consume_approval(data_dir, fingerprint)
}

/// Whether a marker is waiting for this fingerprint, without taking it: the
/// step review skips a call whose marker the loop will lift exactly once.
pub fn has_approval(data_dir: &Path, fingerprint: &str) -> bool {
    import_approvals_once(data_dir);
    crate::store::review::has_approval(data_dir, fingerprint)
}

/// One legacy document per store: parsed with the version check, landed
/// as rows, retired to `.migrated` with its bytes; a document that no
/// longer parses is quarantined instead. Every failure swallows and
/// retries on the next call — the file stays until the rows are real.
fn import_denials_once(data_dir: &Path) {
    let path = denials_path(data_dir);
    if !path.is_file() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(file) = serde_json::from_str::<DenialFile>(&text) else {
        quarantine(&path);
        return;
    };
    if file.version != VERSION {
        quarantine(&path);
        return;
    }
    if crate::store::review::ensure_denials(data_dir, &file.denials) {
        retire(&path);
    }
}

/// The approvals twin of the denials import (same rules, marker rows).
fn import_approvals_once(data_dir: &Path) {
    let path = approvals_path(data_dir);
    if !path.is_file() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(file) = serde_json::from_str::<ApprovalFile>(&text) else {
        quarantine(&path);
        return;
    };
    if file.version != VERSION {
        quarantine(&path);
        return;
    }
    if crate::store::review::ensure_approvals(data_dir, &file.approved) {
        retire(&path);
    }
}

fn quarantine(path: &Path) {
    let mut aside = path.to_path_buf();
    aside.set_extension("corrupt");
    let _ = std::fs::rename(path, aside);
}

/// The imported file keeps its bytes beside the store: the import ran
/// once, and the leftover can never import again.
fn retire(path: &Path) {
    let mut retired = path.to_path_buf();
    retired.set_extension("migrated");
    let _ = std::fs::remove_file(&retired);
    let _ = std::fs::rename(path, retired);
}

#[cfg(test)]
mod tests {
    use super::{
        Denial, approve_denial, consume_approval, fingerprint, list_denials, record_denial,
    };
    use serde_json::json;

    fn dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ob-approvals-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn denial(tool: &str, command: &str) -> Denial {
        Denial {
            fingerprint: fingerprint(tool, &json!({ "command": command }), "/w"),
            tool: tool.to_owned(),
            input_preview: command.to_owned(),
            workspace: "/w".to_owned(),
            reason: "the target was chosen by the agent".to_owned(),
            denied_at_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn a_fingerprint_ignores_key_order_but_not_content() {
        let a = fingerprint("t", &json!({ "b": 1, "a": 2 }), "/w");
        let b = fingerprint("t", &json!({ "a": 2, "b": 1 }), "/w");
        assert_eq!(a, b);
        assert_ne!(a, fingerprint("t", &json!({ "a": 2, "b": 2 }), "/w"));
        assert_ne!(a, fingerprint("t", &json!({ "a": 2, "b": 1 }), "/other"));
        assert_ne!(a, fingerprint("u", &json!({ "a": 2, "b": 1 }), "/w"));
    }

    #[test]
    fn a_denial_is_listed_and_approved_once() {
        let dir = dir("once");
        let entry = denial("execute_command", "echo batch-ok");
        record_denial(&dir, entry.clone()).unwrap();
        assert_eq!(list_denials(&dir), vec![entry.clone()]);

        let approved = approve_denial(&dir, 1).unwrap();
        assert_eq!(approved.fingerprint, entry.fingerprint);
        // One marker, one use.
        assert!(consume_approval(&dir, &entry.fingerprint));
        assert!(!consume_approval(&dir, &entry.fingerprint));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approving_a_missing_row_is_refused_with_the_remedy() {
        let dir = dir("missing");
        let error = approve_denial(&dir, 1).unwrap_err();
        assert!(error.contains("openbutler approve"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The store lives in `openbutler.db`: a recorded denial is a row, no
    /// document beside it.
    #[test]
    fn a_denial_lands_in_the_database_not_a_document() {
        let dir = dir("db-denials");
        record_denial(&dir, denial("execute_command", "echo x")).unwrap();
        assert!(!dir.join("auto-review-denials.json").exists());
        assert_eq!(list_denials(&dir).len(), 1, "the denial is a row now");
    }

    /// A legacy denials document imports once on read: rows land, the file
    /// retires with its bytes, and the listing answers identically.
    #[test]
    fn a_legacy_denials_document_imports_once_and_retires() {
        let dir = dir("legacy-denials");
        let entry = denial("execute_command", "echo legacy");
        let document = serde_json::json!({ "version": 1, "denials": [entry] });
        std::fs::write(
            dir.join("auto-review-denials.json"),
            serde_json::to_string_pretty(&document).unwrap(),
        )
        .unwrap();

        assert_eq!(list_denials(&dir), vec![entry.clone()]);
        assert!(!dir.join("auto-review-denials.json").exists());
        assert!(dir.join("auto-review-denials.migrated").exists());
    }

    /// A corrupt legacy document is quarantined on import, never trusted:
    /// losing the list is recoverable, acting on a half-read list is not.
    #[test]
    fn a_corrupt_file_is_moved_aside_not_trusted() {
        let dir = dir("corrupt");
        std::fs::write(dir.join("auto-review-denials.json"), "[]\n").unwrap();
        assert!(list_denials(&dir).is_empty());
        assert!(dir.join("auto-review-denials.corrupt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
