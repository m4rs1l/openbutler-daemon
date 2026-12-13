//! Host lifecycle driven by the plane: start, stop, restart.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::{clear_user_stopped, mark_user_stopped};
use crate::{start_lock, update};

/// Start the host if it is down. The spawn is the same guarded primitive
/// the update swap uses: this binary, `run`, name-checked.
pub async fn start_host(data_dir: &Path) -> Result<Value, String> {
    // Any start supersedes a previous operator stop.
    clear_user_stopped(data_dir)?;
    if let Some(pid) = start_lock::host_pid(data_dir).await {
        return Ok(
            json!({ "sentence": format!("The host is already running (pid {pid})."), "pid": pid }),
        );
    }
    let exe = std::env::current_exe()
        .map_err(|error| format!("Could not locate the supervisor's own build: {error}"))?;
    update::spawn_for_restart(&exe)?;
    let pid = wait_for_pid(data_dir, true).await?;
    Ok(json!({ "sentence": format!("The host started (pid {pid})."), "pid": pid }))
}

/// Stop the running host: signal it, then wait for it to leave the lock.
pub async fn stop_host(data_dir: &Path) -> Result<Value, String> {
    let Some(pid) = start_lock::host_pid(data_dir).await else {
        return Ok(json!({ "sentence": "The host is not running.", "pid": Value::Null }));
    };
    // The operator's stop, recorded before the signal lands: if the
    // marker cannot be written the stop does not happen at all,
    // so the health pass can never undo a stop nobody recorded.
    mark_user_stopped(data_dir)?;
    terminate(pid)?;
    let stopped = wait_for_gone(pid).await;
    if !stopped {
        return Err(format!("The host (pid {pid}) did not stop in time."));
    }
    Ok(json!({ "sentence": format!("The host stopped (pid {pid})."), "pid": pid }))
}

/// Stop the host if it runs, then start it: a dead host comes back
/// through this door, which is the point of the plane.
pub async fn restart_host(data_dir: &Path) -> Result<Value, String> {
    if let Some(pid) = start_lock::host_pid(data_dir).await {
        terminate(pid)?;
        if !wait_for_gone(pid).await {
            return Err(format!("The host (pid {pid}) did not stop in time."));
        }
    }
    let started = start_host(data_dir).await?;
    Ok(json!({
        "sentence": format!("The host restarted (pid {}).", started["pid"]),
        "pid": started["pid"],
    }))
}

/// Signal one process: SIGTERM on unix (the host drains cleanly),
/// TerminateProcess on Windows - same call in `sysinfo`.
fn terminate(pid: u32) -> Result<(), String> {
    let Ok(mut system) = sysinfo::System::new() else {
        return Err("The process table is unavailable.".to_owned());
    };
    system.refresh_processes(
        sysinfo::ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(pid)]),
        true,
    );
    match system.process(sysinfo::Pid::from_u32(pid)) {
        Some(process) if process.kill() => Ok(()),
        Some(_) => Err(format!("The host (pid {pid}) refused the signal.")),
        None => Ok(()),
    }
}

/// Poll until the host holds the lock (started) or leaves it (stopped).
async fn wait_for_pid(data_dir: &Path, appear: bool) -> Result<u32, String> {
    for _ in 0..80 {
        match start_lock::host_pid(data_dir).await {
            Some(pid) if appear => return Ok(pid),
            None if !appear => return Ok(0),
            _ => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
    Err(if appear {
        "The host did not come up.".to_owned()
    } else {
        "The host did not leave the lock.".to_owned()
    })
}

async fn wait_for_gone(pid: u32) -> bool {
    // A draining host cancels its waits and can take a while to leave;
    // twenty-five seconds is the window before the plane reports failure.
    for _ in 0..100 {
        let Ok(mut system) = sysinfo::System::new() else {
            return false;
        };
        system.refresh_processes(
            sysinfo::ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(pid)]),
            true,
        );
        if system.process(sysinfo::Pid::from_u32(pid)).is_none() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}
