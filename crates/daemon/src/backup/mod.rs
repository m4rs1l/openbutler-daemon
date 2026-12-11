//! `admin.backup`: a consistent snapshot of the host's data directory.
//!
//! The snapshot is the host's own work — backend-owned: a client asks over
//! the local pipe and prints the lines composed here. `openbutler.db` is copied
//! through SQLite's `VACUUM INTO`, one consistent transaction out of a
//! database the daemon is actively writing, and the image answers
//! `PRAGMA integrity_check` before it counts as written. Every other
//! top-level entry is copied byte-for-byte; symlinks are skipped, so a link
//! inside the data directory can never pull outside content into the
//! archive. The agent computer trees live BESIDE the data directory
//! (`<state>-sandbox/`) and ride along under `sandbox/` inside the
//! snapshot — without them a restore would resurrect accounts whose
//! computers come back empty while the real trees stay orphaned.
//! Volatile and recursive trees stay out: `logs/`, the socket
//! files, the `-wal`/`-shm` companions (already folded into the image) and
//! the `backups/` directory itself.
//!
//! Restore is deliberately manual and documented in the README: the host
//! must be stopped before its data directory is replaced, which no live
//! action may do.

pub(crate) mod store;

use std::path::{Path, PathBuf};

use openbutler_protocol::{ScreenLine, Tone};
use serde_json::{Value, json};

/// One copied top-level entry: its name in the snapshot and its byte total.
struct Entry {
    name: String,
    bytes: u64,
}

/// Snapshots the data directory into `backups/<stamp>` and answers the
/// report: `path`, `entries`, `bytes`, `database`, and the finished `lines`
/// the client prints.
pub fn run(data_dir: &Path) -> Result<Value, String> {
    let backup_root = data_dir.join("backups");
    std::fs::create_dir_all(&backup_root).map_err(|error| error.to_string())?;
    let target = unique_target(&backup_root)?;

    let mut entries: Vec<Entry> = Vec::new();
    let mut database: Option<String> = None;

    // The store first: `VACUUM INTO` reads one consistent transaction from
    // the live database (WAL included) and writes one self-contained file
    // that needs no companions.
    let source_db = crate::ledger::db_path(data_dir);
    if source_db.is_file() {
        let image = target.join("openbutler.db");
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
            // A link never drags outside content into the archive.
            continue;
        }
        if kind.is_dir() {
            if matches!(name.as_str(), "logs" | "backups") {
                continue;
            }
            let bytes = copy_tree(&entry.path(), &target.join(&name))?;
            entries.push(Entry { name, bytes });
        } else if kind.is_file() {
            if is_runtime_file(&name) {
                continue;
            }
            let bytes = std::fs::copy(entry.path(), target.join(&name))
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
        let bytes = copy_tree(&sandbox_tree, &target.join("sandbox"))?;
        entries.push(Entry {
            name: "sandbox".to_owned(),
            bytes,
        });
    }

    entries.sort_by(|left, right| left.name.cmp(&right.name));
    let total: u64 = entries.iter().map(|entry| entry.bytes).sum();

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
    lines.push(ScreenLine::with(
        Tone::Info,
        "Restore with the host stopped: replace the data directory with this folder, and put `sandbox/` back beside it.",
    ));

    Ok(json!({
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

/// One directory per second of wall time. A second ask inside the same
/// second gets its own suffix instead of merging into the first, and
/// `create_dir` is the arbiter, so two concurrent asks cannot share a
/// target. The suffix is bounded: a failing create that is neither
/// "already exists" nor a permission problem must surface, not loop.
fn unique_target(backup_root: &Path) -> Result<PathBuf, String> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    for suffix in 0..1000u32 {
        let name = if suffix == 0 {
            stamp.clone()
        } else {
            format!("{stamp}-{suffix}")
        };
        let candidate = backup_root.join(name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("The backup directory could not be created: the same second is full.".to_owned())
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
