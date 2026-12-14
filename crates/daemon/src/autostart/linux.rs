//! Linux: a systemd user unit login entry.

use super::{Entry, EntryKind};
use crate::process_run::output_with_timeout;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one `systemctl --user` call may take — `disable --now`
/// stopping a unit legitimately takes seconds; a stalled bus never
/// answers at all.
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(15);

/// The unit name this product owns.
pub const UNIT: &str = "openbutler.service";
/// The executor unit's own name, beside the host's.
pub const EXECUTOR_UNIT: &str = "openbutler-executor.service";

/// The unit name an entry kind owns.
pub fn unit_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Host => UNIT,
        EntryKind::Executor => EXECUTOR_UNIT,
    }
}

/// The unit text.
pub fn unit(entry: &Entry) -> String {
    let description = match entry.kind {
        EntryKind::Host => "OpenButler host",
        EntryKind::Executor => "OpenButler executor",
    };
    format!(
        "[Unit]\nDescription={description}\n\n[Service]\nType=simple\nExecStart={}\nRestart=on-failure\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n",
        entry.command_line()
    )
}

/// Where the unit lives under a config directory (`$XDG_CONFIG_HOME` or
/// `~/.config`).
pub fn unit_path(config_dir: &Path, kind: EntryKind) -> PathBuf {
    config_dir
        .join("systemd")
        .join("user")
        .join(unit_name(kind))
}

/// Writes the unit file and nothing else: enabling it is a separate step,
/// so a test can pin the text without a running user session.
pub fn write_unit(config_dir: &Path, entry: &Entry) -> Result<PathBuf, String> {
    let path = unit_path(config_dir, entry.kind);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(&path, unit(entry)).map_err(|error| error.to_string())?;
    Ok(path)
}

/// Writes the unit and enables it for the next login, without
/// starting it now (registration from inside a running serve must
/// not spawn a competing instance beside the lock holder).
pub fn register(config_dir: &Path, entry: &Entry) -> Result<(), String> {
    write_unit(config_dir, entry)?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", unit_name(entry.kind)])
}

/// Writes the unit and enables it for the next login.
pub fn install(config_dir: &Path, entry: &Entry) -> Result<(), String> {
    register(config_dir, entry)?;
    systemctl(&["enable", "--now", unit_name(entry.kind)])
}

/// Removes the unit, whether or not it was there. Idempotent: a unit that
/// is already gone is success, not an error.
pub fn remove(config_dir: &Path, kind: EntryKind) -> Result<bool, String> {
    // Disabling a unit that was never enabled is not an error either.
    let _ = systemctl(&["disable", "--now", unit_name(kind)]);
    let removed = match std::fs::remove_file(unit_path(config_dir, kind)) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.to_string()),
    };
    let _ = systemctl(&["daemon-reload"]);
    Ok(removed)
}

fn systemctl(arguments: &[&str]) -> Result<(), String> {
    let mut command = std::process::Command::new("systemctl");
    command.arg("--user").args(arguments);
    let output =
        output_with_timeout(&mut command, SYSTEMCTL_TIMEOUT).map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// `$XDG_CONFIG_HOME`, else `~/.config`: the directory systemd reads user
/// units from.
#[cfg(target_os = "linux")]
pub(crate) fn config_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "HOME is not set; cannot place the user unit.".to_owned())?;
    Ok(PathBuf::from(home).join(".config"))
}
