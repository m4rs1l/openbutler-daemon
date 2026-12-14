//! The daemon's transport door: the framed socket.
//!
//! The door only moves bytes: framing, backpressure and the admission gate
//! live in its submodules, action routing in `dispatch`, every decision in
//! the host. A client reaches the same API behind it, and no door owns
//! behavior of its own.

use std::time::Duration;

pub mod http;
pub mod socket;

/// How long one dispatched request may run before a door answers a
/// timeout instead of waiting forever. The bound is detection, not
/// cancellation — dispatch is synchronous, so a timed-out request
/// keeps running on its blocking thread to completion; the door
/// simply stops waiting for it (and the framed door then closes
/// the connection, whose state the thread still owns).
///
/// The value covers the longest legitimate synchronous dispatch:
/// `daemon.update` performs two sequential 30 s-timeout requests
/// plus the replacement smoke run, and external probe commands now
/// carry their own deadlines of at most 15 s. 120 s leaves margin
/// over that worst case while still bounding a wedged handler.
pub(crate) const DISPATCH_TIMEOUT: Duration = Duration::from_secs(120);

/// The sentence a dispatch timeout answers with, on every door.
pub(crate) const DISPATCH_TIMEOUT_SENTENCE: &str =
    "The host did not answer that request in time. Retry shortly.";
