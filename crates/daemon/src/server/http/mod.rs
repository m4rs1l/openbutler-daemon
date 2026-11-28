//! The remote door's transport.
//!
//! One listener, one upgrade path: a client that cannot open a raw socket
//! reaches the same framed protocol over a WebSocket.

pub mod router;
pub mod stream;

pub use router::serve_ws;
