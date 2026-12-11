//! The supervised restore swap: verify a snapshot, exchange the
//! data and sandbox trees with the host down, and recover an
//! interrupted swap at boot. The arming half (`restore_prepare`)
//! stays in `mod.rs`; everything that moves files lives here.

use std::path::{Path, PathBuf};

use super::{
    MANIFEST_FILE, Manifest, RESTORE_MARKER_FILE, RestoreMarker, RestoreOutcome, STAGING_PREFIX,
    backups_root, verify_image,
};

/// Proves a snapshot restorable before anything moves: manifest id
/// agrees when present, and the database image answers ok.
pub(super) fn verify_snapshot(snapshot: &Path, id: &str) -> Result<(), String> {
    if let Ok(text) = std::fs::read_to_string(snapshot.join(MANIFEST_FILE))
        && let Ok(manifest) = serde_json::from_str::<Manifest>(&text)
        && manifest.id != id
    {
        return Err(format!(
            "Backup {id} is inconsistent (manifest names {}).",
            manifest.id
        ));
    }
    let image = snapshot.join("openbutler.db");
    if image.is_file() {
        verify_image(&image)?;
    }
    Ok(())
}

pub(super) fn restore_sibling_marker_path(data_dir: &Path) -> PathBuf {
    let base = data_dir
        .file_name()
        .map(|name| format!("{}.restore-pending", name.to_string_lossy()))
        .unwrap_or_else(|| "openbutlerd.restore-pending".to_owned());
    match data_dir.parent() {
        Some(parent) => parent.join(base),
        None => PathBuf::from(base),
    }
}

fn read_marker(path: &Path) -> Option<RestoreMarker> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Removes every stale staging directory under `backups/` (an
/// interrupted create's leftovers, never listable snapshots).
pub fn cleanup_staging(data_dir: &Path) {
    let root = backups_root(data_dir);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(STAGING_PREFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The boot-time restore state machine; call before the settings
/// reload so a restored directory boots on its own settings.
/// Handles every crash point of the swap:
///
/// - no marker anywhere: `None`, nothing to do;
/// - marker inside the data dir only (or both markers with no
///   pre-restore copy yet): the swap never started — markers are
///   cleared and the live state boots untouched (`Aborted`);
/// - sibling marker with the data dir already swapped in: verify and
///   clear the marker (`Restored`);
/// - sibling marker with the data dir missing (crash mid-swap):
///   complete the swap from the pre-restore copy.
pub fn perform_pending_restore(data_dir: &Path) -> Result<RestoreOutcome, String> {
    let sibling_marker = restore_sibling_marker_path(data_dir);
    let in_data_marker = data_dir.join(RESTORE_MARKER_FILE);
    let Some(marker) = read_marker(&sibling_marker) else {
        if in_data_marker.exists() {
            let _ = std::fs::remove_file(&in_data_marker);
            return Ok(RestoreOutcome::Aborted);
        }
        return Ok(RestoreOutcome::None);
    };
    let pre_restore = data_dir
        .parent()
        .map(|parent| parent.join(&marker.pre_restore_name))
        .unwrap_or_else(|| PathBuf::from(&marker.pre_restore_name));

    if !pre_restore.exists() {
        // The swap never started (or crashed before the first rename):
        // the live state is intact — abort cleanly.
        let _ = std::fs::remove_file(&in_data_marker);
        let _ = std::fs::remove_file(&sibling_marker);
        cleanup_restore_stage(data_dir);
        return Ok(RestoreOutcome::Aborted);
    }
    if !data_dir.exists() {
        complete_swap(data_dir, &marker, &pre_restore)?;
        let _ = std::fs::remove_file(&sibling_marker);
        return Ok(RestoreOutcome::Restored { pre_restore });
    }
    // Swapped already (a previous boot died after the renames):
    // prove the restored database, then clear the marker.
    let image = data_dir.join("openbutler.db");
    if image.is_file() {
        verify_image(&image)?;
    }
    let _ = std::fs::remove_file(&sibling_marker);
    Ok(RestoreOutcome::Restored { pre_restore })
}

fn cleanup_restore_stage(data_dir: &Path) {
    let stage = backups_root(data_dir).join(".restore-stage-sandbox");
    let _ = std::fs::remove_dir_all(stage);
}

/// The swap's second half, shared by the post-shutdown path and the
/// boot-time completion: the live sandbox tree is staged inside the
/// data dir, the data dir moves aside whole (its `backups/` rides
/// along, so the snapshot to restore is read from the copy), the
/// snapshot's sandbox takes the sibling slot, the snapshot becomes
/// the data dir, and the staged tree lands as `sandbox/` inside the
/// pre-restore copy for rollback.
fn execute_swap(data_dir: &Path, marker: &RestoreMarker) -> Result<PathBuf, String> {
    verify_snapshot(&backups_root(data_dir).join(&marker.id), &marker.id)?;
    let parent = data_dir
        .parent()
        .ok_or_else(|| "the data directory has no parent".to_owned())?;
    let pre_restore = parent.join(&marker.pre_restore_name);
    let stage = backups_root(data_dir).join(".restore-stage-sandbox");
    let live_sandbox = crate::sandbox::lifecycle::account_tree(data_dir);
    if live_sandbox.is_dir() {
        std::fs::create_dir_all(backups_root(data_dir)).map_err(|error| error.to_string())?;
        std::fs::rename(&live_sandbox, &stage).map_err(|error| error.to_string())?;
    }
    std::fs::rename(data_dir, &pre_restore).map_err(|error| error.to_string())?;
    let snapshot = pre_restore.join("backups").join(&marker.id);
    let snapshot_sandbox = snapshot.join("sandbox");
    if snapshot_sandbox.is_dir() {
        std::fs::rename(&snapshot_sandbox, &live_sandbox).map_err(|error| error.to_string())?;
    }
    std::fs::rename(&snapshot, data_dir).map_err(|error| error.to_string())?;
    let staged = pre_restore.join("backups").join(".restore-stage-sandbox");
    if staged.exists() {
        std::fs::rename(&staged, pre_restore.join("sandbox")).map_err(|error| error.to_string())?;
    }
    remove_stale_locks(data_dir);
    Ok(pre_restore)
}

fn complete_swap(
    data_dir: &Path,
    marker: &RestoreMarker,
    pre_restore: &Path,
) -> Result<(), String> {
    let snapshot = pre_restore.join("backups").join(&marker.id);
    let live_sandbox = crate::sandbox::lifecycle::account_tree(data_dir);
    let snapshot_sandbox = snapshot.join("sandbox");
    if snapshot_sandbox.is_dir() && !live_sandbox.exists() {
        std::fs::rename(&snapshot_sandbox, &live_sandbox).map_err(|error| error.to_string())?;
    }
    if !snapshot.is_dir() {
        return Err(format!(
            "Restore cannot complete: backup {} is gone from the pre-restore copy {}.",
            marker.id,
            pre_restore.display()
        ));
    }
    if data_dir.exists() {
        std::fs::remove_dir_all(data_dir).map_err(|error| error.to_string())?;
    }
    std::fs::rename(&snapshot, data_dir).map_err(|error| error.to_string())?;
    let staged = pre_restore.join("backups").join(".restore-stage-sandbox");
    if staged.exists() && !pre_restore.join("sandbox").exists() {
        std::fs::rename(&staged, pre_restore.join("sandbox")).map_err(|error| error.to_string())?;
    }
    remove_stale_locks(data_dir);
    Ok(())
}

fn remove_stale_locks(data_dir: &Path) {
    for name in ["daemon.start.lock", "settings.lock", "daemon.sock"] {
        let _ = std::fs::remove_file(data_dir.join(name));
    }
}

/// Runs the swap for an armed restore (post-shutdown, host down).
/// Returns the pre-restore path on success.
pub fn execute_armed_restore(data_dir: &Path) -> Result<Option<PathBuf>, String> {
    let sibling = restore_sibling_marker_path(data_dir);
    let Some(marker) = read_marker(&sibling) else {
        return Ok(None);
    };
    let pre_restore = execute_swap(data_dir, &marker)?;
    Ok(Some(pre_restore))
}
