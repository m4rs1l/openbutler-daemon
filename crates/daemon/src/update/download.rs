//! Release index types and asset retrieval over the shared
//! `openbutler-update` core. The daemon's staging, reuse and
//! announcement policy stays in `check`; the transport, index
//! shape and asset naming are the core's.

use super::MAX_ASSET_BYTES;

pub(super) use openbutler_update::{Release, ReleaseAsset as Asset};

/// `(major, minor, patch)` from a tag like `v0.0.13`.
pub(crate) fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    openbutler_update::parse_version(tag)
}

/// The asset this build downloads: `openbutlerd-<ver>-<os>-<arch>.tar.gz`,
/// the exact names the release workflow publishes. Public so the test
/// suite builds the same name the production check looks for.
pub fn asset_name(version: &str) -> String {
    openbutler_update::platform_asset_name("openbutlerd", version)
}

/// One bounded GET at the asset ceiling, with this build's
/// User-Agent. The refusal sentences are `FetchError`'s Display,
/// which this surface has always spoken.
pub(super) async fn get_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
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
    openbutler_update::release_index_url(api_base)
}
