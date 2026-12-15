//! One product update check: signed manifest, plan, staged payloads.
//!
//! The manifest is the only contract this check trusts. It is fetched from
//! the umbrella release, its detached Ed25519 signature is verified with a
//! pinned public key before parsing, and the plan it produces either says
//! up-to-date, refuses with a reason, or names the exact per-component
//! payloads to download. Payloads are verified against the manifest's
//! hashes before extraction; nothing is applied here — the apply helper
//! owns the swap.

use std::path::{Path, PathBuf};

use openbutler_update::plan::{InstallState, PlanDecision, plan};
use openbutler_update::source::HttpSource;
use openbutler_update::{fetch_and_stage, fetch_manifest};

use super::{
    ManifestEndpoints, Outcome, PROTOCOL_CRATE_VERSION, ProductInstall, UPDATER_VERSION, enabled,
    trusted_keys,
};
use crate::update::notify::announce;

/// One full check against a manifest endpoint pair.
pub async fn check_once(
    data_dir: &Path,
    install: &ProductInstall,
    endpoints: &ManifestEndpoints,
) -> Outcome {
    check_once_with_keys(data_dir, install, endpoints, &trusted_keys()).await
}

/// The check with explicit trusted keys (the test seam).
pub async fn check_once_with_keys(
    data_dir: &Path,
    install: &ProductInstall,
    endpoints: &ManifestEndpoints,
    keys: &[openbutler_update::TrustedKey],
) -> Outcome {
    // The switch short-circuits before any dial: retrieval off means the
    // network is never touched, whatever the caller (background loop or
    // the synchronized update command).
    if let Ok(loaded) = crate::settings::load_settings(data_dir)
        && !enabled(&loaded.store)
    {
        return Outcome::Disabled;
    }

    let source = match HttpSource::new(&super::user_agent()) {
        Ok(source) => source,
        Err(error) => return Outcome::Skipped(error.to_string()),
    };
    let manifest = match fetch_manifest(
        &source,
        &endpoints.manifest_url,
        &endpoints.signature_url,
        keys,
    )
    .await
    {
        Ok(manifest) => manifest,
        Err(error) => return Outcome::Skipped(error.to_string()),
    };

    let state = InstallState {
        product_version: install.product_version.clone(),
        components: install.components.clone(),
        protocol_version: PROTOCOL_CRATE_VERSION.to_owned(),
        updater_version: UPDATER_VERSION.to_owned(),
    };
    let target_id = openbutler_update::host_target();
    let plan = match plan(&state, &manifest, &target_id) {
        Ok(decision) => decision,
        Err(error) => return Outcome::Skipped(error.to_string()),
    };
    match plan {
        PlanDecision::UpToDate { .. } => Outcome::UpToDate,
        PlanDecision::Refused(refusal) => Outcome::Skipped(refusal.sentence()),
        PlanDecision::Update(plan) => {
            let updates_root = data_dir.join("updates");
            if let Some(staged) = reusable_staging(&updates_root, &plan.version) {
                announce(data_dir, &plan.version, Some(&staged)).await;
                return Outcome::Staged {
                    version: plan.version.clone(),
                    staged,
                };
            }
            match fetch_and_stage(&source, &plan, &updates_root, super::MAX_EXTRACTED_BYTES).await {
                Ok(staged) => {
                    write_stage_marker(&updates_root, &plan, &staged);
                    let marker = staged_marker_path(&updates_root, &plan.version);
                    announce(data_dir, &plan.version, Some(&marker)).await;
                    Outcome::Staged {
                        version: plan.version.clone(),
                        staged: marker,
                    }
                }
                Err(error) => Outcome::Skipped(error.to_string()),
            }
        }
    }
}

fn staged_marker_path(updates_root: &Path, version: &str) -> PathBuf {
    openbutler_update::version_staging_dir(updates_root, version).join("staged.json")
}

fn write_stage_marker(
    updates_root: &Path,
    plan: &openbutler_update::UpdatePlan,
    staged: &openbutler_update::StagedSet,
) {
    let files: std::collections::BTreeMap<String, String> = staged
        .files
        .iter()
        .map(|(name, path)| (name.clone(), path.to_string_lossy().into_owned()))
        .collect();
    let body = serde_json::json!({
        "version": plan.version,
        "target": staged.target,
        "components": {
            "daemon": plan.components.daemon,
            "cli": plan.components.cli,
            "executor": plan.components.executor,
        },
        "files": files,
    });
    let path = staged_marker_path(updates_root, &plan.version);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap_or_default());
}

/// An earlier pass already staged this exact version: the marker names the
/// same version and every staged binary still exists. Anything short of
/// that re-stages from the manifest.
fn reusable_staging(updates_root: &Path, version: &str) -> Option<PathBuf> {
    let marker = staged_marker_path(updates_root, version);
    let raw = std::fs::read(&marker).ok()?;
    let body: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    if body.get("version").and_then(serde_json::Value::as_str) != Some(version) {
        return None;
    }
    let files = body.get("files")?.as_object()?;
    if files.len() != 3 {
        return None;
    }
    for path in files.values().filter_map(serde_json::Value::as_str) {
        if !Path::new(path).is_file() {
            return None;
        }
    }
    Some(marker)
}

/// Reads a staged set and its component versions back from the marker
/// (the apply path's input).
pub(super) fn staged_from_marker(
    updates_root: &Path,
    version: &str,
) -> Option<(openbutler_update::StagedSet, openbutler_update::Components)> {
    let raw = std::fs::read(staged_marker_path(updates_root, version)).ok()?;
    let body: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let target = body
        .get("target")
        .and_then(serde_json::Value::as_str)?
        .to_owned();
    let components = body.get("components")?;
    let components = openbutler_update::Components {
        daemon: components.get("daemon")?.as_str()?.to_owned(),
        cli: components.get("cli")?.as_str()?.to_owned(),
        executor: components.get("executor")?.as_str()?.to_owned(),
    };
    let mut files = std::collections::BTreeMap::new();
    for (name, path) in body.get("files")?.as_object()? {
        files.insert(name.clone(), PathBuf::from(path.as_str()?));
    }
    Some((
        openbutler_update::StagedSet {
            version: version.to_owned(),
            target,
            files,
        },
        components,
    ))
}
