//! The sink: writer thread, level state and rotation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, mpsc};

use super::Level;
use super::record::Rotation;

/// Records one writer queue can hold before drops start counting. Sized
/// for a burst (startup lines, a failing turn's storm) without letting a
/// wedged disk grow the daemon's memory.
pub(super) const QUEUE_RECORDS: usize = 1024;

/// How long `flush` waits for the writer to drain what was already sent.
pub(super) const FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// One job for the writer thread. `Sync` crosses the same queue as a line,
/// so answering it proves every earlier record is already on disk — the
/// FIFO is the flush guarantee.
pub(super) enum Job {
    Line(String),
    Sync(mpsc::Sender<()>),
}

/// The writer half: the queue's sender plus the drop counter. Cloned into
/// every logger bound to the same file, so the level gate and the counters
/// stay process-wide for one log.
#[derive(Clone)]
pub(super) struct LogWriter {
    pub(super) tx: mpsc::SyncSender<Job>,
    pub(super) dropped: Arc<AtomicU64>,
}

impl LogWriter {
    pub(super) fn flush(&self) {
        let (ack, done) = mpsc::channel::<()>();
        // Blocking on purpose: flush is called at shutdown, where waiting
        // for the disk beats losing the last records.
        if self.tx.send(Job::Sync(ack)).is_ok() {
            let _ = done.recv_timeout(FLUSH_TIMEOUT);
        }
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// The runtime level state every clone of one logger shares: the global
/// threshold, the per-category overrides, and whether this logger writes
/// at all (the host's default logger before `set_logger` writes nothing).
pub(super) struct LevelState {
    pub(super) enabled: AtomicBool,
    pub(super) global: AtomicU8,
    pub(super) per_category: RwLock<std::collections::HashMap<String, u8>>,
}

impl LevelState {
    pub(super) fn at(level: Level) -> Self {
        Self {
            enabled: AtomicBool::new(true),
            global: AtomicU8::new(level.order()),
            per_category: RwLock::new(std::collections::HashMap::new()),
        }
    }

    pub(super) fn threshold(&self, category: &str) -> u8 {
        self.per_category
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(category)
            .copied()
            .unwrap_or_else(|| self.global.load(Ordering::Relaxed))
    }
}

pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("openbutler.log")
}

/// `OPENBUTLER_LOG_LEVEL`, defaulting to `info` like the source.
pub(super) fn env_level() -> Level {
    std::env::var("OPENBUTLER_LOG_LEVEL")
        .ok()
        .and_then(|value| Level::parse(&value.to_lowercase()))
        .unwrap_or(Level::Info)
}

/// Spawns the writer thread for `path` and returns its writer handle.
/// One thread per log file; it outlives every caller and stops when the
/// process does.
pub(super) fn start_writer(path: PathBuf) -> LogWriter {
    let (tx, rx) = mpsc::sync_channel::<Job>(QUEUE_RECORDS);
    let dropped = Arc::new(AtomicU64::new(0));
    let _ = std::thread::Builder::new()
        .name("openbutler-log".to_owned())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                match job {
                    Job::Line(line) => append_rotated(&path, &line, Rotation::production()),
                    Job::Sync(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
    LogWriter { tx, dropped }
}

/// Appends one line, rotating at the rotation's size and keeping its
/// older segments (the shift replaces the oldest). A failed write never
/// fails the caller.
pub(super) fn append_rotated(path: &Path, line: &str, rotation: Rotation) {
    if let Some(parent) = path.parent() {
        let _ = crate::config::ensure_private_dir(parent);
    }
    let too_big = std::fs::metadata(path)
        .map(|meta| meta.len() + line.len() as u64 + 1 > rotation.max_bytes)
        .unwrap_or(false);
    if too_big && rotation.keep > 0 {
        for index in (1..=rotation.keep).rev() {
            let from = if index == 1 {
                path.to_path_buf()
            } else {
                PathBuf::from(format!("{}.{}", path.display(), index - 1))
            };
            let to = format!("{}.{}", path.display(), index);
            if from.exists() {
                // Replacing the target is the eviction: the ring never
                // grows past keep + 1 files.
                let _ = std::fs::rename(&from, &to);
            }
        }
    }
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        let _ = writeln!(file, "{line}");
    }
}
