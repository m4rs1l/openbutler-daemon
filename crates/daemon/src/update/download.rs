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

/// One bounded GET: a declared length over the ceiling refuses before
/// the body arrives, a chunked body is cut while it streams.
pub(super) async fn get_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(url)
        // GitHub's API rejects a request without a non-empty User-Agent
        // with 403; reqwest sends none by default, so state ours.
        .header(
            reqwest::header::USER_AGENT,
            format!("openbutlerd/{}", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    if let Some(length) = response.content_length()
        && length > MAX_ASSET_BYTES
    {
        return Err(format!("declared length {length} over the ceiling"));
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if body.len() as u64 + chunk.len() as u64 > MAX_ASSET_BYTES {
            return Err("body over the ceiling".to_owned());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The index URL for an `api_base` ROOT: the test suite points the root at
/// a loopback server, production at the daemon's release-index root. One
/// authority so the composition the tests exercise is the composition
/// production runs.
pub(super) fn release_index_url(api_base: &str) -> String {
    format!("{}/releases/latest", api_base.trim_end_matches('/'))
}
