#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

#[test]
fn bytes_follow_the_source_formatter() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1), "1 B");
    assert_eq!(format_bytes(1023), "1023 B");
    assert_eq!(format_bytes(1024), "1.0 KB");
    assert_eq!(format_bytes(1536), "1.5 KB");
    assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
    assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GB");
    // The source's unit table stops at TB; anything above scales into it.
    assert_eq!(format_bytes(u64::MAX), "16777216.0 TB");
}

#[test]
fn to_fixed_rounds_half_away_from_zero() {
    assert_eq!(to_fixed(1.25, 1), "1.3");
    assert_eq!(to_fixed(1.24, 1), "1.2");
    assert_eq!(to_fixed(2.0, 0), "2");
    assert_eq!(to_fixed(0.000_06, 4), "0.0001");
}
