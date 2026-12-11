//! Stored credentials on the executor machine: session token and the
//! per-origin enrollment credential.

use std::path::Path;

/// The stored session token — read before any byte leaves this machine.
/// A missing or malformed file is the fixed no-sign-in refusal.
pub(super) fn read_credential_token(data_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join("credential.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let token = value.get("token")?.as_str()?.to_owned();
    (!token.is_empty()).then_some(token)
}

/// The stored per-origin credential for `origin`, if this machine
/// enrolled it (minted by the daemon at first claim, persisted from
/// the subscribe ack).
pub(super) fn read_origin_credential(data_dir: &Path, origin: &str) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join("executor-credential.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value.get("originId").and_then(serde_json::Value::as_str) != Some(origin) {
        return None;
    }
    value
        .get("credential")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .filter(|credential| !credential.is_empty())
}

/// Persists a freshly minted origin credential beside the session
/// credential it arrived with.
pub(super) fn persist_origin_credential(
    data_dir: &Path,
    origin: &str,
    credential: &str,
) -> Result<(), String> {
    let text = serde_json::json!({ "originId": origin, "credential": credential }).to_string();
    let path = data_dir.join("executor-credential.json");
    write_secret_file(&path, &text)
        .map_err(|error| format!("The origin credential could not be stored: {error}"))
}

fn write_secret_file(path: &Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(text.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
    }
}
