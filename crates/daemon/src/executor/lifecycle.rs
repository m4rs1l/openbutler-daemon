//! The origin executor's local lifecycle (faz8b task1).
//!
//! The serve owns `executor.lock` for its whole life. The lock is an
//! OS advisory lock: the kernel releases it the moment the process
//! dies, so a crashed executor can never leave a stale "running"
//! behind, and no pid-reuse check is needed to tell the two apart.
//! The serve holds `executor.lock` for its life (single instance) and
//! records its pid in the plain `executor.pid` (probes and signals).

use std::path::{Path, PathBuf};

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

/// The jobs-state file: which jobs this serve is currently running,
/// written by the pump so a later update invocation can refuse to
/// swap the binary under live work. Data, not proof — readers verify
/// the pid is this serve's live pid before trusting the list.
pub fn jobs_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("executor-jobs.json")
}

/// Records the currently running job ids for this process (atomic
/// temp-plus-rename, like every other state write here).
pub fn write_jobs_state(data_dir: &Path, running: &[String]) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|error| error.to_string())?;
    let text = serde_json::json!({
        "pid": u64::from(std::process::id()),
        "jobs": running,
    })
    .to_string();
    let staging = data_dir.join("executor-jobs.json.tmp");
    std::fs::write(&staging, text).map_err(|error| error.to_string())?;
    std::fs::rename(&staging, jobs_state_path(data_dir)).map_err(|error| error.to_string())
}

fn read_jobs_state(data_dir: &Path) -> Option<(u64, Vec<String>)> {
    let text = std::fs::read_to_string(jobs_state_path(data_dir)).ok()?;
    let state: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pid = state.get("pid")?.as_u64()?;
    let jobs = state
        .get("jobs")?
        .as_array()
        .map(|jobs| {
            jobs.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some((pid, jobs))
}

/// Whether the running serve's jobs state is known-fresh: the file
/// parses, names the pid file's pid, and that pid lives.
pub fn jobs_state_known(data_dir: &Path) -> bool {
    match read_jobs_state(data_dir) {
        Some((pid, _)) => read_pid_file(data_dir) == Some(pid) && pid_alive(pid),
        None => false,
    }
}

/// The jobs the live serve reports running: the state file's pid must
/// be the pid file's pid and that process must still exist. Anything
/// else — missing, stale, reused — reads as idle.
pub fn jobs_running(data_dir: &Path) -> Vec<String> {
    match read_jobs_state(data_dir) {
        Some((pid, jobs)) if read_pid_file(data_dir) == Some(pid) && pid_alive(pid) => jobs,
        _ => Vec::new(),
    }
}

/// Whether any process currently holds `pid` (identity is the pid
/// file's business; this only asks liveness).
fn pid_alive(pid: u64) -> bool {
    let Ok(mut system) = sysinfo::System::new() else {
        return false;
    };
    let target = sysinfo::Pid::from_u32(pid as u32);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    system.process(target).is_some()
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
    // Identity by executable path stem OR process name, either
    // signal sufficing: Linux truncates comm to 15 chars
    // (`openbutler-exec` for the standalone binary) and test
    // harnesses may run hashed binary copies whose stems carry a
    // hash suffix — name and stem each miss one of those shapes,
    // together they cover every platform's spelling.
    let stem = process
        .exe()
        .and_then(|path| path.file_stem())
        .map(|stem| stem.to_string_lossy().to_lowercase());
    let name = process.name().to_string_lossy().to_lowercase();
    let stem_ok = stem
        .as_deref()
        .map(|stem| {
            stem == "openbutlerd"
                || stem == "openbutler-executor"
                || stem.starts_with("openbutlerd-")
                || stem.starts_with("openbutler-executor-")
        })
        .unwrap_or(false);
    stem_ok
        || name == "openbutlerd"
        || name == "openbutlerd.exe"
        || name == "openbutler-executor"
        || name == "openbutler-executor.exe"
        || name == "openbutler-exec"
}

/// The status probe: the pid file names the serve and the process is
/// verified — the lock file is never opened here.
pub fn status(data_dir: &Path) -> LifecycleStatus {
    match read_pid_file(data_dir) {
        Some(pid) if is_executor_process(pid) => LifecycleStatus::Running(pid),
        _ => LifecycleStatus::Stopped,
    }
}

/// The serve's entry: take the lock, record the pid, dial the door,
/// authenticate, subscribe, and pump until it closes (faz8b task2).
pub async fn serve(data_dir: &Path) -> Result<(), String> {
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
    // First start under the standard layout registers the executor's
    // own sign-in entry, the way the host provisions its supervisor:
    // reported, never fatal, because the serve runs either way.
    if let Ok(exe) = std::env::current_exe()
        && let Err(error) = crate::autostart::ensure_executor_entry(data_dir, &exe)
    {
        eprintln!("openbutler-executor: start-at-sign-in was not registered: {error}");
    }
    // Hold the lock (`file`) for the whole dial: the pump below is this
    // process's life. A clean end or a refusal both return here; the
    // process exit releases the lock, and the pid file is cleared so
    // the next status reads the truth.
    let result = super::dial::dial_and_subscribe(data_dir).await;
    let _ = std::fs::remove_file(pid_path(data_dir));
    result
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
