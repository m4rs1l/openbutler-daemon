//! The notification inbox arms: `notifications.emit`, `.list`, `.mark-read`.
//!
//! The host owns the inbox: it validates, redacts and stores each row
//! under the caller's account, pushes the live frame to that account's
//! other connections, and composes the screen — no client decides what
//! a row says. View-only sessions read (list); producing is not
//! view-only work.

mod emit;
mod inbox;

pub(super) use emit::emit;
pub(super) use inbox::{list, mark_read, notification_scope};
