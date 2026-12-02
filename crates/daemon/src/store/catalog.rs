//! The catalog repository: every statement against `openbutler_catalog`
//! and the `catalog.fetched_at` freshness stamp. The catalog module owns
//! normalization, legacy-file validation and the index shape; this
//! module answers rows and carries the publish transaction.

use std::path::Path;

/// One provider row: the normalized line plus the counts the index has
/// always carried.
pub(crate) struct CatalogRow {
    pub(crate) provider_id: String,
    pub(crate) line: String,
    pub(crate) model_count: i64,
    pub(crate) tool_capable_count: i64,
}

/// The summary columns as the index reads them.
pub(crate) struct CatalogSummary {
    pub(crate) provider_id: String,
    pub(crate) length: i64,
    pub(crate) model_count: i64,
    pub(crate) tool_capable_count: i64,
}

/// The stored bytes of every line — zero for a store that cannot answer.
pub(crate) fn total_bytes(data_dir: &Path) -> u64 {
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_dir) else {
        return 0;
    };
    connection
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(line)), 0) FROM openbutler_catalog",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|bytes| u64::try_from(bytes).unwrap_or(0))
        .unwrap_or(0)
}

/// One stored line for `provider_id` — raw; the caller verifies it.
pub(crate) fn provider_line(data_dir: &Path, provider_id: &str) -> Option<String> {
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_dir) else {
        return None;
    };
    connection
        .query_row(
            "SELECT line FROM openbutler_catalog WHERE provider_id = ?1",
            [provider_id],
            |row| row.get(0),
        )
        .ok()
}

/// The two facts every catalog read agrees on: the freshness stamp and
/// the row count. `None` when there is no store yet (reads never
/// create).
pub(crate) fn revision_parts(data_dir: &Path) -> Option<(String, i64)> {
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_dir) else {
        return None;
    };
    let fetched_at: String = connection
        .query_row(
            "SELECT value FROM openbutler_state WHERE key = 'catalog.fetched_at'",
            [],
            |row| row.get(0),
        )
        .ok()?;
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM openbutler_catalog", [], |row| {
            row.get(0)
        })
        .ok()?;
    Some((fetched_at, count))
}

/// Every provider's summary columns in id order — no read walks a byte
/// interior. `None` when there is no store to answer.
pub(crate) fn summary_rows(data_dir: &Path) -> Option<Vec<CatalogSummary>> {
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_dir) else {
        return None;
    };
    let mut statement = connection
        .prepare(
            "SELECT provider_id, LENGTH(line), model_count, tool_capable_count
             FROM openbutler_catalog ORDER BY provider_id",
        )
        .ok()?;
    let rows = statement
        .query_map([], |row| {
            Ok(CatalogSummary {
                provider_id: row.get(0)?,
                length: row.get(1)?,
                model_count: row.get(2)?,
                tool_capable_count: row.get(3)?,
            })
        })
        .ok()?;
    rows.collect::<rusqlite::Result<Vec<_>>>().ok()
}

/// Whether rows already carry the catalog — the import's "rows win"
/// check. A store that cannot answer counts as empty.
pub(crate) fn rows_present(data_dir: &Path) -> bool {
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_dir) else {
        return false;
    };
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM openbutler_catalog", [], |row| {
            row.get(0)
        })
        .unwrap_or(0);
    count > 0
}

/// The one-shot legacy import's write half: when the store is still
/// empty the rows and the freshness stamp land in one transaction (and
/// the store is created if this is what needs it). `true` means the
/// rows are now real — the caller retires the document.
pub(crate) fn ensure_import(data_dir: &Path, rows: &[CatalogRow], fetched_at: &str) -> bool {
    let Ok(connection) = crate::ledger::open_writable(data_dir) else {
        return false;
    };
    let Ok(count) = connection.query_row("SELECT COUNT(*) FROM openbutler_catalog", [], |row| {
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
    for row in rows {
        if insert_row(&transaction, row).is_err() {
            return false;
        }
    }
    if stamp_fetched_at(&transaction, fetched_at).is_err() {
        return false;
    }
    transaction.commit().is_ok()
}

fn insert_row(transaction: &rusqlite::Transaction, row: &CatalogRow) -> rusqlite::Result<()> {
    transaction.execute(
        "INSERT INTO openbutler_catalog
         (provider_id, line, model_count, tool_capable_count)
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            row.provider_id,
            row.line,
            row.model_count,
            row.tool_capable_count,
        ],
    )?;
    Ok(())
}

fn stamp_fetched_at(transaction: &rusqlite::Transaction, fetched_at: &str) -> rusqlite::Result<()> {
    transaction.execute(
        "INSERT INTO openbutler_state (key, value) VALUES ('catalog.fetched_at', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [fetched_at],
    )?;
    Ok(())
}

/// The publish: rows replace rows inside one transaction and the
/// freshness stamp lands with them, so a reader sees either the previous
/// fetch or this one — never a mixture.
pub(crate) fn publish(
    data_dir: &Path,
    rows: &[CatalogRow],
    fetched_at: &str,
) -> Result<(), String> {
    let connection = crate::ledger::open_writable(data_dir)
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    transaction
        .execute("DELETE FROM openbutler_catalog", [])
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    for row in rows {
        insert_row(&transaction, row)
            .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    }
    stamp_fetched_at(&transaction, fetched_at)
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    transaction
        .commit()
        .map_err(|error| format!("cannot publish the catalog: {error}"))
}
