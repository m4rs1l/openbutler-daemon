//! The derived search index: one engine, a spec per source kind.
//!
//! A source is a file whose contents can be rebuilt from disk, so the index
//! never owns truth: `index_sources` records the file's modification time
//! and size, `index_chunks` holds the searchable pieces, and the FTS5 table
//! is the inverted index over their text. A source that has not changed is
//! never re-read; a changed source replaces its rows; a vanished source
//! loses them.
//!
//! The first spec is `sessions` (transcript entries). `memory` will reuse
//! the same tables, the same sync and the same query path with a different
//! source; nothing in this module is session-specific except the chunker.
//!
//! Sources: legacy `src/session-index.ts` (read 2026-11-28) for the
//! `(mtime, size)` incrementality, bm25 ordering and the snippet;
//! `src/relevance-gate.ts` for `tokenizeTerms`. The query is not the source's:
//! a plain OR of prefixes buried the right row under filler words (measured
//! 2026-11-28), so it became frequency-filtered keywords in three tiers.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use openbutler_protocol::entry::SessionEntry;
use regex::Regex;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::ledger;
use crate::state;

/// The spec name of the session transcript index.
pub const SESSIONS_SPEC: &str = "sessions";
/// One indexed piece never exceeds this many characters; a long entry is
/// split so ranking and snippets stay local to the matching paragraph.
const CHUNK_CHARS: usize = 1_500;
/// Tool output is capped before chunking: a single 100 MB command dump must
/// not dominate the index.
const MAX_OUTPUT_CHARS: usize = 4_000;
/// The tool's own bounds.
pub const MAX_LIMIT: i64 = 50;
pub const DEFAULT_LIMIT: i64 = 8;

/// Why the index could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Ledger(#[from] crate::ledger::LedgerError),
    #[error("{0}")]
    Refusal(String),
}

/// How much the index covers.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    pub sessions: i64,
    pub entries: i64,
}

/// One search request, already validated by the tool.
#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub limit: i64,
    pub offset: i64,
    pub include_outputs: bool,
}

/// What a search found.
#[derive(Debug)]
pub struct SearchResult {
    pub total: i64,
    pub matches: Vec<Value>,
    /// The keywords that were actually searched, in the order given.
    pub terms: Vec<String>,
    /// The keywords the frequency check threw away.
    pub dropped: Vec<String>,
    /// A tier filled its raw fetch bound: `total` is a floor, not a count.
    pub truncated: bool,
    pub counts: Counts,
}

/// Brings the session index in line with the files on disk and returns the
/// counts. Cheap when nothing changed: only a `stat` per session.
pub fn ensure_indexed(data_dir: &Path) -> Result<Counts, IndexError> {
    // The hot path is read-only: one `stat` per session and one row lookup.
    // A writable open is taken only when something actually changed - a
    // writable connection on a hundred-thousand-row database costs about two
    // hundred milliseconds, while the read-only check costs a few.
    if let Some(reader) = ledger::open_readonly(data_dir)?
        && let Some(plan) = plan_changes(data_dir, &reader)?
        && plan.changed.is_empty()
        && plan.stale.is_empty()
    {
        return counts(&reader);
    }
    sync_writable(data_dir)
}

/// What a sync would have to do.
struct Plan {
    changed: Vec<(String, std::path::PathBuf, i64, i64)>,
    stale: Vec<String>,
}

/// Compares the session files with the recorded `(mtime, size)`; `None` when
/// the database has no index tables yet, which sends the caller to the
/// writable path that creates them.
fn plan_changes(
    data_dir: &Path,
    connection: &rusqlite::Connection,
) -> Result<Option<Plan>, IndexError> {
    let table: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'index_sources'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.is_none() {
        return Ok(None);
    }
    let directory = state::sessions_directory(data_dir);
    let mut present: HashSet<String> = HashSet::new();
    let mut changed = Vec::new();
    let Ok(entries) = fs::read_dir(&directory) else {
        return Ok(Some(Plan {
            changed,
            stale: Vec::new(),
        }));
    };
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if !state::is_session_id(&id) {
            continue;
        }
        let path = entry.path().join(format!("{id}.json"));
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let mtime_ms = metadata
            .modified()
            .ok()
            .and_then(|stamp| stamp.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        let size_bytes = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        present.insert(id.clone());
        let known: Option<(i64, i64)> = connection
            .query_row(
                "SELECT mtime_ms, size_bytes FROM index_sources WHERE spec = ?1 AND source_id = ?2",
                params![SESSIONS_SPEC, id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if known != Some((mtime_ms, size_bytes)) {
            changed.push((id, path, mtime_ms, size_bytes));
        }
    }
    let stale: Vec<String> = {
        let mut statement =
            connection.prepare("SELECT source_id FROM index_sources WHERE spec = ?1")?;
        let rows = statement.query_map(params![SESSIONS_SPEC], |row| row.get::<_, String>(0))?;
        rows.filter_map(Result::ok)
            .filter(|id| !present.contains(id))
            .collect()
    };
    Ok(Some(Plan { changed, stale }))
}

/// The slow path: open for writing (creating and migrating when needed),
/// re-plan against the fresh connection, and apply. Re-planning keeps the
/// decision in one place even if a file changed between the two opens.
fn sync_writable(data_dir: &Path) -> Result<Counts, IndexError> {
    let mut connection = ledger::open_writable(data_dir)?;
    let Some(plan) = plan_changes(data_dir, &connection)? else {
        return counts(&connection);
    };
    for (id, path, mtime_ms, size_bytes) in &plan.changed {
        index_session(&mut connection, path, id, *mtime_ms, *size_bytes)?;
    }
    for id in &plan.stale {
        delete_source(&mut connection, id)?;
    }
    counts(&connection)
}
fn counts(connection: &rusqlite::Connection) -> Result<Counts, IndexError> {
    let sessions: i64 = connection.query_row(
        "SELECT COUNT(*) FROM index_sources WHERE spec = ?1",
        params![SESSIONS_SPEC],
        |row| row.get(0),
    )?;
    let entries: i64 = connection.query_row(
        "SELECT COUNT(*) FROM index_chunks WHERE spec = ?1",
        params![SESSIONS_SPEC],
        |row| row.get(0),
    )?;
    Ok(Counts { sessions, entries })
}

fn delete_source(connection: &mut rusqlite::Connection, id: &str) -> Result<(), IndexError> {
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM index_chunks_fts WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_chunks WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_sources WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Records a source whose record could not be read, so the next sync skips
/// it instead of paying the parse again.
fn record_unreadable(
    connection: &mut rusqlite::Connection,
    id: &str,
    mtime_ms: i64,
    size_bytes: i64,
) -> Result<(), IndexError> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM index_chunks_fts WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_chunks WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "INSERT INTO index_sources
            (spec, source_id, title, workspace_root, updated_at, mtime_ms, size_bytes, indexed_at)
         VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?4)
         ON CONFLICT(spec, source_id) DO UPDATE SET
            title = excluded.title,
            workspace_root = NULL,
            updated_at = excluded.updated_at,
            mtime_ms = excluded.mtime_ms,
            size_bytes = excluded.size_bytes,
            indexed_at = excluded.indexed_at",
        params![SESSIONS_SPEC, id, "(unreadable)", now, mtime_ms, size_bytes],
    )?;
    transaction.commit()?;
    Ok(())
}
fn index_session(
    connection: &mut rusqlite::Connection,
    path: &Path,
    id: &str,
    mtime_ms: i64,
    size_bytes: i64,
) -> Result<(), IndexError> {
    // Streaming keeps memory flat whatever the size, so it is the default.
    // A record it cannot parse - a legacy cut mid-character leaves a lone
    // surrogate, which only the whole text can repair - falls back to the
    // whole read, bounded by the read cap.
    if index_streamed(connection, path, id, mtime_ms, size_bytes)? {
        return Ok(());
    }
    if size_bytes <= crate::state::FULL_READ_LIMIT_BYTES as i64
        && index_whole(connection, path, id, mtime_ms, size_bytes)?
    {
        return Ok(());
    }
    record_unreadable(connection, id, mtime_ms, size_bytes)
}

/// Streams one record into the index. `false` means it could not be read
/// that way; the rows are rolled back, so the caller may try another path.
fn index_streamed(
    connection: &mut rusqlite::Connection,
    path: &Path,
    id: &str,
    mtime_ms: i64,
    size_bytes: i64,
) -> Result<bool, IndexError> {
    let transaction = connection.transaction()?;
    clear_source(&transaction, id)?;
    let mut display = 0i64;
    let mut failure: Option<IndexError> = None;
    let mut header: Option<(String, Option<String>, String)> = None;
    let read = {
        let mut on_meta = |meta: &openbutler_protocol::session::SessionMeta| {
            header = Some((
                meta.title.clone(),
                meta.workspace_root.clone(),
                meta.updated_at.clone(),
            ));
        };
        let mut on_entry = |entry: &SessionEntry| {
            if failure.is_some() {
                return;
            }
            if let Err(error) = write_entry(&transaction, id, entry, &mut display) {
                failure = Some(error);
            }
        };
        state::stream_session_record(path, id, &mut on_meta, &mut on_entry)
    };
    let Some((title, workspace_root, updated_at)) = header.take() else {
        return Ok(false);
    };
    if read.is_none() || failure.is_some() {
        return Ok(false);
    }
    write_source(
        &transaction,
        id,
        &title,
        workspace_root.as_deref(),
        &updated_at,
        mtime_ms,
        size_bytes,
    )?;
    transaction.commit()?;
    Ok(true)
}

/// Reads one record whole and repairs what the stream cannot. `false` means
/// it is unreadable by this path too.
fn index_whole(
    connection: &mut rusqlite::Connection,
    path: &Path,
    id: &str,
    mtime_ms: i64,
    size_bytes: i64,
) -> Result<bool, IndexError> {
    let Some(record) = state::read_session_record(path, id) else {
        return Ok(false);
    };
    let transaction = connection.transaction()?;
    clear_source(&transaction, id)?;
    let mut display = 0i64;
    for entry in &record.entries {
        write_entry(&transaction, id, entry, &mut display)?;
    }
    write_source(
        &transaction,
        id,
        &record.meta.title,
        record.meta.workspace_root.as_deref(),
        &record.meta.updated_at,
        mtime_ms,
        size_bytes,
    )?;
    transaction.commit()?;
    Ok(true)
}

/// Rewrites the source row: what the record says about itself plus the
/// `(mtime, size)` the sync compares next time.
fn write_source(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    title: &str,
    workspace_root: Option<&str>,
    updated_at: &str,
    mtime_ms: i64,
    size_bytes: i64,
) -> Result<(), IndexError> {
    transaction.execute(
        "INSERT INTO index_sources
            (spec, source_id, title, workspace_root, updated_at, mtime_ms, size_bytes, indexed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(spec, source_id) DO UPDATE SET
            title = excluded.title,
            workspace_root = excluded.workspace_root,
            updated_at = excluded.updated_at,
            mtime_ms = excluded.mtime_ms,
            size_bytes = excluded.size_bytes,
            indexed_at = excluded.indexed_at",
        params![
            SESSIONS_SPEC,
            id,
            title,
            workspace_root,
            updated_at,
            mtime_ms,
            size_bytes,
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        ],
    )?;
    Ok(())
}

/// Removes every indexed chunk of one source, leaving its row for the
/// caller to rewrite.
fn clear_source(transaction: &rusqlite::Transaction<'_>, id: &str) -> Result<(), IndexError> {
    transaction.execute(
        "DELETE FROM index_chunks_fts WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    transaction.execute(
        "DELETE FROM index_chunks WHERE spec = ?1 AND source_id = ?2",
        params![SESSIONS_SPEC, id],
    )?;
    Ok(())
}

/// Chunks one display entry into the index. Reasoning is not displayed, so
/// it is not numbered either: a hit's `entry` must open in session_read.
fn write_entry(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    entry: &SessionEntry,
    display: &mut i64,
) -> Result<(), IndexError> {
    if matches!(entry, SessionEntry::Reasoning { .. }) {
        return Ok(());
    }
    *display += 1;
    let mut ordinal = 0i64;
    for (kind, text) in entry_chunks(entry) {
        for piece in split_chunks(&text) {
            let mut hasher = Sha256::new();
            hasher.update(piece.as_bytes());
            let text_sha = hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            transaction.execute(
                "INSERT INTO index_chunks (spec, source_id, entry, chunk, kind, text, text_sha)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![SESSIONS_SPEC, id, *display, ordinal, kind, piece, text_sha],
            )?;
            let rowid = transaction.last_insert_rowid();
            transaction.execute(
                "INSERT INTO index_chunks_fts (rowid, text, spec, source_id, entry, chunk)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![rowid, piece, SESSIONS_SPEC, id, *display, ordinal],
            )?;
            ordinal += 1;
        }
    }
    Ok(())
}

/// The searchable pieces of one display entry: a command and its output are
/// separate pieces, so a hit names the one that matched.
fn entry_chunks(entry: &SessionEntry) -> Vec<(&'static str, String)> {
    match entry {
        SessionEntry::User { text, .. } => vec![("user", text.clone())],
        SessionEntry::Assistant { text, .. } => vec![("assistant", text.clone())],
        SessionEntry::Notice { text, .. } => vec![("notice", text.clone())],
        SessionEntry::Divider { text, .. } => {
            vec![("divider", text.clone().unwrap_or_else(|| "Turn".to_owned()))]
        }
        SessionEntry::Compaction { .. } => Vec::new(),
        SessionEntry::Tool {
            command,
            input,
            result,
            tool,
            ..
        } => {
            let command_text = command.clone().unwrap_or_else(|| {
                let name = tool.clone().unwrap_or_else(|| "tool".to_owned());
                match input {
                    Some(input) => format!("{name} {}", Value::Object(input.clone())),
                    None => name,
                }
            });
            let output = crate::state::slice_chars(result, MAX_OUTPUT_CHARS);
            vec![("command", command_text), ("output", output)]
        }
        // Reasoning is filtered before this point; the arm keeps the match
        // total.
        SessionEntry::Reasoning { text, .. } => vec![("reasoning", text.clone())],
    }
}

/// Splits a long text into pieces no longer than `CHUNK_CHARS`, preferring a
/// line break near the limit so a snippet rarely starts mid-line.
fn split_chunks(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        if rest.chars().count() <= CHUNK_CHARS {
            pieces.push(rest.to_owned());
            break;
        }
        let cut_char = rest
            .char_indices()
            .nth(CHUNK_CHARS)
            .map(|(byte, _)| byte)
            .unwrap_or(rest.len());
        let window = &rest[..cut_char];
        let cut = window
            .rfind('\n')
            .filter(|index| *index > 0)
            .unwrap_or(cut_char);
        let piece = rest[..cut].trim_end();
        if !piece.is_empty() {
            pieces.push(piece.to_owned());
        }
        rest = rest[cut..].trim_start();
    }
    pieces
}

/// `tokenizeTerms`: lowercase, runs of two or more letters/digits, deduped.
/// No stopword list - the source had none, and bm25 already discounts the
/// words that appear everywhere.
fn tokenize(query: &str) -> Vec<String> {
    static TOKEN: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(regex) = TOKEN
        .get_or_init(|| Regex::new(r"[\p{L}\p{N}_-]{2,}").ok())
        .as_ref()
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    regex
        .find_iter(&query.to_lowercase())
        .map(|hit| hit.as_str().to_owned())
        .filter(|token| seen.insert(token.clone()))
        .collect()
}

/// How rare a keyword has to be to survive: a term is dropped only when it
/// appears in more than a twentieth of the chunks *and* in more than
/// `COMMON_FLOOR` of them. The floor keeps a small corpus (a handful of
/// fixture files, a fresh install) from filtering every keyword it has.
const COMMON_FLOOR: i64 = 50;
/// Roots shorter than this are matched whole: a two-letter prefix would match
/// half the vocabulary.
const PREFIX_MIN: usize = 4;
/// At most this many chunks of one session come back, so one long chat cannot
/// fill the page and hide every other session.
const SESSION_HITS: usize = 2;
/// How many raw rows one tier may fetch before the per-session cap is applied.
const RAW_MAX: i64 = 500;

/// One chunk that matched, before the per-session cap and pagination.
struct Hit {
    session_id: String,
    entry: i64,
    kind: String,
    snippet: String,
    score: f64,
    title: String,
    workspace_root: Option<String>,
    updated_at: String,
    tier: &'static str,
}

impl Hit {
    fn to_json(&self) -> Value {
        json!({
            "sessionId": self.session_id,
            "entry": self.entry,
            "kind": self.kind,
            "snippet": self.snippet,
            "score": self.score,
            "tier": self.tier,
            "title": self.title,
            "workspaceRoot": self.workspace_root,
            "updatedAt": self.updated_at,
        })
    }
}

/// The exact-phrase tier: the words the caller typed, next to each other.
/// `None` for a single word, where it would repeat the strict tier.
pub fn phrase_query(tokens: &[String]) -> Option<String> {
    if tokens.len() < 2 {
        return None;
    }
    Some(format!(
        "\"{}\"",
        tokens
            .iter()
            .map(|token| token.replace('"', "\"\""))
            .collect::<Vec<_>>()
            .join(" ")
    ))
}

/// One keyword as FTS5 sees it: a prefix for a root of `PREFIX_MIN` or more
/// letters, a whole word otherwise.
fn term_clause(token: &str) -> String {
    let escaped = token.replace('"', "\"\"");
    if token.chars().count() >= PREFIX_MIN {
        format!("\"{escaped}\"*")
    } else {
        format!("\"{escaped}\"")
    }
}

/// The strict tier: every keyword must appear. A keyword that is absent
/// empties this tier, which is exactly what sends the search to the relaxed
/// tier instead of silently dropping the good rows.
pub fn strict_query(tokens: &[String]) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    Some(
        tokens
            .iter()
            .map(|token| term_clause(token))
            .collect::<Vec<_>>()
            .join(" AND "),
    )
}

/// The relaxed tier: any keyword may appear. bm25 still ranks a row that
/// matched more, or rarer, keywords higher.
pub fn relaxed_query(tokens: &[String]) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    Some(
        tokens
            .iter()
            .map(|token| term_clause(token))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

/// How many chunks hold the term, counted no further than the point where the
/// answer stops changing the decision (`COMMON_FLOOR` + 1).
fn document_frequency(connection: &rusqlite::Connection, term: &str) -> Result<i64, IndexError> {
    let query = format!("\"{}\"", term.replace('"', "\"\""));
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM (
             SELECT 1 FROM index_chunks_fts
             WHERE index_chunks_fts MATCH ?1 AND spec = ?2
             LIMIT ?3
         )",
        params![query, SESSIONS_SPEC, COMMON_FLOOR + 1],
        |row| row.get(0),
    )?;
    Ok(count)
}

/// The keywords a search will actually use, and the ones it threw away.
#[derive(Debug, Clone)]
pub struct QueryPlan {
    pub phrase: Option<String>,
    pub strict: Option<String>,
    pub relaxed: Option<String>,
    pub terms: Vec<String>,
    pub dropped: Vec<String>,
}

/// Drops the keywords that appear all over the corpus: they cannot tell one
/// chunk from another, and under OR they bury the rows that can. When every
/// keyword is that common, the two rarest survive so the search still runs.
fn plan_query(
    connection: &rusqlite::Connection,
    chunks: i64,
    tokens: &[String],
) -> Result<QueryPlan, IndexError> {
    let mut frequencies = Vec::with_capacity(tokens.len());
    for token in tokens {
        frequencies.push(document_frequency(connection, token)?);
    }
    let mut keep: Vec<bool> = frequencies
        .iter()
        .map(|count| !(*count > COMMON_FLOOR && count.saturating_mul(20) > chunks))
        .collect();
    if !keep.iter().any(|flag| *flag) {
        let mut order: Vec<usize> = (0..tokens.len()).collect();
        order.sort_by_key(|index| frequencies[*index]);
        for index in order.into_iter().take(2) {
            keep[index] = true;
        }
    }
    let terms: Vec<String> = tokens
        .iter()
        .zip(&keep)
        .filter(|(_, flag)| **flag)
        .map(|(token, _)| token.clone())
        .collect();
    let dropped: Vec<String> = tokens
        .iter()
        .zip(&keep)
        .filter(|(_, flag)| !**flag)
        .map(|(token, _)| token.clone())
        .collect();
    // One keyword left: strict and relaxed are the same query, so only one of
    // them is kept.
    let relaxed = if terms.len() >= 2 {
        relaxed_query(&terms)
    } else {
        None
    };
    Ok(QueryPlan {
        phrase: phrase_query(tokens),
        strict: strict_query(&terms),
        relaxed,
        terms,
        dropped,
    })
}

/// The rows a page would show right now: tier order first (the caller pushes
/// tiers in order), bm25 inside a tier, and no more than `SESSION_HITS` from
/// any one session.
fn into_page(hits: &[Hit]) -> Vec<&Hit> {
    let mut per_session: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut page = Vec::new();
    for hit in hits {
        let seen = per_session.entry(hit.session_id.as_str()).or_insert(0);
        if *seen >= SESSION_HITS {
            continue;
        }
        *seen += 1;
        page.push(hit);
    }
    page
}

/// Runs one tier and returns its rows, best first.
fn run_tier(
    connection: &rusqlite::Connection,
    query: &str,
    include_outputs: bool,
    raw: i64,
) -> Result<Vec<Hit>, IndexError> {
    let include = if include_outputs { 1i64 } else { 0i64 };
    let mut statement = connection.prepare(
        "SELECT c.source_id, c.entry, c.kind,
                snippet(index_chunks_fts, 0, '[', ']', '…', 12) AS snippet,
                bm25(index_chunks_fts) AS score,
                s.title, s.workspace_root, s.updated_at
         FROM index_chunks_fts
         JOIN index_chunks c ON c.rowid = index_chunks_fts.rowid
         JOIN index_sources s ON s.spec = c.spec AND s.source_id = c.source_id
         WHERE index_chunks_fts MATCH ?1
           AND c.spec = ?2
           AND (?3 = 1 OR c.kind <> 'output')
         ORDER BY bm25(index_chunks_fts)
         LIMIT ?4",
    )?;
    let rows = statement.query_map(params![query, SESSIONS_SPEC, include, raw], |row| {
        Ok(Hit {
            session_id: row.get(0)?,
            entry: row.get(1)?,
            kind: row.get(2)?,
            snippet: row.get(3)?,
            score: -row.get::<_, f64>(4)?,
            title: row.get(5)?,
            workspace_root: row.get(6)?,
            updated_at: row.get(7)?,
            tier: "relaxed",
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// Runs one search. The index is brought up to date first, so a caller never
/// has to remember to sync.
///
/// Tiers run best first and stop once the page is full: the exact phrase the
/// caller typed, then every keyword, then any keyword. A tier that cannot
/// fill the page is followed by the next one, so one coincidental phrase hit
/// cannot hide the rows the strict tier would have found. A row that appears
/// in more than one tier is returned once, at the best tier it matched.
pub fn search(data_dir: &Path, request: &SearchRequest) -> Result<SearchResult, IndexError> {
    let counts = ensure_indexed(data_dir)?;
    let tokens = tokenize(&request.query);
    if tokens.is_empty() {
        return Ok(SearchResult {
            total: 0,
            matches: Vec::new(),
            terms: Vec::new(),
            dropped: Vec::new(),
            truncated: false,
            counts,
        });
    }
    let Some(connection) = ledger::open_readonly(data_dir)? else {
        return Err(IndexError::Refusal(
            "The index is not available yet.".to_owned(),
        ));
    };
    let plan = plan_query(&connection, counts.entries, &tokens)?;
    let needed = request.offset.saturating_add(request.limit);
    let raw = needed.saturating_mul(8).clamp(request.limit, RAW_MAX);
    let mut hits: Vec<Hit> = Vec::new();
    let mut seen: HashSet<(String, i64)> = HashSet::new();
    let mut truncated = false;
    let mut tiers: Vec<(&'static str, String)> = Vec::new();
    if let Some(query) = plan.phrase.clone() {
        tiers.push(("phrase", query));
    }
    if let Some(query) = plan.strict.clone() {
        tiers.push(("strict", query));
    }
    if let Some(query) = plan.relaxed.clone() {
        tiers.push(("relaxed", query));
    }
    for (tier, query) in tiers {
        if into_page(&hits).len() as i64 >= needed {
            break;
        }
        let fetched = run_tier(&connection, &query, request.include_outputs, raw)?;
        if fetched.len() as i64 >= raw {
            truncated = true;
        }
        for mut hit in fetched {
            if seen.insert((hit.session_id.clone(), hit.entry)) {
                hit.tier = tier;
                hits.push(hit);
            }
        }
    }
    let page = into_page(&hits);
    let total = page.len() as i64;
    let matches: Vec<Value> = page
        .into_iter()
        .skip(request.offset as usize)
        .take(request.limit as usize)
        .map(Hit::to_json)
        .collect();
    Ok(SearchResult {
        total,
        matches,
        terms: plan.terms,
        dropped: plan.dropped,
        truncated,
        counts,
    })
}
