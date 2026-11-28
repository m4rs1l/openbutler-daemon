//! The daemon's transport door: the framed socket.
//!
//! The door only moves bytes: framing, backpressure and the admission gate
//! live in its submodules, action routing in `dispatch`, every decision in
//! the host. A client reaches the same API behind it, and no door owns
//! behavior of its own.

pub mod http;
pub mod socket;
