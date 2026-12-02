//! The store: revision-aware reads over the published catalog, one provider
//! line at a time, with a memo that follows cross-process replacements.
//!
//! The file's first line is the header (fetch time plus every provider's byte
//! range and counts); a run reads that line once per disk revision and then
//! only the provider lines it is asked about.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::Serialize;
use serde_json::Value;

use super::{
    CATALOG_FILE, CATALOG_FORMAT_VERSION, CatalogEntry, CatalogIndex, CatalogProvider,
    MAX_PROVIDER_LINE_BYTES, Transport, model_id_candidates,
};

/// A header is a few hundred bytes per provider; anything far past that is
/// not a header this build wrote.
const MAX_HEADER_BYTES: usize = 8 * 1024 * 1024;

/// One row of the setup picker: what a provider list needs without reading
/// a whole provider line into the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRow {
    pub id: String,
    pub name: String,
    pub models: u64,
    pub npm: Option<String>,
}

/// One provider plus its index facts — the listing shape the source
/// returns (`{id, ...entry}`).
#[derive(Debug, Clone, Serialize)]
pub struct ProviderSummary {
    pub id: String,
    #[serde(flatten)]
    pub entry: CatalogEntry,
}

pub(crate) struct Inner {
    pub(crate) data_dir: PathBuf,
    pub(crate) index: Option<CatalogIndex>,
    pub(crate) disk_revision: String,
    /// Providers read during this run, so a second lookup costs nothing;
    /// misses are memoised too (an id the catalog does not carry stays
    /// unknown, not retried).
    pub(crate) loaded: HashMap<String, Option<CatalogProvider>>,
    pub(crate) retry_after_ms: i64,
    /// The derived view under the revisions it was built for (owner
    /// design: the hot-path copy follows catalog × settings revisions).
    pub(crate) view_cache: Option<super::view::CachedView>,
}

/// The catalog for one data directory: disk-only reads, one injected
/// transport for refreshes.
pub struct CatalogStore {
    pub(crate) inner: Mutex<Inner>,
    pub(crate) transport: std::sync::Arc<dyn Transport>,
    pub(crate) fetch_gate: tokio::sync::Mutex<()>,
}

impl CatalogStore {
    /// Opens the store over `data_dir`'s published catalog (read lazily on
    /// first access, exactly like the source's first `currentIndex()`).
    pub fn with_transport(data_dir: &Path, transport: std::sync::Arc<dyn Transport>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                data_dir: data_dir.to_owned(),
                index: None,
                disk_revision: String::new(),
                loaded: HashMap::new(),
                retry_after_ms: 0,
                view_cache: None,
            }),
            transport,
            fetch_gate: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) fn with_state<R>(&self, work: impl FnOnce(&mut Inner) -> R) -> R {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        work(&mut inner)
    }

    /// One provider, read on demand and then remembered for the rest of
    /// the run. Never hits the network: an id the header does not carry is
    /// "not known", not "no".
    pub fn get_provider(&self, provider_id: &str) -> Option<CatalogProvider> {
        self.with_state(|inner| ensured_provider(inner, provider_id))
    }

    /// Ids of every provider in the cached catalog, from the header alone.
    pub fn list_provider_ids(&self) -> Vec<String> {
        self.with_state(|inner| {
            refresh_if_changed(inner);
            inner
                .index
                .as_ref()
                .map(|index| index.entries.keys().cloned().collect())
                .unwrap_or_default()
        })
    }

    /// Per-provider facts held in the header, so listing needs no provider
    /// read (source: `listProviderSummaries`).
    pub fn list_provider_summaries(&self) -> Vec<ProviderSummary> {
        self.with_state(|inner| {
            refresh_if_changed(inner);
            let Some(index) = &inner.index else {
                return Vec::new();
            };
            index
                .entries
                .iter()
                .map(|(id, entry)| ProviderSummary {
                    id: id.clone(),
                    entry: entry.clone(),
                })
                .collect()
        })
    }

    /// The picker's listing: id, display name, model count and the package
    /// that speaks the provider. Names and packages live in the provider
    /// lines, so this reads each line once — it is the setup screen, not a
    /// hot path, and the index alone carries neither.
    pub fn list_provider_rows(&self) -> Vec<ProviderRow> {
        self.with_state(|inner| {
            refresh_if_changed(inner);
            let Some(index) = &inner.index else {
                return Vec::new();
            };
            let mut rows = Vec::with_capacity(index.entries.len());
            for (id, entry) in &index.entries {
                let provider = provider_from_store(inner, id);
                let name = provider
                    .as_ref()
                    .and_then(|provider| provider.name.clone())
                    .unwrap_or_else(|| id.clone());
                let npm = provider.and_then(|provider| provider.npm);
                rows.push(ProviderRow {
                    id: id.clone(),
                    name,
                    models: entry.model_count,
                    npm,
                });
            }
            rows
        })
    }

    /// One model of one provider, resolved through the candidate
    /// spellings (gateway aliases).
    pub fn get_model(&self, provider_id: &str, model_id: &str) -> Option<super::CatalogModel> {
        self.with_state(|inner| {
            let provider = ensured_provider(inner, provider_id)?;
            model_id_candidates(model_id)
                .into_iter()
                .find_map(|candidate| provider.models.get(&candidate).cloned())
        })
    }

    /// Token price for a model, or `None` when the catalog has no price.
    pub fn get_token_price(&self, provider_id: &str, model_id: &str) -> Option<super::CatalogCost> {
        self.get_model(provider_id, model_id)?.cost
    }

    /// Whether a published catalog is in hand. A count taken with no catalog
    /// is zero, and zero reads as "nothing usable" — a different and wrong
    /// claim from "we do not know yet" (source: `isCatalogLoaded`).
    pub fn is_loaded(&self) -> bool {
        self.with_state(|inner| {
            refresh_if_changed(inner);
            inner.index.is_some()
        })
    }

    /// Tracks disk replacements across processes, including cached misses
    /// (source: `getCatalogRevision`).
    pub fn revision(&self) -> String {
        self.with_state(|inner| {
            refresh_if_changed(inner);
            inner.disk_revision.clone()
        })
    }

    /// Total bytes the catalog occupies in the store.
    pub fn size_on_disk(&self) -> u64 {
        self.with_state(|inner| {
            refresh_if_changed(inner);
            if inner.index.is_none() {
                return 0;
            }
            let Ok(Some(connection)) = crate::ledger::open_readonly(&inner.data_dir) else {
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
        })
    }

    /// The index as it stands on disk right now (refreshing first); the
    /// fetch flow installs its own result without re-reading.
    pub(crate) fn cached_index(&self) -> Option<CatalogIndex> {
        self.with_state(|inner| {
            refresh_if_changed(inner);
            inner.index.clone()
        })
    }
}

/// The memo path: refresh, hit, read, remember (misses included).
pub(crate) fn ensured_provider(inner: &mut Inner, provider_id: &str) -> Option<CatalogProvider> {
    refresh_if_changed(inner);
    if let Some(hit) = inner.loaded.get(provider_id) {
        return hit.clone();
    }
    let found = provider_from_store(inner, provider_id);
    inner.loaded.insert(provider_id.to_owned(), found.clone());
    found
}

/// A stored line for `provider_id`, verified the way the byte reader
/// verified its slot: the line must parse as an object and carry the id
/// it is filed under.
fn provider_from_store(inner: &Inner, provider_id: &str) -> Option<CatalogProvider> {
    inner.index.as_ref()?;
    let Ok(Some(connection)) = crate::ledger::open_readonly(&inner.data_dir) else {
        return None;
    };
    let line: String = connection
        .query_row(
            "SELECT line FROM openbutler_catalog WHERE provider_id = ?1",
            [provider_id],
            |row| row.get(0),
        )
        .ok()?;
    if line.len() > MAX_PROVIDER_LINE_BYTES as usize {
        return None;
    }
    let parsed: Value = serde_json::from_str(&line).ok()?;
    if !parsed.is_object() {
        return None;
    }
    let provider: CatalogProvider = serde_json::from_value(parsed).ok()?;
    (provider.id == provider_id).then_some(provider)
}

/// Re-reads the row index when another process replaced the catalog: the
/// store revision moved, so the index and the memo go with it. A legacy
/// `catalog.ndjson` beside an empty store imports once first.
pub(crate) fn refresh_if_changed(inner: &mut Inner) {
    import_legacy_once(&inner.data_dir);
    let Some(revision) = current_revision(&inner.data_dir) else {
        inner.index = None;
        inner.loaded.clear();
        inner.disk_revision = String::new();
        return;
    };
    if revision == inner.disk_revision {
        return;
    }
    let fetched_at = db_revision(&inner.data_dir)
        .map(|(fetched_at, _)| fetched_at)
        .unwrap_or_default();
    inner.index = index_from_rows(&inner.data_dir, fetched_at);
    inner.loaded.clear();
    inner.disk_revision = revision;
}

/// `{fetchedAt}:{row count}` — the freshness stamp and the size together,
/// so any replacement (a fetch or the one-shot legacy import) moves the
/// revision. This is the value `Inner.disk_revision` and the derived
/// view follow; a store without a stamp has no revision at all.
pub(crate) fn current_revision(data_dir: &Path) -> Option<String> {
    db_revision(data_dir).map(|(fetched_at, count)| format!("{fetched_at}:{count}"))
}

/// The two facts every catalog read agrees on: the freshness stamp and
/// the row count. `None` when there is no store yet (reads never create).
fn db_revision(data_dir: &Path) -> Option<(String, i64)> {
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

/// The committed index from the rows: the summary columns become the
/// index facts, and no read walks a byte interior anymore.
fn index_from_rows(data_dir: &Path, fetched_at: String) -> Option<CatalogIndex> {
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
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .ok()?;
    let mut entries = BTreeMap::new();
    for row in rows {
        let (id, length, models, tools) = row.ok()?;
        entries.insert(
            id,
            CatalogEntry {
                offset: 0,
                length: u64::try_from(length).unwrap_or(0),
                model_count: u64::try_from(models).unwrap_or(0),
                tool_capable_count: u64::try_from(tools).unwrap_or(0),
            },
        );
    }
    Some(CatalogIndex {
        fetched_at,
        body_start: 0,
        entries,
    })
}

/// A legacy `catalog.ndjson` imports once on read: the header validates
/// exactly as it always did (version, ranges against the real file), the
/// lines that parse land as rows, and the file retires to
/// `catalog.ndjson.migrated` with its bytes. An unparseable header
/// quarantines to `.corrupt` instead of being trusted or retried
/// forever; a document beside an imported store simply retires (rows
/// win).
fn import_legacy_once(data_dir: &Path) {
    let path = data_dir.join(CATALOG_FILE);
    if !path.is_file() {
        return;
    }
    let Some(legacy) = read_header(data_dir) else {
        let mut aside = path.clone();
        aside.set_extension("corrupt");
        let _ = std::fs::rename(&path, aside);
        return;
    };
    let Ok(connection) = crate::ledger::open_writable(data_dir) else {
        return;
    };
    let Ok(count) = connection.query_row("SELECT COUNT(*) FROM openbutler_catalog", [], |row| {
        row.get::<_, i64>(0)
    }) else {
        return;
    };
    if count == 0 {
        let Ok(transaction) = connection.unchecked_transaction() else {
            return;
        };
        for (id, entry) in &legacy.entries {
            // A line that does not read or parse was unaskable before the
            // import too (per-provider `None`); it stays out of the store
            // rather than failing the whole document.
            let Some(buffer) = legacy_line(data_dir, &legacy, entry) else {
                continue;
            };
            let Ok(parsed) = serde_json::from_slice::<Value>(&buffer) else {
                continue;
            };
            let Ok(provider) = serde_json::from_value::<CatalogProvider>(parsed) else {
                continue;
            };
            if provider.id != *id {
                continue;
            }
            let Ok(line) = serde_json::to_string(&provider) else {
                continue;
            };
            if transaction
                .execute(
                    "INSERT INTO openbutler_catalog
                     (provider_id, line, model_count, tool_capable_count)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![
                        id,
                        line,
                        i64::try_from(entry.model_count).unwrap_or(0),
                        i64::try_from(entry.tool_capable_count).unwrap_or(0),
                    ],
                )
                .is_err()
            {
                return;
            }
        }
        if transaction
            .execute(
                "INSERT INTO openbutler_state (key, value) VALUES ('catalog.fetched_at', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [&legacy.fetched_at],
            )
            .is_err()
        {
            return;
        }
        if transaction.commit().is_err() {
            return;
        }
    }
    let retired = path.with_file_name("catalog.ndjson.migrated");
    let _ = std::fs::remove_file(&retired);
    let _ = std::fs::rename(&path, retired);
}

/// One legacy line by its index slot — the byte reader the import
/// replaces, kept for the one-shot read.
fn legacy_line(data_dir: &Path, index: &CatalogIndex, entry: &CatalogEntry) -> Option<Vec<u8>> {
    const JS_MAX_SAFE: u64 = 9_007_199_254_740_991;
    if entry.offset > JS_MAX_SAFE || entry.length == 0 || entry.length > MAX_PROVIDER_LINE_BYTES {
        return None;
    }
    let mut buffer = vec![0u8; entry.length as usize];
    let mut file = fs::File::open(data_dir.join(CATALOG_FILE)).ok()?;
    file.seek(SeekFrom::Start(index.body_start + entry.offset))
        .ok()?;
    file.read_exact(&mut buffer).ok()?;
    Some(buffer)
}

/// Reads the header line and validates it against the file: a range that
/// does not fit means the catalog is not usable, which is "not yet" — never a
/// guess about its contents.
pub(crate) fn read_header(data_dir: &Path) -> Option<CatalogIndex> {
    let path = data_dir.join(CATALOG_FILE);
    let file = fs::File::open(&path).ok()?;
    let total = file.metadata().ok()?.len();
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).ok()?;
    if line.last() != Some(&b'\n') || line.len() > MAX_HEADER_BYTES {
        return None;
    }
    let body_start = line.len() as u64;
    let header: Value = serde_json::from_slice(&line[..line.len() - 1]).ok()?;
    if header.get("version").and_then(Value::as_u64) != Some(CATALOG_FORMAT_VERSION) {
        return None;
    }
    let entries: BTreeMap<String, CatalogEntry> =
        serde_json::from_value(header.get("providers")?.clone()).ok()?;
    for entry in entries.values() {
        let end = body_start
            .checked_add(entry.offset)?
            .checked_add(entry.length)?;
        if entry.length == 0 || end > total {
            return None;
        }
    }
    Some(CatalogIndex {
        fetched_at: header
            .get("fetchedAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        body_start,
        entries,
    })
}

/// One raw provider entry: the API nests models in an object; the model
/// id is injected from its key (source: `normalizeProvider` — non-object
/// providers and models are skipped, never rejected).
pub(crate) fn normalize_provider(id: &str, raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let mut provider = Value::Object(object.clone());
    let mut models = serde_json::Map::new();
    if let Some(raw_models) = provider.get("models").and_then(Value::as_object) {
        for (model_id, model) in raw_models {
            let Some(model) = model.as_object() else {
                continue;
            };
            let mut model = model.clone();
            model.insert("id".to_owned(), Value::String(model_id.clone()));
            models.insert(model_id.clone(), Value::Object(model));
        }
    }
    provider["models"] = Value::Object(models);
    provider["id"] = Value::String(id.to_owned());
    Some(provider)
}
