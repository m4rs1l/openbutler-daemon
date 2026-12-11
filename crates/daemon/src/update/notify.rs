//! The inbox announcement for a check's outcome.

use std::path::Path;

use crate::notifications::Emit;

/// The inbox says it once per version: staged updates name the command,
/// minor/major news only the release.
pub(super) async fn announce(data_dir: &Path, version: &str, staged: Option<&Path>) {
    let dedupe_key = format!("update:{version}");
    let (title, body) = match staged {
        Some(path) => (
            format!("Update v{version} is downloaded"),
            format!(
                "Verified and staged at {}. Run `openbutler daemon update` to install it.",
                path.display()
            ),
        ),
        None => (
            format!("v{version} is available"),
            format!(
                "A newer {version} exists - a step above this line, so it is news only. Install it when you batch the next release."
            ),
        ),
    };
    let mut extra = serde_json::Map::new();
    extra.insert("version".to_owned(), serde_json::json!(version));
    let emit = Emit {
        kind: "update.available".to_owned(),
        level: "info".to_owned(),
        title,
        body,
        session: None,
        source: "daemon".to_owned(),
        dedupe_key: Some(dedupe_key),
        extra: Some(extra),
        user_id: String::new(),
    };
    let _ = crate::notifications::emit(data_dir, emit);
}
