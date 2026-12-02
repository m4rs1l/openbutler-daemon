//! The auto-review repository: rows in `openbutler_denials` (the 50-cap
//! in the same transaction) and `openbutler_approvals` (one-shot
//! markers). The service keeps the file imports, the version checks and
//! the user sentences; this module answers rows.

use std::path::Path;

use crate::auto_review::approvals::{Denial, MAX_DENIALS};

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

/// Remembers one denial, newest last, capped: the insert and the
/// overflow falling off the end share one transaction.
pub(crate) fn record_denial(data_dir: &Path, denial: &Denial) -> Result<(), String> {
    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    insert_denial(&transaction, denial).map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM openbutler_denials
             WHERE id NOT IN (SELECT id FROM openbutler_denials ORDER BY id DESC LIMIT ?1)",
            [MAX_DENIALS as i64],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())
}

/// The remembered denials, oldest first. An unopenable store answers an
/// empty list; a broken query does too — the list is display, never a
/// gate.
pub(crate) fn list_denials(data_dir: &Path) -> Vec<Denial> {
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

/// The denial at `offset` (0-based list position), on the writable open
/// the approval marker then joins. `None` is the caller's "no such
/// denial" sentence; any other failure surfaces as its message.
pub(crate) fn denial_at(data_dir: &Path, offset: i64) -> Result<Option<Denial>, String> {
    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    match connection.query_row(
        "SELECT fingerprint, tool, input_preview, workspace, reason, denied_at_ms
         FROM openbutler_denials ORDER BY id LIMIT 1 OFFSET ?1",
        [offset],
        denial_row,
    ) {
        Ok(denial) => Ok(Some(denial)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// One statement, one marker: `INSERT OR IGNORE` keeps an idempotent
/// approval beside a denial list that may repeat a fingerprint.
pub(crate) fn mark_approval(data_dir: &Path, fingerprint: &str) -> Result<(), String> {
    let connection = crate::ledger::open_writable(data_dir).map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT OR IGNORE INTO openbutler_approvals (fingerprint) VALUES (?1)",
            [fingerprint],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Takes the marker for this fingerprint, if one is waiting. The marker
/// stays consumed only if the store says so: a failed commit rolls back,
/// so a store error answers "no approval".
pub(crate) fn consume_approval(data_dir: &Path, fingerprint: &str) -> bool {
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
    transaction.commit().is_ok()
}

/// Whether a marker is waiting for this fingerprint, without taking it.
pub(crate) fn has_approval(data_dir: &Path, fingerprint: &str) -> bool {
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

/// The denials import's decision: `true` when the rows are now real
/// (already there, or landed in this transaction) — the caller retires
/// the document; `false` when the store refused anything — the file
/// stays for the next attempt. A missing store is created here, which
/// is the one moment an import may need it.
pub(crate) fn ensure_denials(data_dir: &Path, denials: &[Denial]) -> bool {
    let Ok(connection) = crate::ledger::open_writable(data_dir) else {
        return false;
    };
    let Ok(count) = connection.query_row("SELECT COUNT(*) FROM openbutler_denials", [], |row| {
        row.get::<_, i64>(0)
    }) else {
        return false;
    };
    if count > 0 {
        return true;
    }
    let Ok(transaction) = connection.unchecked_transaction() else {
        return false;
    };
    for denial in denials {
        if insert_denial(&transaction, denial).is_err() {
            return false;
        }
    }
    transaction.commit().is_ok()
}

/// The approvals twin of the denials import (same rules, marker rows).
pub(crate) fn ensure_approvals(data_dir: &Path, fingerprints: &[String]) -> bool {
    let Ok(connection) = crate::ledger::open_writable(data_dir) else {
        return false;
    };
    let Ok(count) = connection.query_row("SELECT COUNT(*) FROM openbutler_approvals", [], |row| {
        row.get::<_, i64>(0)
    }) else {
        return false;
    };
    if count > 0 {
        return true;
    }
    let Ok(transaction) = connection.unchecked_transaction() else {
        return false;
    };
    for fingerprint in fingerprints {
        if transaction
            .execute(
                "INSERT OR IGNORE INTO openbutler_approvals (fingerprint) VALUES (?1)",
                [fingerprint],
            )
            .is_err()
        {
            return false;
        }
    }
    transaction.commit().is_ok()
}
