//! Relaunching this host binary for warm restarts. The product update swap
//! itself lives in the apply helper (`helper.rs`); this module only owns
//! the handover command both paths share.

use std::path::Path;

/// The command that starts a replacing host: `run --handover` everywhere a
/// live host is being replaced, so the contender waits out the lock instead
/// of refusing. One builder so both paths carry the same arguments.
pub(crate) fn replacing_host_command(exe: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command.arg("run").arg("--handover");
    command
}

/// Start this same binary as the next host. The child blocks on the start
/// lock this host holds and boots the moment the shutdown releases it; its
/// status is reaped on a thread of its own. Only the daemon's own binary
/// may be relaunched — anything else refuses with a sentence.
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
