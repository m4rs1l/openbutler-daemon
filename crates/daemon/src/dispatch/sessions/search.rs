//! `session.search`: scoped index search over saved transcripts.

use std::path::Path;

use openbutler_protocol::payloads::session::SessionSearchPayload;
use openbutler_protocol::{DaemonRequest, DaemonResponse, SessionSearchAnswer, SessionSearchMatch};
use serde_json::json;

use super::super::{DispatchState, failure, owned_session_ids, success};
use super::lines::session_search_lines;

pub(crate) fn search(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
    logger: &crate::logging::Logger,
) -> DaemonResponse {
    let payload: SessionSearchPayload = match request.parse() {
        Ok(payload) => payload,
        Err(error) => return failure(request, error.to_string()),
    };
    let query = payload.query;
    let limit = payload.limit;
    let offset = payload.offset;
    let include_outputs = payload.include_outputs;
    // Ownership scope on search: a member pulls the whole result
    // window, scopes it against its own ids, and pages the
    // filtered set — so its `total` and offset mean its rows. An
    // admin pages the index directly (None = unrestricted).
    let scope = owned_session_ids(data_dir, state);
    let (page_limit, page_offset) = match scope {
        Some(_) => (crate::index::MAX_LIMIT, 0),
        None => (limit, offset),
    };
    let search = crate::index::SearchRequest {
        query: query.clone(),
        limit: page_limit,
        offset: page_offset,
        include_outputs,
    };
    let started = std::time::Instant::now();
    match crate::index::search(data_dir, &search, logger) {
        Ok(result) => {
            let elapsed_ms = started.elapsed().as_millis();
            let mut matches: Vec<SessionSearchMatch> = result
                .matches
                .iter()
                .filter_map(|row| serde_json::from_value(row.clone()).ok())
                .collect();
            let (total, truncated) = match &scope {
                None => (result.total, result.truncated),
                Some(ids) => {
                    matches.retain(|row| ids.contains(&row.session_id));
                    let total = matches.len() as i64;
                    let truncated = result.truncated || total > offset + limit;
                    matches = matches
                        .into_iter()
                        .skip(offset as usize)
                        .take(limit as usize)
                        .collect();
                    (total, truncated)
                }
            };
            let lines = session_search_lines(
                &query,
                &matches,
                total,
                &result.terms,
                &result.dropped,
                truncated,
                elapsed_ms,
            );
            let answer = SessionSearchAnswer {
                matches,
                total,
                terms: result.terms,
                dropped: result.dropped,
                truncated,
                lines,
            };
            success(
                request,
                serde_json::to_value(answer).unwrap_or_else(|_| json!({})),
            )
        }
        Err(error) => failure(request, error.to_string()),
    }
}
