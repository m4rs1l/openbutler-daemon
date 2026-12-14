//! Record parsing now lives in `records::parse` (the row door
//! below it parses legacy documents too); this module re-exports
//! the one entry point at its established path.

pub use crate::records::parse::parse_record;
