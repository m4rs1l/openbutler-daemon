//! One home for every refusal the host composes.
//!
//! A cause names its sentence once: the capability gate, a handler and
//! every door answer the same words for the same reason, so a command
//! that reaches the same cause cannot grow its own phrasing. New causes
//! are added here, never inline at the site that first needs them.

/// The connection has no account: the machine identity reached an
/// account's own surface (the local admin set carries the maintenance
/// keys, never a row of its own).
pub const SIGN_IN_FIRST: &str =
    "Local admin holds no account; sign in first: openbutler login <username>.";

/// The row belongs to another account: scope is a property of the row
/// (`session_owners`), so the sentence speaks for load, attach and every
/// read path alike.
pub const SESSION_NOT_YOURS: &str = "That session belongs to another account.";

/// The chat does not exist or was never opened on this connection.
pub const CHAT_NOT_FOUND: &str = "Chat not found.";

/// The approval id matched nothing pending: it was already decided,
/// or it never belonged to the running turn.
pub const NO_PENDING_APPROVAL: &str = "No pending approval matches that id.";

/// The question id matched nothing pending: it was already answered,
/// dismissed, or never belonged to the running turn.
pub const NO_PENDING_QUESTION: &str = "No pending question matches that id.";

/// The chat has no live runner to act on: its turn already ended.
pub const NO_RUNNING_TASK: &str = "There is no running task for this chat.";

/// The custodian load failed: the machine's own conversation is not a
/// chat to open.
pub const CUSTODIAN_LOAD_ERROR: &str =
    "The machine custodian is the host's own conversation; it is not a chat to open.";

/// The connection outpaced the host's pace.
pub const RATE_LIMITED: &str = "Too many requests. Retry shortly.";

/// The request names a workspace this connection is not bound to.
pub const NOT_ATTACHED: &str = "This IPC client is not attached to that workspace.";

/// The name is not in the catalog - whatever this router happens to
/// implement, the catalog is the surface.
pub fn unknown_action(name: &str) -> String {
    format!("Unknown IPC action: {name}")
}

/// The sentence a remote connection hears when it asks for a local-only
/// action. The copy lives here, not in the protocol: the host owns its
/// answers; a name without its own line falls through to the generic
/// sentence, so every local-only action refuses in the same shape.
pub fn local_refusal(name: &str) -> String {
    match name {
        "logs.tail" => "Log files are read on the host machine only.".to_owned(),
        "sessions.prune" => "Session files are pruned on the host machine only.".to_owned(),
        "settings.set-listen" => {
            "The listening address is set on the host machine only.".to_owned()
        }
        "daemon.enable" => "The login entry is written on the host machine only.".to_owned(),
        "daemon.disable" => "The login entry is removed on the host machine only.".to_owned(),
        other => format!("{other} runs on the host machine only."),
    }
}
