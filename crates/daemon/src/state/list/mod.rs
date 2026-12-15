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
    logger: &crate::logging::Logger,
) -> Result<Vec<SessionSummary>, StateError> {
    for id in directory_ids(data_root)? {
        let legacy = super::paths::session_directory(data_root, &id)?.join(format!("{id}.json"));
        if legacy.is_file() {
            // One-shot: a document beside an imported store retires, a
            // malformed one quarantines — both leave the listing on rows.
            if load_session(data_root, &id).is_none() {
                logger.error(
                    "store.legacy_import_failed",
                    serde_json::json!({"session": id})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
            }
        }
    }
    let rows = crate::store::sessions::list_rows(data_root)
        .map_err(|error| StateError::Io(std::io::Error::other(error)))?;
    let mut sessions = Vec::new();
    for row in rows {
        if row.id == CUSTODIAN_SESSION_ID || !row.has_user {
            continue;
        }
        // A session rooted in the state set never reaches the picker,
        // whatever the filter asks for (spec: self-protected
        // enforcement point 5).
        if let Some(root) = row.workspace_root.as_deref()
            && crate::self_protected::is_state_path_in(data_root, Path::new(root))
        {
            continue;
        }
        let summary = SessionSummary {
            running: None,
            project: row
                .project_json
                .and_then(|json| serde_json::from_str(&json).ok()),
            id: row.id,
            title: row.title,
            preview: row.preview,
            updated_at: iso_ms(row.updated_at_ms),
            last_activity_at: row.last_activity_at_ms.map(iso_ms),
            provider_id: row.provider_id,
            model_id: row.model_id,
            workspace_root: row.workspace_root,
        };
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
