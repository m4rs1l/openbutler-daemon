//! The picker query: which sessions exist, in which order, for which scope.

use std::fs;
use std::path::Path;

use openbutler_protocol::SessionSummary;

use super::StateError;
use super::paths::{CUSTODIAN_SESSION_ID, is_session_id, same_path, sessions_directory};
use super::record::{iso_ms, load_session};

/// Workspace scoping of the list, the argument triple:
/// no filter / only sessions without a workspace / exact path match.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
/// Which sessions a list read covers.
pub enum WorkspaceFilter {
    /// No scope: every chat in the data directory.
    #[default]
    Any,
    /// The null variant: only sessions that never declared a workspace.
    Rootless,
    /// The string variant: path-equal workspace (case-insensitive on Windows).
    Exactly(String),
}

/// Chats the owner can open: the custodian is excluded, drafts without a
/// user message are excluded, unreadable or identity-mismatched records
/// are skipped one by one so a single damaged session never blocks the
/// picker. Every legacy document still in the directory imports on the
/// way in (one-shot); the listing itself reads the store's own columns.
pub fn list_sessions(
    data_root: &Path,
    filter: &WorkspaceFilter,
) -> Result<Vec<SessionSummary>, StateError> {
    for id in directory_ids(data_root)? {
        let legacy = super::paths::session_directory(data_root, &id)?.join(format!("{id}.json"));
        if legacy.is_file() {
            // One-shot: a document beside an imported store retires, a
            // malformed one quarantines — both leave the listing on rows.
            let _ = load_session(data_root, &id);
        }
    }
    let Ok(Some(connection)) = crate::ledger::open_readonly(data_root) else {
        return Ok(Vec::new());
    };
    let mut statement = connection
        .prepare(
            "SELECT session_id, project_json, title, preview, updated_at_ms,
                    last_activity_at_ms, provider_id, model_id, workspace_root, has_user_message
             FROM openbutler_sessions",
        )
        .map_err(|error| StateError::Io(std::io::Error::other(error)))?;
    let rows = statement
        .query_map([], |row| {
            Ok(SessionSummary {
                running: None,
                project: row
                    .get::<_, Option<String>>(1)?
                    .and_then(|json| serde_json::from_str(&json).ok()),
                id: row.get(0)?,
                title: row.get(2)?,
                preview: row.get(3)?,
                updated_at: iso_ms(row.get::<_, i64>(4)?),
                last_activity_at: row.get::<_, Option<i64>>(5)?.map(iso_ms),
                provider_id: row.get(6)?,
                model_id: row.get(7)?,
                workspace_root: row.get(8)?,
            })
            .map(|summary| (summary, row.get::<_, i64>(9).unwrap_or(0)))
        })
        .map_err(|error| StateError::Io(std::io::Error::other(error)))?;
    let mut sessions = Vec::new();
    for row in rows {
        let (summary, has_user) =
            row.map_err(|error| StateError::Io(std::io::Error::other(error)))?;
        if summary.id == CUSTODIAN_SESSION_ID || has_user == 0 {
            continue;
        }
        if !matches_filter(&summary, filter) {
            continue;
        }
        sessions.push(summary);
    }
    // Newest activity first; ties broken by id ascending.
    sessions.sort_by(|left, right| {
        let left_key = left.last_activity_at.as_deref().unwrap_or(&left.updated_at);
        let right_key = right
            .last_activity_at
            .as_deref()
            .unwrap_or(&right.updated_at);
        right_key.cmp(left_key).then_with(|| left.id.cmp(&right.id))
    });
    Ok(sessions)
}

fn matches_filter(summary: &SessionSummary, filter: &WorkspaceFilter) -> bool {
    match filter {
        WorkspaceFilter::Any => true,
        WorkspaceFilter::Rootless => summary.workspace_root.is_none(),
        WorkspaceFilter::Exactly(target) => summary
            .workspace_root
            .as_deref()
            .is_some_and(|root| same_path(root, target)),
    }
}

/// Session ids under `sessions/`: directory names on the one layout, so a
/// legacy document can find its way into the store. Anything else in the
/// directory is not a session.
fn directory_ids(data_root: &Path) -> Result<Vec<String>, StateError> {
    let sessions_root = sessions_directory(data_root);
    let entries = match fs::read_dir(&sessions_root) {
        Ok(entries) => entries,
        // A missing sessions directory simply has no sessions; anything else
        // is a real failure and must surface.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(StateError::Io(error)),
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| is_session_id(name))
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}
