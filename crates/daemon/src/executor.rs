//! Origin subscriptions: which executor is listening for which origin.
//!
//! In-memory only (spec: remote client executor, faz8a task 3): the
//! registry never persists and never holds secrets — a slot exists
//! exactly while the origin's connection does. One live executor per
//! origin: a newer subscribe displaces the older handle, which closes
//! its channel, so the displaced pump exits on its next receive
//! instead of stealing jobs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use openbutler_protocol::job::{ClassifyAnswer, JobOutput, JobResult};
use tokio::sync::{mpsc, oneshot};

/// The pinned failure for a workspace whose origin never answers
/// (spec: remote client executor, faz8a task 5) — produced at route
/// time and reused verbatim when a classify probe dies mid-flight.
pub const MISSING_ORIGIN_SENTENCE: &str = "The origin machine for this workspace is offline: start its executor with openbutler executor start.";

/// What a subscribed origin's connection carries: the outbound lane the
/// daemon writes commands on, and the three waiter maps the pump
/// completes — job results, streamed output chunks, and classify
/// probes, each keyed the way the pump reads them.
#[derive(Debug, Clone)]
pub struct OriginHandle {
    /// Daemon → origin frames (`job.offer`, `job.cancel`, …). Frames
    /// are newline-terminated JSON, the door's own framing.
    pub to_origin: mpsc::UnboundedSender<Vec<u8>>,
    /// In-flight jobs; the pump completes each on its `job.result`.
    pub pending: Arc<Mutex<HashMap<String, oneshot::Sender<JobResult>>>>,
    /// In-flight output lanes; the pump feeds each `job.output` chunk
    /// until the job's result ends the set.
    pub outputs: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<JobOutput>>>>,
    /// In-flight classify probes keyed by frame id; the pump completes
    /// each on its `job.classify` echo.
    pub probes: Arc<Mutex<HashMap<String, oneshot::Sender<ClassifyAnswer>>>>,
}

/// One slot per origin id.
#[derive(Debug, Default)]
pub struct OriginRegistry {
    slots: Mutex<HashMap<String, OriginHandle>>,
}

impl OriginRegistry {
    /// Registers `handle` for `origin`, displacing any older slot: the
    /// displaced handle drops here, its channel closes, and the old
    /// pump ends — newest wins, never two live executors for one
    /// origin.
    pub fn subscribe(&self, origin: &str, handle: OriginHandle) {
        let displaced = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.insert(origin.to_owned(), handle)
        };
        // Dropping outside the lock: the channel closes as soon as the
        // displaced pump observes it, with no lock held across that.
        drop(displaced);
    }

    /// The live handle for `origin`, if an executor is subscribed.
    pub fn get(&self, origin: &str) -> Option<OriginHandle> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.get(origin).cloned()
    }

    /// Removes the slot when the origin's connection ends.
    pub fn drop_origin(&self, origin: &str) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.remove(origin);
    }

    /// Removes the slot only while it is still `sender`'s — the pump's
    /// exit path. A newer subscribe must never lose its slot to an
    /// older connection's teardown (re-subscribe during disconnect).
    pub fn drop_origin_if_current(&self, origin: &str, sender: &mpsc::UnboundedSender<Vec<u8>>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slots
            .get(origin)
            .is_some_and(|handle| handle.to_origin.same_channel(sender))
        {
            slots.remove(origin);
        }
    }
}

/// Closes every waiter a dead pump owed: the maps drain, each sender
/// drops, and every awaiting call fails immediately instead of waiting
/// out its timeout (spec: a disconnect fails with the pinned sentence).
pub fn drain_waiters(handle: &OriginHandle) {
    handle
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
    handle
        .outputs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
    handle
        .probes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
}

/// The process-global registry the connection pump and the job router
/// share — no reference threading through `Host`.
pub fn registry() -> &'static OriginRegistry {
    static REGISTRY: OnceLock<OriginRegistry> = OnceLock::new();
    REGISTRY.get_or_init(OriginRegistry::default)
}

/// Where a call with this workspace origin runs (spec: remote client
/// executor, faz8a task 4).
#[derive(Debug)]
pub enum RouteDecision {
    /// This daemon's own machine — or a legacy record with no origin.
    Local,
    /// A subscribed origin's live pump.
    Remote(OriginHandle),
    /// The origin is known but no executor answered: the caller
    /// produces the pinned missing-origin sentence.
    Offline,
}

/// Picks the backend for a workspace origin. Pure: registry reads
/// only — the daemon's own machine and the empty origins legacy
/// records carry never route remote.
pub fn route_origin(
    origin: &str,
    daemon_origin: &str,
    executors: &OriginRegistry,
) -> RouteDecision {
    if origin.is_empty() || origin == daemon_origin {
        return RouteDecision::Local;
    }
    match executors.get(origin) {
        Some(handle) => RouteDecision::Remote(handle),
        None => RouteDecision::Offline,
    }
}

// --- the origin executor's local lifecycle (faz8b task1) ---------------
//
// The serve owns `executor.lock` for its whole life. The lock is an
// OS advisory lock: the kernel releases it the moment the process
// dies, so a crashed executor can never leave a stale "running"
// behind, and no pid-reuse check is needed to tell the two apart.
// The serve holds `executor.lock` for its life (single instance) and
// records its pid in the plain `executor.pid` (probes and signals).

/// Windows `ERROR_LOCK_VIOLATION` (os error33): opening a file another
/// process holds a byte-range lock on fails with this code. Unix never
/// answers with it — flock does not block the open — so the arm is a
/// no-op there.
const ERROR_LOCK_VIOLATION: i32 = 33;

/// The lock file inside the data directory.
pub fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join("executor.lock")
}

/// What the local lifecycle answers, with the fixed copy each state
/// renders (cause-keyed: one sentence per cause, here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleStatus {
    /// The serve holds the lock; the pid is its display/signaling id.
    Running(u64),
    /// No serve holds the lock (never started, or the process died).
    Stopped,
}

impl LifecycleStatus {
    /// The sentence for this state, on stdout for `--status`.
    pub fn sentence(self) -> String {
        match self {
            LifecycleStatus::Running(pid) => {
                format!("Background executor running (pid {pid}).")
            }
            LifecycleStatus::Stopped => "Background executor is not running.".to_owned(),
        }
    }
}

fn open_lock(data_dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path(data_dir))
}

/// The pid file: plain and readable by every probe. The lock file
/// stays the serve's alone — a held lock file is not safely openable
/// by other processes on every platform, so no probe ever touches it.
pub fn pid_path(data_dir: &Path) -> PathBuf {
    data_dir.join("executor.pid")
}

fn read_pid_file(data_dir: &Path) -> Option<u64> {
    std::fs::read_to_string(pid_path(data_dir))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn write_pid_file(data_dir: &Path, pid: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(pid_path(data_dir), format!("{pid}\n"))
}

/// Whether `pid` is alive AND really this binary — the pid file is
/// data, not proof: a crashed run's leftover and a pid the OS reused
/// for another process both read as false.
fn is_executor_process(pid: u64) -> bool {
    let Ok(mut system) = sysinfo::System::new() else {
        return false;
    };
    let target = sysinfo::Pid::from_u32(pid as u32);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    let Some(process) = system.process(target) else {
        return false;
    };
    let name = process.name().to_string_lossy().to_lowercase();
    name == "openbutlerd" || name == "openbutlerd.exe"
}

/// The status probe: the pid file names the serve and the process is
/// verified — the lock file is never opened here.
pub fn status(data_dir: &Path) -> LifecycleStatus {
    match read_pid_file(data_dir) {
        Some(pid) if is_executor_process(pid) => LifecycleStatus::Running(pid),
        _ => LifecycleStatus::Stopped,
    }
}

/// The serve's entry: take the lock, record the pid, park until the
/// process is signaled. Faz8b task2 replaces the park with the dial.
pub fn serve(data_dir: &Path) -> Result<(), String> {
    use fs2::FileExt;
    let file = match open_lock(data_dir) {
        Ok(file) => file,
        // Windows denies opening a held lock file at all (os error33,
        // ERROR_LOCK_VIOLATION, or the mapped PermissionDenied): someone
        // else serves — the same refusal, with the pid we recorded.
        Err(error)
            if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION)
                || error.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            let pid = read_pid_file(data_dir).unwrap_or(0);
            return Err(format!(
                "The origin executor is already running (pid {pid})."
            ));
        }
        Err(error) => return Err(format!("the executor lock: {error}")),
    };
    match file.try_lock_exclusive() {
        Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock
                || error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) =>
        {
            let pid = read_pid_file(data_dir).unwrap_or(0);
            return Err(format!(
                "The origin executor is already running (pid {pid})."
            ));
        }
        Err(error) => return Err(format!("the executor lock: {error}")),
        Ok(()) => {}
    }
    write_pid_file(data_dir, u64::from(std::process::id()))
        .map_err(|error| format!("the executor pid: {error}"))?;
    // Park: the lock file handle stays open in `file` for the whole
    // life of this process — dropping it (or the process dying)
    // releases the lock. Faz8b task2 replaces this loop with the dial.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
}

/// `--shutdown`: signal the verified serve and clear the pid file.
/// An unverifiable pid (crash leftover, OS reuse) is never signaled.
pub fn shutdown(data_dir: &Path) -> Result<LifecycleStatus, String> {
    let Some(pid) = read_pid_file(data_dir) else {
        return Ok(LifecycleStatus::Stopped);
    };
    if !is_executor_process(pid) {
        let _ = std::fs::remove_file(pid_path(data_dir));
        return Ok(LifecycleStatus::Stopped);
    }
    let Ok(mut system) = sysinfo::System::new() else {
        return Ok(LifecycleStatus::Stopped);
    };
    let target = sysinfo::Pid::from_u32(pid as u32);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    let Some(process) = system.process(target) else {
        let _ = std::fs::remove_file(pid_path(data_dir));
        return Ok(LifecycleStatus::Stopped);
    };
    if !process.kill() {
        let _ = std::fs::remove_file(pid_path(data_dir));
        return Ok(LifecycleStatus::Stopped);
    }
    // Wait for the death to land, then clear the pid file so the next
    // start writes fresh.
    for _ in 0..100 {
        if !is_executor_process(pid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(pid_path(data_dir));
    Ok(LifecycleStatus::Running(pid))
}
