//! One update check: index, decision, staged patch.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Outcome;
use super::apply::make_executable;
use super::download::{Asset, Release, asset_name, get_bytes, parse_version, release_index_url};
use super::enabled;
use super::notify::announce;
use super::stage::{extract_binary, staging_dir};
use openbutler_update::{expected_digest, sha256_hex};

/// One full check. `api_base` is the release index root - the test
/// suite points it at a loopback server, production at GitHub.
pub async fn check_once(data_dir: &Path, current: &str, api_base: &str) -> Outcome {
    // The switch short-circuits before any dial: retrieval off means the
    // network is never touched, whatever the caller (background loop or
    // the synchronized `daemon update`).
    if let Ok(loaded) = crate::settings::load_settings(data_dir)
        && !enabled(&loaded.store)
    {
        return Outcome::Disabled;
    }
    let current_version = match parse_version(current) {
        Some(version) => version,
        None => return Outcome::Skipped(format!("running version {current:?} is not semver")),
    };
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(client) => client,
        Err(error) => return Outcome::Skipped(format!("cannot build the HTTP client: {error}")),
    };

    let index_url = release_index_url(api_base);
    let release: Release = match get_bytes(&client, &index_url).await {
        Ok(body) => match serde_json::from_slice(&body) {
            Ok(release) => release,
            Err(error) => return Outcome::Skipped(format!("release index: {error}")),
        },
        Err(error) => return Outcome::Skipped(format!("release index: {error}")),
    };
    let Some(latest) = parse_version(&release.tag_name) else {
        return Outcome::Skipped(format!("tag {:?} is not semver", release.tag_name));
    };

    if latest <= current_version {
        return Outcome::UpToDate;
    }
    let version = release.tag_name.trim_start_matches('v').to_owned();

    // News only: an incompatible release is announced, never fetched.
    if (latest.0, latest.1) != (current_version.0, current_version.1) {
        announce(data_dir, &version, None).await;
        return Outcome::Available { version };
    }
    // Same line, higher patch: retrieve.
    if latest.2 <= current_version.2 {
        return Outcome::UpToDate;
    }

    let wanted = asset_name(&version);
    let Some(asset) = release.assets.iter().find(|asset| asset.name == wanted) else {
        return Outcome::Skipped(format!("release {version} has no asset {wanted}"));
    };
    let Some(sums) = release
        .assets
        .iter()
        .find(|asset| asset.name == "SHA256SUMS")
    else {
        return Outcome::Skipped(format!("release {version} has no SHA256SUMS"));
    };

    // What an earlier pass already staged for this exact release: the
    // manifest, the local bundle digest and the extracted build must all
    // agree with the index we just read - then the bundle (the expensive
    // part) is never retrieved again.
    let directory = staging_dir(data_dir, &version);
    if let Some(staged) = reusable_build(&directory, &wanted, sums, &client).await {
        announce(data_dir, &version, Some(&staged)).await;
        return Outcome::Staged { version, staged };
    };

    let bundle = match get_bytes(&client, &asset.browser_download_url).await {
        Ok(bundle) => bundle,
        Err(error) => return Outcome::Skipped(format!("download {wanted}: {error}")),
    };
    let sums_body = match get_bytes(&client, &sums.browser_download_url).await {
        Ok(body) => body,
        Err(error) => return Outcome::Skipped(format!("download SHA256SUMS: {error}")),
    };
    let Some(expected) = expected_digest(&sums_body, &wanted) else {
        return Outcome::Skipped(format!("SHA256SUMS has no line for {wanted}"));
    };
    let actual = sha256_hex(&bundle);
    if actual != expected {
        return Outcome::Skipped(format!(
            "digest mismatch for {wanted}: expected {expected}, got {actual}"
        ));
    }

    // Stage: write beside, verify again, then move into place - a
    // half-written bundle never sits where `daemon update` would read it.
    let directory = staging_dir(data_dir, &version);
    if let Err(error) = std::fs::create_dir_all(&directory) {
        return Outcome::Skipped(format!("staging directory: {error}"));
    }
    let partial = directory.join(format!("{}.part", asset.name));
    let bundle_path = directory.join(&asset.name);
    if let Err(error) = std::fs::write(&partial, &bundle) {
        return Outcome::Skipped(format!("staging write: {error}"));
    }
    let written = std::fs::read(&partial).unwrap_or_default();
    if sha256_hex(&written) != expected {
        let _ = std::fs::remove_file(&partial);
        return Outcome::Skipped("staged bytes failed re-verification".to_owned());
    }
    let _ = std::fs::rename(&partial, &bundle_path);
    // The bundle must open: an archive without a daemon binary cannot be
    // applied, so it never sits staged.
    let binary = match extract_binary(&bundle, &directory) {
        Ok(binary) => binary,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&directory);
            return Outcome::Skipped(format!("extract {wanted}: {error}"));
        }
    };
    let manifest = serde_json::json!({
        "version": version,
        "asset": asset.name,
        "binary": binary
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "sha256": expected,
        "source": asset.browser_download_url,
        "staged_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    let _ = std::fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );

    announce(data_dir, &version, Some(&binary)).await;
    // The staged path is the EXTRACTED BUILD: `apply` installs this file
    // over the running host. Handing it the archive would make the swap
    // copy tar bytes over an executable.
    Outcome::Staged {
        version,
        staged: binary,
    }
}

/// An earlier pass's staging, reused only when every layer agrees: the
/// manifest names this asset, the local bundle still hashes to the
/// manifest's digest, the release index's SHA256SUMS still carries that
/// same digest, and the extracted build exists. Anything short of that
/// is a reason to retrieve again.
pub(super) async fn reusable_build(
    directory: &Path,
    wanted: &str,
    sums_asset: &Asset,
    client: &reqwest::Client,
) -> Option<PathBuf> {
    let raw = std::fs::read(directory.join("manifest.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    if manifest.get("asset").and_then(serde_json::Value::as_str) != Some(wanted) {
        return None;
    }
    let staged_digest = manifest.get("sha256").and_then(serde_json::Value::as_str)?;

    // The release still publishes this exact digest: a staging the
    // index has moved past is stale, not reusable.
    let sums_body = get_bytes(client, &sums_asset.browser_download_url)
        .await
        .ok()?;
    if expected_digest(&sums_body, wanted).as_deref() != Some(staged_digest) {
        return None;
    }

    // The local layers: the archive must hash as recorded, and the
    // extracted build must be the file the manifest names.
    let bundle = std::fs::read(directory.join(wanted)).ok()?;
    if sha256_hex(&bundle) != staged_digest {
        return None;
    }
    let binary_name = manifest.get("binary").and_then(serde_json::Value::as_str)?;
    let binary = directory.join(binary_name);
    if !binary.is_file() {
        return None;
    }
    // An older staging may carry no execute bit; the swap needs one.
    make_executable(&binary).ok()?;
    Some(binary)
}
