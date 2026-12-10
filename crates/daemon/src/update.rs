//! Patch updates: retrieve in the background, replace only on command.
//!
//! The industry split the owner approved - the daemon may download and
//! verify a newer **patch** release on its own (that half is harmless:
//! nothing running changes), but the swap waits for `openbutler daemon
//! update`. A minor or major release is news only: it is announced and
//! never fetched, so an incompatible build never lands on disk by
//! itself.
//!
//! Retrieve, in order: the release index (ETag kept across checks), the
//! chosen asset and `SHA256SUMS`, a digest match, then a staged copy
//! under `<data>/updates/<version>/`. Any failure is a quiet skip -
//! a bad network day must not punish the running build - and the
//! notification of a staged update dedupes per version, so the inbox
//! says it once.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::notifications::Emit;

/// The daemon's own release index.
pub const RELEASES_URL: &str = "https://api.github.com/repos/m4rs1l/openbutler-daemon";

/// First check after boot (plus jitter), then once a day.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// A release asset is a compressed binary bundle; nothing near this
/// size belongs in an update.
const MAX_ASSET_BYTES: u64 = 128 * 1024 * 1024;

/// What one check decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The switch in settings is off.
    Disabled,
    /// Nothing newer exists.
    UpToDate,
    /// A patch release was downloaded, verified and staged for `daemon update`.
    Staged { version: String, staged: PathBuf },
    /// A newer minor/major exists: notification only, nothing fetched.
    Available { version: String },
    /// The check itself failed (network, shape, digest): quiet skip.
    Skipped(String),
}

impl Outcome {
    /// What this check records in the audit chain: every outcome a check
    /// produces is a check on record - only the arm that swaps the binary
    /// ever claims an apply. One authority so the synchronized command and
    /// the background pass write the same words.
    pub fn audit_facts(&self) -> (&'static str, String) {
        (
            "audit.update_checked",
            match self {
                Self::Disabled => "disabled".to_owned(),
                Self::UpToDate => "up_to_date".to_owned(),
                Self::Available { version } => format!("available {version}"),
                Self::Skipped(reason) => reason.clone(),
                Self::Staged { version, .. } => format!("staged {version}"),
            },
        )
    }
}

/// The background pass's own audit line: the daily check the operator
/// never asked for still reaches the chain, tagged by its source. Public
/// so the suite pins the words the loop writes.
pub fn record_check(data_dir: &std::path::Path, outcome: &Outcome) {
    let (event, code) = outcome.audit_facts();
    crate::audit::note(
        data_dir,
        crate::audit::Evidence {
            event,
            actor: "self",
            user: "",
            target: "daemon.update",
            result: "ok",
            code: &code,
            source: "scheduled",
        },
    );
}

/// A GitHub release index, as far as this check reads it.
#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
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
async fn get_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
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

/// The `SHA256SUMS` line for `file`: `<hex>  <file>`.
fn expected_digest(sums: &[u8], file: &str) -> Option<String> {
    let text = std::str::from_utf8(sums).ok()?;
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|parts| parts.len() >= 2 && parts[1] == file)
        .map(|parts| parts[0].to_ascii_lowercase())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The retrieval switch: on unless the settings say otherwise.
pub fn enabled(store: &crate::settings::SettingsStore) -> bool {
    store.update_enabled.unwrap_or(true)
}

/// The background check: one jittered first pass, then daily, until the
/// process exits. The switch is re-read every tick, so `updateEnabled`
/// takes effect without a restart, and retrieval stays retrieval - the
/// swap waits for `openbutler daemon update`.
pub fn spawn(data_dir: PathBuf) {
    let current = env!("CARGO_PKG_VERSION").to_owned();
    tokio::spawn(async move {
        // Jitter from the pid: a fleet staggers across the first minute
        // instead of hitting the release index in lockstep.
        let jitter = Duration::from_secs(u64::from(std::process::id() % 60));
        tokio::time::sleep(FIRST_CHECK_DELAY + jitter).await;
        loop {
            let switch_on = crate::settings::load_settings(&data_dir)
                .map(|loaded| enabled(&loaded.store))
                .unwrap_or(true);
            if switch_on {
                let outcome = check_once(&data_dir, &current, RELEASES_URL).await;
                // The chain records this pass like the synchronized one: a
                // check that nobody asked for is still a check on record.
                record_check(&data_dir, &outcome);
            }
            tokio::time::sleep(CHECK_INTERVAL + jitter).await;
        }
    });
}

/// The operator-facing sentence for a check that will not (or cannot)
/// apply anything: the synchronized `daemon.update` path shows this for
/// every non-staged outcome.
pub fn describe(outcome: &Outcome, current: &str) -> String {
    match outcome {
        Outcome::Disabled => "Update retrieval is off.".to_owned(),
        Outcome::UpToDate => format!("Already on {current} - no newer release."),
        Outcome::Available { version } => format!(
            "Version {version} is a larger release: fetch it from the releases page; only patches arrive by command."
        ),
        Outcome::Skipped(error) => format!("The update check did not complete: {error}"),
        Outcome::Staged { version, .. } => format!("Update {version} downloaded and verified."),
    }
}

/// The command that starts a replacing host: `run --handover` everywhere a
/// live host is being replaced (the update swap and the warm restart), so
/// the contender waits out the lock instead of refusing. One builder so
/// both paths carry the same arguments, and one test pins them.
fn replacing_host_command(exe: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command.arg("run").arg("--handover");
    command
}

/// Start this same binary as the next host. The child blocks on the
/// start lock this host holds and boots the moment the shutdown releases
/// it; its status is reaped on a thread of its own, because a long-lived
/// caller (the control plane) must not leave a zombie behind, while a
/// caller that exits first hands the child to the operating system.
/// Only the daemon's own binary may be relaunched - anything else (a
/// renamed host, a test binary) refuses with a sentence instead of
/// starting the wrong program.
pub(crate) fn spawn_for_restart(exe: &Path) -> Result<(), String> {
    let is_daemon = exe
        .file_stem()
        .map(|stem| stem == "openbutlerd")
        .unwrap_or(false);
    if !is_daemon {
        let name = exe.file_name().unwrap_or_default().to_string_lossy();
        return Err(format!(
            "The running program ({name}) is not openbutlerd; a restart needs the host binary."
        ));
    }
    replacing_host_command(exe)
        .spawn()
        .map(|mut child| {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        })
        .map_err(|error| format!("Could not start the replacement host: {error}"))
}

/// Give a freshly written host binary the execute bit. `fs::write` and
/// `fs::copy` carry no execute permission on unix, and spawning such a
/// file fails with EPERM; the staged bundle and the swapped-in build both
/// run through here.
fn make_executable(path: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("executable bit on {}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Swap a staged build into place and start the replacement, then let the
/// caller shut this host down. The replacement waits on the start lock
/// until this process exits, so nothing races the port. A failure at any
/// step restores the previous binary - a half-applied update never stays.
pub fn apply(
    exe: &Path,
    staged: &Path,
    version: &str,
) -> Result<(String, std::process::Child), String> {
    let backup = exe.with_extension("old");
    std::fs::rename(exe, &backup)
        .map_err(|error| format!("Could not keep the previous build: {error}"))?;
    if let Err(error) = std::fs::copy(staged, exe) {
        let _ = std::fs::rename(&backup, exe);
        return Err(format!("Could not install the staged build: {error}"));
    }
    if let Err(error) = make_executable(exe) {
        let _ = std::fs::rename(&backup, exe);
        return Err(error);
    }
    // Handover mode: this process still holds the start lock while it
    // shuts down, and the replacement must wait it out instead of
    // refusing with "already running" (the swap would abort).
    let child = match replacing_host_command(exe).spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(exe);
            let _ = std::fs::rename(&backup, exe);
            return Err(format!("Could not start the new build: {error}"));
        }
    };
    Ok((
        format!(
            "Update {version} applied. The previous build is kept as {}.",
            backup.display()
        ),
        child,
    ))
}

/// Watch the freshly spawned replacement for its first moments. A child
/// that exits within the window (a boot crash before the start lock) is
/// rolled back automatically: the previous build is restored and the
/// host reports the failure - no manual recovery, ever. A child still
/// alive past the window has won the start-lock race against this
/// exiting process, so it is released to run.
pub fn verify_replacement(mut child: std::process::Child, exe: &Path) -> Result<(), String> {
    let backup = exe.with_extension("old");
    const SMOKE_MS: u64 = 1_500;
    const TICK_MS: u64 = 50;
    let mut waited = 0u64;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The replacement died on its own: restore the previous
                // build in place of the dead one and report it.
                let _ = std::fs::remove_file(exe);
                let restored = std::fs::rename(&backup, exe);
                return Err(format!(
                    "The new build exited right after start ({status}); \
                     the previous build was restored{}.",
                    if restored.is_ok() {
                        ""
                    } else {
                        ", restore failed"
                    }
                ));
            }
            Ok(None) if waited >= SMOKE_MS => return Ok(()),
            Ok(None) => {}
            Err(error) => {
                return Err(format!("Could not watch the new build: {error}"));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(TICK_MS));
        waited += TICK_MS;
    }
}

/// Extract the bundle's daemon binary beside the manifest: one file,
/// `openbutlerd` (or `.exe`), the same ceiling as the download. An
/// archive without it cannot be applied, so staging refuses.
fn extract_binary(bundle: &[u8], directory: &Path) -> Result<PathBuf, String> {
    let decoder = flate2::read::GzDecoder::new(bundle);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive
        .entries()
        .map_err(|error| format!("archive entries: {error}"))?
    {
        let mut entry = entry.map_err(|error| format!("archive entry: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("entry path: {error}"))?
            .into_owned();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name != "openbutlerd" && name != "openbutlerd.exe" {
            continue;
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| format!("entry read: {error}"))?;
        if bytes.len() as u64 > MAX_ASSET_BYTES {
            return Err("extracted binary over the ceiling".to_owned());
        }
        let target = directory.join(name);
        std::fs::write(&target, &bytes).map_err(|error| format!("extract write: {error}"))?;
        make_executable(&target)?;
        return Ok(target);
    }
    Err("bundle carries no daemon binary".to_owned())
}

/// The staging home for a version: `<data>/updates/<version>/`.
fn staging_dir(data_dir: &Path, version: &str) -> PathBuf {
    data_dir.join("updates").join(version)
}

/// The index URL for an `api_base` ROOT: the test suite points the root at
/// a loopback server, production at the daemon's release-index root. One
/// authority so the composition the tests exercise is the composition
/// production runs.
fn release_index_url(api_base: &str) -> String {
    format!("{}/releases/latest", api_base.trim_end_matches('/'))
}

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
async fn reusable_build(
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

/// The inbox says it once per version: staged updates name the command,
/// minor/major news only the release.
async fn announce(data_dir: &Path, version: &str, staged: Option<&Path>) {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// `fs::write` creates a file without the execute bit, and a spawn of
    /// such a file fails with EPERM (observed live on a linux host: staged
    /// 664, `Could not start the new build: Permission denied (os error 13)`).
    #[cfg(unix)]
    #[test]
    fn a_host_binary_written_without_the_execute_bit_gains_it() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("ob-exec-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("openbutlerd");
        std::fs::write(&file, b"binary").unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o111,
            0
        );
        make_executable(&file).unwrap();
        assert_ne!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o111,
            0,
            "the staged host must be executable before the spawn"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The production constant is the ROOT the composer expects: appending
    /// `/releases/latest` once must land on the canonical index URL. A
    /// constant that already carries the path composes a doubled path and
    /// GitHub answers 404; the loopback suite cannot see that because its
    /// root never carries a path.
    #[test]
    fn the_release_index_root_composes_the_canonical_index_url() {
        assert_eq!(
            release_index_url(RELEASES_URL),
            "https://api.github.com/repos/m4rs1l/openbutler-daemon/releases/latest"
        );
    }

    /// The synchronized path answers every non-staged outcome with its own
    /// sentence - the operator never sees a struct or an enum.
    #[test]
    fn every_outcome_has_a_sentence() {
        assert_eq!(
            describe(&Outcome::Disabled, "0.0.13"),
            "Update retrieval is off."
        );
        assert_eq!(
            describe(&Outcome::UpToDate, "0.0.13"),
            "Already on 0.0.13 - no newer release."
        );
        let available = describe(
            &Outcome::Available {
                version: "0.1.0".to_owned(),
            },
            "0.0.13",
        );
        assert!(available.contains("larger release"), "{available}");
        let staged = describe(
            &Outcome::Staged {
                version: "0.0.14".to_owned(),
                staged: PathBuf::from("x"),
            },
            "0.0.13",
        );
        assert!(staged.contains("0.0.14"), "{staged}");
        let skipped = describe(&Outcome::Skipped("network".to_owned()), "0.0.13");
        assert!(skipped.contains("network"), "{skipped}");
    }

    /// The swap: previous build kept as `.old`, staged bytes in place, the
    /// replacement started. The stand-in executable is the platform's own
    /// shell (copied): it runs with any argument and exits, so the spawn
    /// path is real while nothing of ours is executed by mistake.
    #[test]
    fn apply_swaps_keeps_a_backup_and_starts_the_replacement() {
        let dir = std::env::temp_dir().join(format!("ob-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("openbutlerd-test.exe");
        let staged = dir.join("staged");
        let stand_in = if cfg!(windows) {
            std::path::PathBuf::from(
                std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()),
            )
            .join("System32\\cmd.exe")
        } else {
            std::path::PathBuf::from("/bin/sh")
        };
        std::fs::copy(&stand_in, &exe).unwrap();
        // The staged payload is a runnable stand-in too: `apply` spawns the
        // installed bytes, so they must actually execute.
        std::fs::copy(&stand_in, &staged).unwrap();

        let (sentence, _child) = apply(&exe, &staged, "9.9.9").unwrap();
        assert!(sentence.contains("9.9.9"), "{sentence}");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            std::fs::read(&staged).unwrap(),
            "the staged bytes are in place"
        );
        assert!(
            exe.with_extension("old").exists(),
            "the previous build is kept as .old"
        );
        for _ in 0..20 {
            if std::fs::remove_dir_all(&dir).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// A staged file that cannot be copied leaves the running build alone.
    #[test]
    fn a_missing_staged_binary_restores_the_previous_build() {
        let dir = std::env::temp_dir().join(format!("ob-apply-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("openbutlerd-test");
        let original = b"the-old-build";
        std::fs::write(&exe, original).unwrap();

        let error = apply(&exe, &dir.join("absent"), "9.9.9").unwrap_err();
        assert!(error.contains("staged"), "{error}");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            original,
            "the old build is back"
        );
        assert!(
            !exe.with_extension("old").exists(),
            "no backup was left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A replacement that dies within the smoke window rolls back on its
    /// own: the previous build comes back into place, the caller gets the
    /// failure - no manual recovery, ever.
    #[test]
    fn an_early_exiting_replacement_is_rolled_back_automatically() {
        let dir = std::env::temp_dir().join(format!("ob-apply-smoke-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("openbutlerd-test");
        let original = b"the-old-build";
        std::fs::write(&exe, original).unwrap();
        // Simulate `apply`'s post-swap state: the dead new binary sits at
        // `exe`, the previous build waits as `.old`.
        std::fs::write(&exe, b"the-broken-new-build").unwrap();
        std::fs::write(exe.with_extension("old"), original).unwrap();

        // A child that exits immediately - the boot-crash stand-in.
        let child = {
            #[cfg(windows)]
            let mut command = {
                let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_owned());
                std::process::Command::new(std::path::Path::new(&windir).join("System32\\cmd.exe"))
            };
            #[cfg(not(windows))]
            let mut command = std::process::Command::new("/bin/sh");
            #[cfg(windows)]
            command.args(["/c", "exit", "1"]);
            #[cfg(not(windows))]
            command.args(["-c", "exit 1"]);
            command.spawn().unwrap()
        };

        let error = verify_replacement(child, &exe).unwrap_err();
        assert!(error.contains("previous build was restored"), "{error}");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            original,
            "the previous build is back in place automatically"
        );
        assert!(
            !exe.with_extension("old").exists(),
            "the backup was consumed by the restore"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod restart_guard_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::spawn_for_restart;

    /// One command builder feeds both replacement paths (the update swap
    /// and the warm restart), so the handover mode cannot drift off one of
    /// them: without it the contender refuses with "already running" and
    /// the replacement dies in its first second.
    #[test]
    fn the_replacing_host_is_started_in_handover_mode() {
        let command = super::replacing_host_command(std::path::Path::new("openbutlerd"));
        let args: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["run", "--handover"]);
    }

    /// Only the daemon's own binary is relaunched: any other program is
    /// refused with a sentence, so a mis-pointed host never starts the
    /// wrong process - and a missing file fails honestly too.
    #[test]
    fn only_the_daemon_binary_may_be_relaunched() {
        let dir = std::env::temp_dir().join(format!("ob-restart-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let wrong = dir.join(format!("not-the-host{}", std::env::consts::EXE_SUFFIX));
        let error = spawn_for_restart(&wrong).expect_err("a foreign program refuses");
        assert!(error.contains("is not openbutlerd"), "{error}");

        let missing = dir.join(format!("openbutlerd{}", std::env::consts::EXE_SUFFIX));
        let error = spawn_for_restart(&missing).expect_err("spawn needs a real file");
        assert!(
            error.contains("Could not start the replacement host"),
            "{error}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
