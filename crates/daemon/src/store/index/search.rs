//! The query path: tokenize, frequency-filter, three tiers.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use rusqlite::params;
use serde_json::{Value, json};

use super::{IndexError, SESSIONS_SPEC, SearchRequest, SearchResult, ensure_indexed};
use crate::ledger;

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
/// Sessions whose workspace root lands in the state set: indexed like
/// every other row, never returned by a search (spec: self-protected
/// enforcement point 5).
fn state_session_ids(data_dir: &Path) -> Result<HashSet<String>, IndexError> {
    let mut ids = HashSet::new();
    for row in crate::store::sessions::list_rows(data_dir)? {
        if let Some(root) = row.workspace_root.as_deref()
            && crate::self_protected::is_state_path_in(data_dir, Path::new(root))
        {
            ids.insert(row.id);
        }
    }
    Ok(ids)
}

pub fn search(
    data_dir: &Path,
    request: &SearchRequest,
    logger: &crate::logging::Logger,
) -> Result<SearchResult, IndexError> {
    let counts = ensure_indexed(data_dir, logger)?;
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
    // Sessions rooted in the state set are indexed but never returned
    // (spec: self-protected enforcement point 5): the results drop them
    // before the page is built.
    let state_sessions = state_session_ids(data_dir)?;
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
            if state_sessions.contains(&hit.session_id) {
                continue;
            }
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
