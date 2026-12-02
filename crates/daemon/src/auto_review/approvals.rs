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
const MAX_DENIALS: usize = 50;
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
    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "INSERT INTO openbutler_denials
             (fingerprint, tool, input_preview, workspace, reason, denied_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                denial.fingerprint,
                denial.tool,
                denial.input_preview,
                denial.workspace,
                denial.reason,
                denial.denied_at_ms,
            ],
        )
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM openbutler_denials
             WHERE id NOT IN (SELECT id FROM openbutler_denials ORDER BY id DESC LIMIT ?1)",
            [MAX_DENIALS as i64],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())
}

/// The remembered denials, oldest first.
pub fn list_denials(data_dir: &Path) -> Vec<Denial> {
    import_denials_once(data_dir);
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_dir) else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare(
        "SELECT fingerprint, tool, input_preview, workspace, reason, denied_at_ms
         FROM openbutler_denials ORDER BY id",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], denial_row) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

/// Marks the denial at `index` (1-based, as the list prints it) approved once.
/// Returns the denial so the caller can say what was approved.
pub fn approve_denial(data_dir: &Path, index: usize) -> Result<Denial, String> {
    import_denials_once(data_dir);
    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    let offset = i64::try_from(index.saturating_sub(1)).unwrap_or(i64::MAX);
    let denial = match connection.query_row(
        "SELECT fingerprint, tool, input_preview, workspace, reason, denied_at_ms
         FROM openbutler_denials ORDER BY id LIMIT 1 OFFSET ?1",
        [offset],
        denial_row,
    ) {
        Ok(denial) => denial,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(format!(
                "There is no denial {index}. List them with `openbutler approve`."
            ));
        }
        Err(error) => return Err(error.to_string()),
    };
    import_approvals_once(data_dir);
    // One statement, one marker: `INSERT OR IGNORE` keeps an idempotent
    // approval beside a denial list that may repeat a fingerprint.
    connection
        .execute(
            "INSERT OR IGNORE INTO openbutler_approvals (fingerprint) VALUES (?1)",
            [&denial.fingerprint],
        )
        .map_err(|error| error.to_string())?;
    Ok(denial)
}

/// Takes the marker for this fingerprint, if one is waiting: the call may run
/// this once, and the next attempt needs a fresh approval.
pub fn consume_approval(data_dir: &Path, fingerprint: &str) -> bool {
    import_approvals_once(data_dir);
    let Ok(connection) = crate::ledger::open_writable(data_dir) else {
        return false;
    };
    let Ok(transaction) = connection.unchecked_transaction() else {
        return false;
    };
    let removed = match transaction.execute(
        "DELETE FROM openbutler_approvals WHERE fingerprint = ?1",
        [fingerprint],
    ) {
        Ok(removed) => removed,
        Err(_) => return false,
    };
    if removed == 0 {
        return false;
    }
    // The marker stays consumed only if the store says so: a failed
    // commit rolls back, so a store error answers "no approval".
    transaction.commit().is_ok()
}

/// Whether a marker is waiting for this fingerprint, without taking it: the
/// step review skips a call whose marker the loop will lift exactly once.
pub fn has_approval(data_dir: &Path, fingerprint: &str) -> bool {
    import_approvals_once(data_dir);
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_dir) else {
        return false;
    };
    connection
        .query_row(
            "SELECT 1 FROM openbutler_approvals WHERE fingerprint = ?1",
            [fingerprint],
            |row| row.get::<_, i64>(0),
        )
        .is_ok()
}

/// One row, one denial.
fn denial_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Denial> {
    Ok(Denial {
        fingerprint: row.get(0)?,
        tool: row.get(1)?,
        input_preview: row.get(2)?,
        workspace: row.get(3)?,
        reason: row.get(4)?,
        denied_at_ms: row.get(5)?,
    })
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
    let Ok(connection) = crate::ledger::open_writable(data_dir) else {
        return;
    };
    let Ok(count) = connection.query_row("SELECT COUNT(*) FROM openbutler_denials", [], |row| {
        row.get::<_, i64>(0)
    }) else {
        return;
    };
    if count == 0 {
        let Ok(transaction) = connection.unchecked_transaction() else {
            return;
        };
        for denial in &file.denials {
            if insert_denial(&transaction, denial).is_err() {
                return;
            }
        }
        if transaction.commit().is_err() {
            return;
        }
    }
    retire(&path);
}

fn insert_denial(connection: &rusqlite::Connection, denial: &Denial) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO openbutler_denials
         (fingerprint, tool, input_preview, workspace, reason, denied_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            denial.fingerprint,
            denial.tool,
            denial.input_preview,
            denial.workspace,
            denial.reason,
            denial.denied_at_ms,
        ],
    )?;
    Ok(())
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
    let Ok(connection) = crate::ledger::open_writable(data_dir) else {
        return;
    };
    let Ok(count) = connection.query_row("SELECT COUNT(*) FROM openbutler_approvals", [], |row| {
        row.get::<_, i64>(0)
    }) else {
        return;
    };
    if count == 0 {
        let Ok(transaction) = connection.unchecked_transaction() else {
            return;
        };
        for fingerprint in &file.approved {
            if transaction
                .execute(
                    "INSERT OR IGNORE INTO openbutler_approvals (fingerprint) VALUES (?1)",
                    [fingerprint],
                )
                .is_err()
            {
                return;
            }
        }
        if transaction.commit().is_err() {
            return;
        }
    }
    retire(&path);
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

        let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM openbutler_denials", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1, "the denial is a row now");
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

        let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM openbutler_denials", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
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
