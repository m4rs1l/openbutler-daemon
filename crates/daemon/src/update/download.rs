//! Release index types and asset retrieval.

use serde::Deserialize;

use super::MAX_ASSET_BYTES;

/// A GitHub release index, as far as this check reads it.
#[derive(Debug, Deserialize)]
pub(super) struct Release {
    pub(super) tag_name: String,
    pub(super) assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Asset {
    pub(super) name: String,
    pub(super) browser_download_url: String,
}

/// `(major, minor, patch)` from a tag like `v0.0.13`.
pub(crate) fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let mut parts = tag.trim().trim_start_matches('v').split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// The asset this build downloads: `openbutlerd-<ver>-<os>-<arch>.tar.gz`,
/// the exact names the release workflow publishes. Public so the test
/// suite builds the same name the production check looks for.
pub fn asset_name(version: &str) -> String {
    // The release workflow names macOS assets `darwin`.
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("openbutlerd-{version}-{os}-{arch}.tar.gz")
}

/// One bounded GET at the asset ceiling. The transport rules live in
/// `http_fetch`; the refusal sentences are `FetchError`'s Display,
/// which this surface has always spoken.
pub(super) async fn get_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    // GitHub's API rejects a request without a non-empty User-Agent
    // with 403; reqwest sends none by default, so state ours.
    let user_agent = format!("openbutlerd/{}", env!("CARGO_PKG_VERSION"));
    crate::http_fetch::get_bounded(client, url, MAX_ASSET_BYTES, Some(&user_agent))
        .await
        .map_err(|error| error.to_string())
}

/// The index URL for an `api_base` ROOT: the test suite points the root at
/// a loopback server, production at the daemon's release-index root. One
/// authority so the composition the tests exercise is the composition
/// production runs.
pub(super) fn release_index_url(api_base: &str) -> String {
    format!("{}/releases/latest", api_base.trim_end_matches('/'))
}
