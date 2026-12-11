//! Digest verification for downloaded assets.

/// The `SHA256SUMS` line for `file`: `<hex>  <file>`.
pub(super) fn expected_digest(sums: &[u8], file: &str) -> Option<String> {
    let text = std::str::from_utf8(sums).ok()?;
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|parts| parts.len() >= 2 && parts[1] == file)
        .map(|parts| parts[0].to_ascii_lowercase())
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
