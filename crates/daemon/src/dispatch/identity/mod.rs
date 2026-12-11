//! Session identity: sign-out and this account's device sessions.

mod devices;
mod logout;

pub(super) use devices::{list, revoke};
pub(super) use logout::logout;
