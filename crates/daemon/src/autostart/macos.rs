//! macOS: a launchd LaunchAgent login entry. The module compiles
//! everywhere so its pure builders are pinned by tests on every
//! platform; only the call sites are macos-only.

use super::{Entry, EntryKind};
use crate::process_run::output_with_timeout;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long `id -u` may take: a local identity lookup that answers
/// at once on a healthy system.
const ID_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one `launchctl` call may take to load or unload a job.
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(10);

/// The label launchd knows this product by; the plist file carries it
/// too, so the file on disk is ours by name.
pub const LABEL: &str = "com.openbutler.daemon";
/// The executor agent's own label, beside the host's.
pub const EXECUTOR_LABEL: &str = "com.openbutler.executor";

/// The label an entry kind owns.
pub fn label_for(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Host => LABEL,
        EntryKind::Executor => EXECUTOR_LABEL,
    }
}

/// The agent's plist path under a home directory (pure, so the layout
/// is pinned without reading the environment).
pub fn plist_path_in(home: &Path) -> PathBuf {
    plist_path_in_for(home, LABEL)
}

/// The plist path for one label under a home directory.
pub fn plist_path_in_for(home: &Path, label: &str) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist"))
}

/// The agent's plist path under this machine's home directory.
pub fn plist_path() -> Result<PathBuf, String> {
    plist_path_for(EntryKind::Host)
}

/// The plist path for one entry kind under this machine's home.
pub fn plist_path_for(kind: EntryKind) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "HOME is not set; cannot place the launch agent.".to_owned())?;
    Ok(plist_path_in_for(Path::new(&home), label_for(kind)))
}

/// XML-escapes the characters a path may carry into a `<string>`.
fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The plist text. `RunAtLoad` starts the host at login (and at
/// bootstrap, the way `enable --now` does on systemd); `KeepAlive` with
/// `SuccessfulExit = false` brings it back after a crash, which is the
/// launchd spelling of `Restart=on-failure`.
pub fn plist(entry: &Entry) -> String {
    let mut arguments = format!(
        "    <string>{}</string>",
        escape(&entry.program.display().to_string())
    );
    for argument in &entry.arguments {
        arguments.push_str(&format!("\n    <string>{}</string>", escape(argument)));
    }
    let text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             <key>Label</key>\n\
             <string>{label}</string>\n\
             <key>ProgramArguments</key>\n\
             <array>\n\
             {arguments}\n\
             </array>\n\
             <key>RunAtLoad</key>\n\
             <true/>\n\
             <key>KeepAlive</key>\n\
             <dict>\n\
             <key>SuccessfulExit</key>\n\
             <false/>\n\
             </dict>\n\
             </dict>\n\
             </plist>\n",
        label = label_for(entry.kind),
        arguments = arguments
    );
    text.replace(
        "</plist>",
        "<key>ThrottleInterval</key>\n             <integer>10</integer>\n             </plist>",
    )
}

/// The `launchctl` arguments that register the agent: replace a
/// previous registration first (bootout fails when nothing is loaded,
/// which is the state we want), then bootstrap the file.
pub fn bootstrap_arguments(domain: &str, plist: &Path) -> Vec<String> {
    vec![
        "bootstrap".to_owned(),
        domain.to_owned(),
        plist.display().to_string(),
    ]
}

/// The `launchctl` arguments that unregister the agent. launchd names
/// the loaded job by domain plus label.
pub fn bootout_arguments(domain: &str, kind: EntryKind) -> Vec<String> {
    vec![
        "bootout".to_owned(),
        format!("{domain}/{}", label_for(kind)),
    ]
}

/// `gui/<uid>`: the domain a per-user LaunchAgent lives in.
fn domain() -> Result<String, String> {
    let mut command = std::process::Command::new("id");
    command.arg("-u");
    let output =
        output_with_timeout(&mut command, ID_TIMEOUT).map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "id -u failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if uid.is_empty() {
        return Err("id -u printed no user id.".to_owned());
    }
    Ok(format!("gui/{uid}"))
}

fn launchctl(arguments: &[String]) -> Result<(), String> {
    let mut command = std::process::Command::new("launchctl");
    command.args(arguments);
    let output =
        output_with_timeout(&mut command, LAUNCHCTL_TIMEOUT).map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Writes the plist without loading it: registration from inside a
/// running serve must not spawn a competing instance beside the
/// lock holder. The next sign-in loads it.
pub fn register(entry: &Entry) -> Result<(), String> {
    let path = plist_path_for(entry.kind)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(&path, plist(entry)).map_err(|error| error.to_string())
}

/// Writes the plist and registers it for the next login (and now).
pub fn install(entry: &Entry) -> Result<(), String> {
    register(entry)?;
    let path = plist_path_for(entry.kind)?;
    let domain = domain()?;
    // A previous registration is replaced, not stacked; a first install
    // has nothing to boot out, and that failure is not an error.
    let _ = launchctl(&bootout_arguments(&domain, entry.kind));
    launchctl(&bootstrap_arguments(&domain, &path))
}

/// Unregisters the agent and removes its file. Idempotent: a missing
/// file or an unloaded job is still success.
pub fn remove(kind: EntryKind) -> Result<bool, String> {
    let path = plist_path_for(kind)?;
    let existed = path.is_file();
    if let Ok(domain) = domain() {
        let _ = launchctl(&bootout_arguments(&domain, kind));
    }
    if existed {
        std::fs::remove_file(&path).map_err(|error| error.to_string())?;
    }
    Ok(existed)
}
