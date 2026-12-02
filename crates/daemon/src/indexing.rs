//! The derived search index — its public door.
//!
//! The engine, the chunker and the query builders live with the data
//! layer (`store::index`, where every statement against the index tables
//! belongs); this path stays what callers and tests import.

pub use crate::store::index::*;
