//! Host lifecycle over dispatch: stop, login entry, self-update.

mod daemon;
mod stop;

pub(super) use daemon::{disable, enable, update};
pub(super) use stop::stop;
