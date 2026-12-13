//! The swap: replace the running binary only on command.

use std::path::Path;

/// The command that starts a replacing host: `run --handover` everywhere a
/// live host is being replaced (the update swap and the warm restart), so
/// the contender waits out the lock instead of refusing. One builder so
/// both paths carry the same arguments, and one test pins them.
pub(super) fn replacing_host_command(exe: &Path) -> std::process::Command {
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
pub(crate) fn make_executable(path: &std::path::Path) -> Result<(), String> {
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

/// Swap a staged binary into place, keeping the previous build beside
/// it: rename the running binary aside first (the Windows answer to a
/// locked executable), copy the staged build in, and roll back on any
/// failure. Returns the backup path.
pub(crate) fn swap_binary(exe: &Path, staged: &Path) -> Result<std::path::PathBuf, String> {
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
    Ok(backup)
}

/// Restores a backup from [`swap_binary`] over whatever sits at `exe`.
pub(crate) fn restore_binary(exe: &Path, backup: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(exe);
    std::fs::rename(backup, exe).map_err(|error| error.to_string())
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
    let backup = swap_binary(exe, staged)?;
    // Handover mode: this process still holds the start lock while it
    // shuts down, and the replacement must wait it out instead of
    // refusing with "already running" (the swap would abort).
    let child = match replacing_host_command(exe).spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = restore_binary(exe, &backup);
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
