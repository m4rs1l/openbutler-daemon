//! `admin.backup` and friends: named, verified snapshots of the host
//! state, kept daemon-side under `backups/`.
//!
//! The snapshot is the host's own work — backend-owned: a client asks
//! over the wire and prints the lines composed here. `openbutler.db`
//! is copied through SQLite's `VACUUM INTO`, one consistent
//! transaction out of a database the daemon is actively writing, and
//! the image answers `PRAGMA integrity_check` before it counts as
//! written. Every other top-level entry is copied byte-for-byte;
//! symlinks are skipped, so a link inside the data directory can
//! never pull outside content into the archive. The agent computer
//! trees live BESIDE the data directory (`<state>-sandbox/`) and ride
//! along under `sandbox/` inside the snapshot. Volatile and recursive
//! trees stay out: `logs/`, the socket files, the `-wal`/`-shm`
//! companions (already folded into the image) and the `backups/`
//! directory itself.
//!
//! Creation is atomic: the snapshot is built in a `.staging-<id>`
//! directory and renamed into place only when complete (manifest
//! written, image verified), so a crash mid-create never leaves a
//! partial directory under a final name. Stale staging directories
//! are cleaned at boot and before each create.
//!
//! Retention is keep-last-N (`daemon.backupKeep`, default 10): after
//! every successful create, snapshots beyond the limit are deleted,
//! oldest first; the just-created one is never a candidate.
//!
//! Restore is supervised, not manual file surgery: `restore_prepare`
//! verifies the snapshot, arms a restore marker, and the host exits;
//! the swap itself (rename exchange of the data directory and the
//! sandbox tree) happens with the host down, and the control plane's
//! health pass brings the host back on the restored state. The
//! previous state is kept beside the data directory as a
//! `pre-restore` copy until the operator deletes it. A crash anywhere
//! in the swap is recovered at boot by `perform_pending_restore`:
//! either the swap is completed or the previous state is kept —
//! never a half-swapped directory served as truth.

pub(crate) mod store;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use openbutler_protocol::payloads::identity::{
    BackupDeletePayload, BackupListPayload, BackupRestorePayload,
};
use openbutler_protocol::{DaemonRequest, ScreenLine, Tone};
use serde_json::{Value, json};

/// Retention default when the setting is absent.
pub const DEFAULT_KEEP: u64 = 10;
/// Schedule default interval when `everySeconds` is omitted.
pub const DEFAULT_EVERY_SECONDS: u64 = 86_400;
/// The smallest scheduled interval the setting accepts.
pub const MIN_EVERY_SECONDS: u64 = 300;

const MANIFEST_FILE: &str = "manifest.json";
const RESTORE_MARKER_FILE: &str = "restore-pending.json";
const STAGING_PREFIX: &str = ".staging-";

static CREATING: AtomicBool = AtomicBool::new(false);
static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One copied top-level entry: its name in the snapshot and its byte total.
struct Entry {
    name: String,
    bytes: u64,
}

/// What `manifest.json` records about one snapshot. Written last in
/// staging, before the rename — its presence is the snapshot's proof
/// of completeness, and listing reads it instead of re-opening the DB.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    id: String,
    created_at_ms: u64,
    bytes: u64,
    entries: usize,
    database: Option<String>,
}

/// One snapshot as listing reports it. Legacy directories (pre-manifest
/// stamps) list with `verified: None` and a best-effort timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInfo {
    pub id: String,
    pub created_at_ms: Option<u64>,
    pub bytes: u64,
    pub verified: Option<bool>,
}

/// The outcome of the boot-time restore state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// No restore was pending.
    None,
    /// A marker existed but the swap never started; the live state
    /// was kept untouched.
    Aborted,
    /// The swap completed (now or in a previous interrupted run); the
    /// previous state lives at the returned path.
    Restored { pre_restore: PathBuf },
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreMarker {
    id: String,
    pre_restore_name: String,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// The `<YYYYMMDD-HHMMSS>` half of a snapshot id, local time.
fn stamp_of(ms: u64) -> String {
    match chrono::DateTime::from_timestamp_millis(ms as i64) {
        Some(instant) => instant
            .with_timezone(&chrono::Local)
            .format("%Y%m%d-%H%M%S")
            .to_string(),
        None => "19700101-000000".to_owned(),
    }
}

/// A snapshot id: timestamp plus 4 hex chars from a per-process mix
/// of time, pid, and a counter — unique in practice, and `create_dir`
/// arbitrates the rest.
fn new_id() -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let ms = now_ms();
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = DefaultHasher::new();
    (ms, std::process::id(), counter).hash(&mut hasher);
    format!("{}-{:04x}", stamp_of(ms), hasher.finish() as u16)
}

fn backups_root(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

/// A snapshot id must be a plain directory name — never a path.
fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.starts_with('.')
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
    {
        return Err("backup id must be a plain snapshot name.".to_owned());
    }
    Ok(())
}

fn sync_best_effort(path: &Path) {
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.sync_all();
    }
}

/// Snapshots the data directory (and the sandbox trees beside it)
/// into `backups/<id>` and answers the report: `id`, `path`,
/// `entries`, `bytes`, `database`, and the finished `lines` the
/// client prints. Retention pruning runs before the answer.
pub fn run(data_dir: &Path) -> Result<Value, String> {
    let _guard = CreatingGuard::acquire()?;
    create_snapshot(data_dir)
}

/// Single-flight guard: one snapshot build at a time per process.
/// RAII so a panicking build cannot wedge every later backup.
struct CreatingGuard;

impl CreatingGuard {
    fn acquire() -> Result<Self, String> {
        if CREATING.swap(true, Ordering::SeqCst) {
            return Err("A backup is already running.".to_owned());
        }
        Ok(Self)
    }
}

impl Drop for CreatingGuard {
    fn drop(&mut self) {
        CREATING.store(false, Ordering::SeqCst);
    }
}

fn create_snapshot(data_dir: &Path) -> Result<Value, String> {
    cleanup_staging(data_dir);
    let backup_root = backups_root(data_dir);
    std::fs::create_dir_all(&backup_root).map_err(|error| error.to_string())?;

    let id = new_id();
    let staging = backup_root.join(format!("{STAGING_PREFIX}{id}"));
    std::fs::create_dir(&staging).map_err(|error| error.to_string())?;
    let built = build_snapshot(data_dir, &staging, &id);
    let (entries, database, total) = match built {
        Ok(built) => built,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }
    };

    let manifest = Manifest {
        id: id.clone(),
        created_at_ms: now_ms(),
        bytes: total,
        entries: entries.len(),
        database: database.clone(),
    };
    let manifest_path = staging.join(MANIFEST_FILE);
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    sync_best_effort(&manifest_path);
    sync_best_effort(&staging);

    let target = backup_root.join(&id);
    std::fs::rename(&staging, &target).map_err(|error| error.to_string())?;
    sync_best_effort(&backup_root);

    let pruned = prune_retention(data_dir, keep_count(data_dir), &id);

    let mut lines = vec![
        ScreenLine::with(
            Tone::Success,
            format!("Backup written to {}", target.display()),
        ),
        ScreenLine::plain(format!("{} entries, {total} bytes", entries.len())),
    ];
    for entry in &entries {
        lines.push(ScreenLine::plain(format!(
            "{:<28} {:>12}",
            entry.name, entry.bytes
        )));
    }
    if let Some(outcome) = &database {
        lines.push(ScreenLine::with(
            Tone::Info,
            format!("openbutler.db image verified ({outcome})"),
        ));
    }
    if let Ok(deleted) = &pruned
        && !deleted.is_empty()
    {
        lines.push(ScreenLine::with(
            Tone::Info,
            format!(
                "Pruned {} old backup(s) beyond the retention limit.",
                deleted.len()
            ),
        ));
    }
    lines.push(ScreenLine::with(
        Tone::Info,
        "Restore with the host stopped: replace the data directory with this folder, and put `sandbox/` back beside it.",
    ));

    Ok(json!({
        "id": id,
        "path": target.to_string_lossy(),
        "entries": entries
            .iter()
            .map(|entry| json!({ "name": entry.name, "bytes": entry.bytes }))
            .collect::<Vec<_>>(),
        "bytes": total,
        "database": database,
        "lines": lines,
    }))
}

/// Builds one snapshot's contents into `staging`: DB image first
/// (verified), then every other top-level entry, then the sandbox
/// trees under `sandbox/`.
fn build_snapshot(
    data_dir: &Path,
    staging: &Path,
    id: &str,
) -> Result<(Vec<Entry>, Option<String>, u64), String> {
    let _ = id;
    let mut entries: Vec<Entry> = Vec::new();
    let mut database: Option<String> = None;

    let source_db = crate::ledger::db_path(data_dir);
    if source_db.is_file() {
        let image = staging.join("openbutler.db");
        vacuum_into(&source_db, &image)?;
        database = Some(verify_image(&image)?);
        entries.push(Entry {
            name: "openbutler.db".to_owned(),
            bytes: file_bytes(&image),
        });
    }

    for entry in std::fs::read_dir(data_dir).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if matches!(name.as_str(), "logs" | "backups") {
                continue;
            }
            let bytes = copy_tree(&entry.path(), &staging.join(&name))?;
            entries.push(Entry { name, bytes });
        } else if kind.is_file() {
            if is_runtime_file(&name) || name == RESTORE_MARKER_FILE {
                continue;
            }
            let bytes = std::fs::copy(entry.path(), staging.join(&name))
                .map_err(|error| error.to_string())?;
            entries.push(Entry { name, bytes });
        }
    }

    // The agent computer trees live BESIDE the data directory
    // (`<state>-sandbox/`), outside the loop above. They ride along
    // under `sandbox/` so a restore carries the accounts' actual
    // workspace data with the snapshot instead of orphaning it.
    let sandbox_tree = crate::sandbox::lifecycle::account_tree(data_dir);
    if sandbox_tree.is_dir() {
        let bytes = copy_tree(&sandbox_tree, &staging.join("sandbox"))?;
        entries.push(Entry {
            name: "sandbox".to_owned(),
            bytes,
        });
    }

    entries.sort_by(|left, right| left.name.cmp(&right.name));
    let total: u64 = entries.iter().map(|entry| entry.bytes).sum();
    Ok((entries, database, total))
}

/// The retention limit: the stored setting, or the default.
pub fn keep_count(data_dir: &Path) -> u64 {
    crate::settings::load_settings(data_dir)
        .ok()
        .and_then(|loaded| loaded.store.daemon.and_then(|daemon| daemon.backup_keep))
        .unwrap_or(DEFAULT_KEEP)
        .max(1)
}

/// Deletes snapshots beyond the newest `keep` (by creation time,
/// id as tiebreak — ids share a one-second stamp prefix, so name
/// order alone would prune by random suffix). The just-created
/// snapshot is never a candidate. Returns the deleted ids.
fn prune_retention(data_dir: &Path, keep: u64, protect_id: &str) -> Result<Vec<String>, String> {
    let mut infos = list_snapshots(data_dir)?;
    infos.sort_by(|left, right| {
        (right.created_at_ms, &right.id).cmp(&(left.created_at_ms, &left.id))
    });
    let mut deleted = Vec::new();
    for info in infos.iter().skip(keep as usize) {
        if info.id == protect_id {
            continue;
        }
        let path = backups_root(data_dir).join(&info.id);
        std::fs::remove_dir_all(&path).map_err(|error| error.to_string())?;
        deleted.push(info.id.clone());
    }
    Ok(deleted)
}

/// Every complete snapshot under `backups/`, newest first. Staging
/// directories and the restore stage never list. Legacy stamp
/// directories (no manifest) list unverified with a size-walk total.
pub fn list_snapshots(data_dir: &Path) -> Result<Vec<SnapshotInfo>, String> {
    let root = backups_root(data_dir);
    let mut infos = Vec::new();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Ok(infos);
    };
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        infos.push(snapshot_info(&path, &name));
    }
    infos.sort_by(|left, right| {
        (right.created_at_ms, &right.id).cmp(&(left.created_at_ms, &left.id))
    });
    Ok(infos)
}

fn snapshot_info(path: &Path, id: &str) -> SnapshotInfo {
    if let Ok(text) = std::fs::read_to_string(path.join(MANIFEST_FILE))
        && let Ok(manifest) = serde_json::from_str::<Manifest>(&text)
    {
        return SnapshotInfo {
            id: id.to_owned(),
            created_at_ms: Some(manifest.created_at_ms),
            bytes: manifest.bytes,
            verified: manifest.database.as_deref().map(|outcome| outcome == "ok"),
        };
    }
    SnapshotInfo {
        id: id.to_owned(),
        created_at_ms: legacy_created_ms(id),
        bytes: dir_bytes(path),
        verified: None,
    }
}

/// Parses the `<YYYYMMDD-HHMMSS>` prefix of a legacy stamp directory
/// name back to epoch milliseconds (local time, best effort).
fn legacy_created_ms(id: &str) -> Option<u64> {
    use chrono::TimeZone;
    let stamp = id.get(..15)?;
    let naive = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S").ok()?;
    let local = chrono::Local.from_local_datetime(&naive).single()?;
    u64::try_from(local.timestamp_millis()).ok()
}

fn dir_bytes(path: &Path) -> u64 {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => total += dir_bytes(&entry_path),
            Ok(kind) if kind.is_file() => total += file_bytes(&entry_path),
            _ => {}
        }
    }
    total
}

/// Answers the roster: `backups` rows plus the finished lines (the
/// schedule state rides along so one call shows the whole picture).
pub fn list(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let _: BackupListPayload = request.parse().map_err(|error| error.to_string())?;
    let infos = list_snapshots(data_dir)?;
    let schedule = crate::settings::load_settings(data_dir)
        .ok()
        .and_then(|loaded| loaded.store.daemon)
        .and_then(|daemon| daemon.backup_schedule);
    let mut lines = vec![ScreenLine::plain(format!(
        "backups: {} snapshot(s)",
        infos.len()
    ))];
    for info in &infos {
        let verdict = match info.verified {
            Some(true) => "verified",
            Some(false) => "UNVERIFIED",
            None => "legacy",
        };
        lines.push(ScreenLine::plain(format!(
            "  {:<24} {:>12} bytes  {verdict}",
            info.id, info.bytes
        )));
    }
    if infos.is_empty() {
        lines.push(ScreenLine::plain("No backups yet."));
    }
    lines.push(ScreenLine::plain(match &schedule {
        Some(schedule) if schedule.enabled => {
            format!("backup schedule: on (every {}s)", schedule.every_seconds)
        }
        _ => "backup schedule: off".to_owned(),
    }));
    Ok(json!({
        "backups": infos
            .iter()
            .map(|info| json!({
                "id": info.id,
                "createdAtMs": info.created_at_ms,
                "bytes": info.bytes,
                "verified": info.verified,
            }))
            .collect::<Vec<_>>(),
        "schedule": schedule.map(|schedule| json!({
            "enabled": schedule.enabled,
            "everySeconds": schedule.every_seconds,
        })),
        "lines": lines,
    }))
}

/// Deletes one named snapshot. An unknown id refuses; there is no
/// delete-all spelling.
pub fn delete(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: BackupDeletePayload = request.parse().map_err(|error| error.to_string())?;
    let id = payload.id.as_str();
    validate_id(id)?;
    let path = backups_root(data_dir).join(id);
    if !path.is_dir() {
        return Err(format!("No backup named {id}."));
    }
    std::fs::remove_dir_all(&path).map_err(|error| error.to_string())?;
    Ok(json!({
        "id": id,
        "lines": [ScreenLine::plain(format!("Backup {id} deleted."))],
    }))
}

/// Verifies one snapshot and arms its restore: writes the pending
/// marker (inside the data directory and beside it) and answers the
/// lines. The caller then shuts the host down; the swap itself runs
/// in `perform_pending_restore` with the host down.
pub fn restore_prepare(data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: BackupRestorePayload = request.parse().map_err(|error| error.to_string())?;
    let id = payload.id.as_str();
    validate_id(id)?;
    let snapshot = backups_root(data_dir).join(id);
    if !snapshot.is_dir() {
        return Err(format!("No backup named {id}."));
    }
    verify_snapshot(&snapshot, id)?;
    let pre_restore_name = format!(
        "{}.pre-restore-{id}-{}",
        data_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "openbutlerd".to_owned()),
        stamp_of(now_ms())
    );
    let marker = RestoreMarker {
        id: id.to_owned(),
        pre_restore_name,
    };
    let text = serde_json::to_string(&marker).map_err(|error| error.to_string())?;
    std::fs::write(data_dir.join(RESTORE_MARKER_FILE), &text).map_err(|error| error.to_string())?;
    std::fs::write(restore_sibling_marker_path(data_dir), &text)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "id": id,
        "lines": [
            ScreenLine::with(Tone::Success, format!("Restore armed for backup {id}.")),
            ScreenLine::plain(
                "The host restarts now on the restored state; the previous state is kept beside it."
                    .to_owned()
            ),
        ],
    }))
}

/// Proves a snapshot restorable before anything moves: manifest id
/// agrees when present, and the database image answers ok.
fn verify_snapshot(snapshot: &Path, id: &str) -> Result<(), String> {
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

fn restore_sibling_marker_path(data_dir: &Path) -> PathBuf {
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

/// Whether a scheduled snapshot is due: never before the process has
/// held the schedule for a full interval since the last snapshot
/// (or since boot, when there is none yet).
pub fn backup_due(last_created_ms: u64, now_ms: u64, every_seconds: u64) -> bool {
    now_ms.saturating_sub(last_created_ms) >= every_seconds.saturating_mul(1000)
}

fn newest_created_ms(data_dir: &Path) -> u64 {
    list_snapshots(data_dir)
        .ok()
        .and_then(|infos| infos.into_iter().next())
        .and_then(|info| info.created_at_ms)
        .unwrap_or_else(now_ms)
}

/// The scheduler loop: one tick a minute, snapshots through the same
/// `run` path a manual create uses (retention included), failures
/// audited under the scheduler actor and retried at the next due time.
pub async fn schedule_loop(data_dir: PathBuf) {
    let mut last_ms = newest_created_ms(&data_dir);
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let schedule = crate::settings::load_settings(&data_dir)
            .ok()
            .and_then(|loaded| loaded.store.daemon)
            .and_then(|daemon| daemon.backup_schedule)
            .filter(|schedule| schedule.enabled);
        let Some(schedule) = schedule else {
            continue;
        };
        let now = now_ms();
        if !backup_due(last_ms, now, schedule.every_seconds) {
            continue;
        }
        let dir = data_dir.clone();
        let outcome = tokio::task::spawn_blocking(move || run(&dir)).await;
        last_ms = now;
        let (result, code) = match outcome {
            Ok(Ok(_)) => ("ok", String::new()),
            Ok(Err(error)) => ("failed", error),
            Err(join_error) => ("failed", join_error.to_string()),
        };
        crate::audit::note(
            &data_dir,
            crate::audit::Evidence {
                event: "audit.backup_taken",
                actor: "scheduler",
                user: "",
                target: "",
                result,
                code: &code,
                source: "host",
            },
        );
    }
}

/// SQLite's own online copy: `VACUUM INTO` takes one consistent read of the
/// source and writes a fresh file, which the target must not already hold.
fn vacuum_into(source: &Path, image: &Path) -> Result<(), String> {
    store::vacuum_into(source, image)
}

/// The image must prove itself: an archive that does not open clean is
/// reported as an error, never as a finished backup.
fn verify_image(image: &Path) -> Result<String, String> {
    store::verify_image(image)
}

/// The store's own companions and runtime sockets never copy raw: the
/// database goes through `VACUUM INTO`, and a socket has no contents.
fn is_runtime_file(name: &str) -> bool {
    name == "openbutler.db"
        || name == "state.db"
        || name.ends_with("-wal")
        || name.ends_with("-shm")
        || name.ends_with(".sock")
}

/// Recursive copy that refuses to follow links: only regular files and
/// directories enter the snapshot, and the byte total feeds the report.
fn copy_tree(from: &Path, to: &Path) -> Result<u64, String> {
    std::fs::create_dir_all(to).map_err(|error| error.to_string())?;
    let mut bytes = 0;
    for entry in std::fs::read_dir(from).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_symlink() {
            continue;
        }
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            bytes += copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            bytes += std::fs::copy(entry.path(), &target).map_err(|error| error.to_string())?;
        }
    }
    Ok(bytes)
}

fn file_bytes(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|meta| meta.len())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    #[test]
    fn a_schedule_is_due_only_after_a_full_interval() {
        assert!(!super::backup_due(0, 299_999, 300));
        assert!(super::backup_due(0, 300_000, 300));
        assert!(super::backup_due(1_000, 301_000, 300));
        assert!(!super::backup_due(1_000, 300_999, 300));
    }
}
