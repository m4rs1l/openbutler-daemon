//! `session_list` and `session_read`: find saved sessions on this machine
//! and read one transcript window.
//!
//! Sources: legacy `src/tools/session-list.ts` and `session-read.ts` (read
//! 2026-11-28). `session_search` needs the derived search index, which this
//! build does not have yet; `session_new` and `session_message` are
//! custodian-only tools and arrive with the host port that can create a
//! session and deliver into another one.

mod list;
mod read;
mod search;

use std::collections::HashSet;

use crate::tool_runtime::pipeline::ToolCallContext;
use crate::tool_runtime::workspace_scope::WorkspaceScope;

fn read_only_scope(_context: &ToolCallContext) -> WorkspaceScope {
    WorkspaceScope::Workspace
}

/// The session ids this call may reach, from the context's resolved
/// snapshot — the same identity rule the dispatch picker applies,
/// resolved once by the turn loop: an empty account is the machine's
/// own caller (unrestricted), `sessions_unrestricted` marks a
/// `sessions.any` holder, and everyone else reaches only the
/// sessions `session_owners` stamps with its own id — a session
/// nobody owns belongs to nobody, and a store failure answers an
/// empty set (fail closed, never open). The tool path must apply
/// the same rule as the picker: auto-approval by scope must not
/// become a cross-account read. (A remote executor carries no
/// snapshot: the flag stays false there and the owned-id lookup
/// runs against its local store — fail closed.)
fn visible_session_ids(context: &ToolCallContext) -> Option<HashSet<String>> {
    if context.account_id.is_empty() || context.sessions_unrestricted {
        return None;
    }
    Some(
        crate::store::sessions::owned_session_ids(&context.data_dir, &context.account_id)
            .into_iter()
            .collect(),
    )
}

pub use list::create_session_list_tool;
pub use read::{MAX_SESSION_READ_RESULT_CHARS, create_session_read_tool};
pub use search::create_session_search_tool;
