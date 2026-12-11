//! `whoami` and `status`: what this connection is, and what the host reports.

pub(super) mod screen;
mod whoami;

#[cfg(test)]
pub(super) use screen::compatibility_advice;
pub(super) use screen::iso_seconds;

pub use screen::status;
pub use whoami::whoami;
