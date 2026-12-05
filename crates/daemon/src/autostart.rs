//! The login entry: the one machine change that outlives the process.
//!
//! One entry per machine, written by the platform's own mechanism - the
//! per-user Run key on Windows, a systemd user unit on Linux - and it starts
//! the *host*, never the client: a login that opened a terminal window would
//! be a bug. This module lives in the host for the same reason the local-only
//! actions do: the guard that refuses a foreign value, the unit text and the
//! command line are the host's answers, and the client asks for them over the
//! local pipe (`daemon.install`, `daemon.uninstall`) instead of touching the
//! machine itself.
//!
//! Every string the platform receives is built by a pure function here, so the
//! command line, the value name and the unit text are pinned by tests without
//! touching a machine.

use std::path::PathBuf;

/// What the entry runs: the host binary plus the flags it was installed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The host binary the login starts.
    pub program: PathBuf,
    /// Extra flags the entry carries (empty today: the host resolves its own
    /// data directory and runs in the foreground the service manager owns).
    pub arguments: Vec<String>,
}

impl Entry {
    /// An entry for `program` with no extra flags.
    /// The entry every supervisor records. It always carries `supervise`:
    /// the registered command starts the control plane, which lives on
    /// past every stop and starts the serving host itself.
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            arguments: vec!["supervise".to_owned()],
        }
    }

    /// The command line the platform records. The program is quoted because a
    /// path with a space must survive the registry and the unit file alike.
    pub fn command_line(&self) -> String {
        let mut line = format!("\"{}\"", self.program.display());
        for argument in &self.arguments {
            line.push(' ');
            line.push_str(argument);
        }
        line
    }
}

/// Windows: the per-user Run key, which is where a login entry belongs - no
/// administrator, no service, visible in Task Manager's startup list.
#[cfg(windows)]
pub mod windows {
    use super::Entry;

    /// The key every per-user login entry lives under.
    pub const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    /// The value name this product owns; nothing else may write it.
    pub const VALUE: &str = "OpenButler";

    /// The `reg.exe` arguments that write the entry.
    pub fn write_arguments(entry: &Entry) -> Vec<String> {
        vec![
            "add".to_owned(),
            RUN_KEY.to_owned(),
            "/v".to_owned(),
            VALUE.to_owned(),
            "/t".to_owned(),
            "REG_SZ".to_owned(),
            "/d".to_owned(),
            entry.command_line(),
            "/f".to_owned(),
        ]
    }

    /// The `reg.exe` arguments that remove it.
    pub fn delete_arguments() -> Vec<String> {
        vec![
            "delete".to_owned(),
            RUN_KEY.to_owned(),
            "/v".to_owned(),
            VALUE.to_owned(),
            "/f".to_owned(),
        ]
    }

    /// Writes the entry, but never over one that is not ours: a Run value that
    /// already belongs to another command is refused, unchanged.
    pub fn install(entry: &Entry) -> Result<(), String> {
        let foreign = read().filter(|existing| !belongs_to(existing, &entry.program));
        if let Some(existing) = foreign {
            return Err(format!(
                "The Run value \"{VALUE}\" already belongs to another command ({existing}); OpenButler left it unchanged."
            ));
        }
        run(&write_arguments(entry))
    }

    /// The value that is there now, if any.
    pub fn read() -> Option<String> {
        let output = std::process::Command::new("reg")
            .args(["query", RUN_KEY, "/v", VALUE])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_query(&String::from_utf8_lossy(&output.stdout))
    }

    /// The value line of a `reg query` answer: name, type, data.
    pub fn parse_query(stdout: &str) -> Option<String> {
        stdout
            .lines()
            .find(|line| line.trim_start().starts_with(VALUE))
            .and_then(|line| line.split("REG_SZ").nth(1))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    /// Whether an existing value already points at this host binary.
    pub fn belongs_to(value: &str, program: &std::path::Path) -> bool {
        value.contains(&program.display().to_string())
    }

    /// Removes the entry, but only one that is ours. Returns whether a value
    /// was there, so the caller can say what happened. A foreign value is
    /// left alone and counted as present: it is not ours to delete, and
    /// the install guard reports it if a write is ever attempted.
    pub fn remove(program: &std::path::Path) -> Result<bool, String> {
        match read() {
            None => Ok(false),
            Some(existing) if !belongs_to(&existing, program) => Ok(true),
            Some(_) => match run(&delete_arguments()) {
                // A value that vanished between the read and the delete is
                // already gone: uninstall stays idempotent.
                Err(error) if missing_entry(&error) => Ok(true),
                Err(error) => Err(error),
                Ok(()) => Ok(true),
            },
        }
    }

    /// Whether reg.exe said the value was not there.
    pub fn missing_entry(stderr: &str) -> bool {
        stderr.contains("unable to find")
    }

    fn run(arguments: &[String]) -> Result<(), String> {
        let output = std::process::Command::new("reg")
            .args(arguments)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }
}

/// Linux: a systemd user unit. `Restart=on-failure` because a host that dies
/// at login should come back; the unit starts the host, and the host resolves
/// its own data directory. macOS is not covered here on purpose: launchd
/// needs its own plist and lands with the macOS support slice, so this
/// platform answers with the unsupported sentence instead of calling a
/// `systemctl` that does not exist.
#[cfg(target_os = "linux")]
pub mod linux {
    use super::Entry;
    use std::path::{Path, PathBuf};

    /// The unit name this product owns.
    pub const UNIT: &str = "openbutler.service";

    /// The unit text.
    pub fn unit(entry: &Entry) -> String {
        format!(
            "[Unit]\nDescription=OpenButler host\n\n[Service]\nType=simple\nExecStart={}\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
            entry.command_line()
        )
    }

    /// Where the unit lives under a config directory (`$XDG_CONFIG_HOME` or
    /// `~/.config`).
    pub fn unit_path(config_dir: &Path) -> PathBuf {
        config_dir.join("systemd").join("user").join(UNIT)
    }

    /// Writes the unit file and nothing else: enabling it is a separate step,
    /// so a test can pin the text without a running user session.
    pub fn write_unit(config_dir: &Path, entry: &Entry) -> Result<PathBuf, String> {
        let path = unit_path(config_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&path, unit(entry)).map_err(|error| error.to_string())?;
        Ok(path)
    }

    /// Writes the unit and enables it for the next login.
    pub fn install(config_dir: &Path, entry: &Entry) -> Result<(), String> {
        write_unit(config_dir, entry)?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "--now", UNIT])
    }

    /// Removes the unit, whether or not it was there. Idempotent: a unit that
    /// is already gone is success, not an error.
    pub fn remove(config_dir: &Path) -> Result<bool, String> {
        // Disabling a unit that was never enabled is not an error either.
        let _ = systemctl(&["disable", "--now", UNIT]);
        let removed = match std::fs::remove_file(unit_path(config_dir)) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.to_string()),
        };
        let _ = systemctl(&["daemon-reload"]);
        Ok(removed)
    }

    fn systemctl(arguments: &[&str]) -> Result<(), String> {
        let output = std::process::Command::new("systemctl")
            .arg("--user")
            .args(arguments)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }
}

/// macOS: a launchd LaunchAgent. The same contract as the systemd unit -
/// registered at login, restarted after a failure - expressed as a plist
/// under `~/Library/LaunchAgents` and driven through `launchctl`. The
/// module compiles everywhere so its pure builders are pinned by tests on
/// every platform; only the call sites are macos-only.
pub mod macos {
    use super::Entry;
    use std::path::{Path, PathBuf};

    /// The label launchd knows this product by; the plist file carries it
    /// too, so the file on disk is ours by name.
    pub const LABEL: &str = "com.openbutler.daemon";

    /// The agent's plist path under a home directory (pure, so the layout
    /// is pinned without reading the environment).
    pub fn plist_path_in(home: &Path) -> PathBuf {
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    /// The agent's plist path under this machine's home directory.
    pub fn plist_path() -> Result<PathBuf, String> {
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "HOME is not set; cannot place the launch agent.".to_owned())?;
        Ok(plist_path_in(Path::new(&home)))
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
        format!(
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
            label = LABEL,
            arguments = arguments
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
    pub fn bootout_arguments(domain: &str) -> Vec<String> {
        vec!["bootout".to_owned(), format!("{domain}/{LABEL}")]
    }

    /// `gui/<uid>`: the domain a per-user LaunchAgent lives in.
    fn domain() -> Result<String, String> {
        let output = std::process::Command::new("id")
            .arg("-u")
            .output()
            .map_err(|error| error.to_string())?;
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
        let output = std::process::Command::new("launchctl")
            .args(arguments)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    /// Writes the plist and registers it for the next login (and now).
    pub fn install(entry: &Entry) -> Result<(), String> {
        let path = plist_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&path, plist(entry)).map_err(|error| error.to_string())?;
        let domain = domain()?;
        // A previous registration is replaced, not stacked; a first install
        // has nothing to boot out, and that failure is not an error.
        let _ = launchctl(&bootout_arguments(&domain));
        launchctl(&bootstrap_arguments(&domain, &path))
    }

    /// Unregisters the agent and removes its file. Idempotent: a missing
    /// file or an unloaded job is still success.
    pub fn remove() -> Result<bool, String> {
        let path = plist_path()?;
        let existed = path.is_file();
        if let Ok(domain) = domain() {
            let _ = launchctl(&bootout_arguments(&domain));
        }
        if existed {
            std::fs::remove_file(&path).map_err(|error| error.to_string())?;
        }
        Ok(existed)
    }
}

/// The sentence every platform without a login mechanism answers with.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
const UNSUPPORTED: &str = "Autostart registration is not available on this platform yet.";

/// Registers the login entry and returns the sentence the client prints.
pub fn install(entry: &Entry) -> Result<String, String> {
    #[cfg(windows)]
    {
        windows::install(entry)?;
    }
    #[cfg(target_os = "linux")]
    {
        let config_dir = config_dir()?;
        linux::install(&config_dir, entry)?;
    }
    #[cfg(target_os = "macos")]
    {
        macos::install(entry)?;
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = entry;
        return Err(UNSUPPORTED.to_owned());
    }
    Ok(installed_sentence())
}

/// Whether a boot provisions the supervisor itself (the Docker-postinst
/// rule: no operator runs an extra command). Only the standard data
/// directory is owned end to end - a custom `OPENBUTLER_DATA_DIR` is an
/// operator's own layout, and this machine's registration belongs to
/// them, not to us. Tests set a custom directory and are never touched.
pub fn should_auto_supervise(data_dir_env: Option<std::ffi::OsString>) -> bool {
    data_dir_env.is_none_or(|value| value.is_empty())
}

/// What a client reads after a successful install: pure, so the words are
/// pinned without writing a key or a unit file.
pub fn installed_sentence() -> String {
    #[cfg(windows)]
    {
        format!(
            "Login entry written: {} starts the host at every sign-in. Undo it with `openbutler daemon uninstall`.",
            windows::VALUE
        )
    }
    #[cfg(target_os = "linux")]
    {
        format!(
            "User unit enabled: {} starts the host at every login. Undo it with `openbutler daemon uninstall`.",
            linux::UNIT
        )
    }
    #[cfg(target_os = "macos")]
    {
        format!(
            "Launch agent loaded: {} starts the host at every login. Undo it with `openbutler daemon uninstall`.",
            macos::LABEL
        )
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        UNSUPPORTED.to_owned()
    }
}

/// What a client reads after a successful removal.
pub fn removed_sentence() -> String {
    #[cfg(windows)]
    {
        "Login entry removed.".to_owned()
    }
    #[cfg(target_os = "linux")]
    {
        "User unit removed.".to_owned()
    }
    #[cfg(target_os = "macos")]
    {
        "Launch agent removed.".to_owned()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        UNSUPPORTED.to_owned()
    }
}

/// Whether a login entry this product owns is present AND carries the
/// current command. An entry an older build wrote (the bare `run` of
/// W4-pre-supervisor days) does not count, so the next boot rewrites it
/// into the control plane - an idempotent upgrade, never a manual step.
pub fn installed(program: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        windows::read()
            .map(|value| value.contains("supervise") && windows::belongs_to(&value, program))
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = program;
        config_dir()
            .map(|dir| {
                std::fs::read_to_string(linux::unit_path(&dir))
                    .map(|text| text.contains("supervise"))
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = program;
        macos::plist_path()
            .map(|path| {
                std::fs::read_to_string(path)
                    .map(|text| text.contains("<string>supervise</string>"))
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = program;
        false
    }
}

/// Removes the login entry, whether or not it was there.
pub fn uninstall(program: &std::path::Path) -> Result<String, String> {
    #[cfg(windows)]
    {
        windows::remove(program)?;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = program;
        let config_dir = config_dir()?;
        linux::remove(&config_dir)?;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = program;
        macos::remove()?;
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = program;
        return Err(UNSUPPORTED.to_owned());
    }
    Ok(removed_sentence())
}

/// `$XDG_CONFIG_HOME`, else `~/.config`: the directory systemd reads user
/// units from.
#[cfg(target_os = "linux")]
fn config_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "HOME is not set; cannot place the user unit.".to_owned())?;
    Ok(PathBuf::from(home).join(".config"))
}

#[cfg(test)]
mod tests {
    use super::Entry;
    use std::path::PathBuf;

    fn entry() -> Entry {
        Entry::new(PathBuf::from(
            "C:/Program Files/OpenButler/bin/openbutlerd.exe",
        ))
    }

    #[test]
    fn the_command_line_quotes_the_program_and_keeps_its_flags() {
        assert_eq!(
            entry().command_line(),
            "\"C:/Program Files/OpenButler/bin/openbutlerd.exe\" supervise"
        );
        let flagged = Entry {
            program: PathBuf::from("openbutlerd"),
            arguments: vec![
                "run".to_owned(),
                "--listen".to_owned(),
                "127.0.0.1:1".to_owned(),
            ],
        };
        assert_eq!(
            flagged.command_line(),
            "\"openbutlerd\" run --listen 127.0.0.1:1"
        );
    }

    #[test]
    fn a_boot_entry_boots_the_supervisor() {
        // A registered command without `supervise` boots nothing that can
        // answer a restart, so the entry always carries it.
        let entry = entry();
        assert_eq!(entry.arguments, vec!["supervise".to_owned()]);
        assert!(
            entry.command_line().ends_with(" supervise"),
            "{}",
            entry.command_line()
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_run_key_entry_names_the_value_and_carries_the_command() {
        let arguments = super::windows::write_arguments(&entry());
        assert_eq!(arguments[0], "add");
        assert_eq!(arguments[1], super::windows::RUN_KEY);
        assert_eq!(arguments[2], "/v");
        assert_eq!(arguments[3], "OpenButler");
        // The data value is the quoted command line, flags included.
        assert_eq!(arguments[6], "/d");
        assert_eq!(arguments[7], entry().command_line());
        // Overwrite in place: installing twice must not fail.
        assert_eq!(arguments.last().map(String::as_str), Some("/f"));
    }

    #[cfg(windows)]
    #[test]
    fn a_run_value_that_is_not_ours_is_never_overwritten() {
        use std::path::Path;
        let foreign = "wscript.exe \"C:\\Users\\me\\openbutler\\autostart\\openbutler-logon.vbs\"";
        assert!(!super::windows::belongs_to(
            foreign,
            Path::new("C:/build/bin/openbutlerd.exe")
        ));
        assert!(super::windows::belongs_to(
            "\"C:\\build\\bin\\openbutlerd.exe\"",
            Path::new(r"C:\build\bin\openbutlerd.exe")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn the_query_parser_reads_the_value_line() {
        let stdout = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\r\n    OpenButler    REG_SZ    \"C:\\bin\\openbutlerd.exe\"\r\n\r\n";
        assert_eq!(
            super::windows::parse_query(stdout).as_deref(),
            Some("\"C:\\bin\\openbutlerd.exe\"")
        );
        assert_eq!(super::windows::parse_query("no value here"), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_value_is_read_as_already_removed() {
        assert!(super::windows::missing_entry(
            "ERROR: The system was unable to find the specified registry key or value."
        ));
        assert!(!super::windows::missing_entry("ERROR: Access is denied."));
    }

    #[cfg(windows)]
    #[test]
    fn removing_the_entry_deletes_the_one_value() {
        let arguments = super::windows::delete_arguments();
        assert_eq!(arguments[0], "delete");
        assert_eq!(arguments[1], super::windows::RUN_KEY);
        assert_eq!(arguments[3], "OpenButler");
        assert!(!arguments.iter().any(|argument| argument == "/d"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_unit_runs_the_host_with_its_flags_and_restarts_on_failure() {
        let text = super::linux::unit(&entry());
        assert!(
            text.contains("ExecStart=\"C:/Program Files/OpenButler/bin/openbutlerd.exe\""),
            "{text}"
        );
        assert!(text.contains("Restart=on-failure"), "{text}");
        assert!(text.contains("WantedBy=default.target"), "{text}");
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_install_sentence_says_how_to_undo_it() {
        let sentence = super::installed_sentence();
        assert!(
            sentence.contains("openbutler daemon uninstall"),
            "{sentence}"
        );
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_removal_sentence_is_short_and_final() {
        let sentence = super::removed_sentence();
        assert!(sentence.ends_with('.'), "{sentence}");
        assert!(sentence.len() < 40, "{sentence}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_unit_lands_under_the_config_directory() {
        let dir = std::env::temp_dir().join(format!("ob-unit-{}", std::process::id()));
        let path = match super::linux::write_unit(&dir, &entry()) {
            Ok(path) => path,
            Err(error) => panic!("unit written: {error}"),
        };
        assert_eq!(
            path,
            dir.join("systemd").join("user").join("openbutler.service")
        );
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => panic!("read: {error}"),
        };
        assert!(text.contains("ExecStart="), "{text}");
        assert!(!text.contains("--web"), "no flag was asked for: {text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_launch_agent_plist_names_the_label_and_keeps_the_host_alive() {
        let text = super::macos::plist(&entry());
        assert!(
            text.contains("<string>com.openbutler.daemon</string>"),
            "{text}"
        );
        assert!(
            text.contains("<string>C:/Program Files/OpenButler/bin/openbutlerd.exe</string>"),
            "{text}"
        );
        assert!(text.contains("<key>RunAtLoad</key>"), "{text}");
        assert!(text.contains("<key>SuccessfulExit</key>"), "{text}");
        // One <string> per cell: the label, then the program and its flags
        // in separate cells.
        assert_eq!(text.matches("<string>").count(), 3, "{text}");
    }

    #[test]
    fn the_launch_agent_escapes_an_xml_metacharacter_in_the_path() {
        let entry = Entry::new(std::path::PathBuf::from("/opt/a&b<host>/openbutlerd"));
        let text = super::macos::plist(&entry);
        assert!(
            text.contains("/opt/a&amp;b&lt;host&gt;/openbutlerd"),
            "{text}"
        );
        assert!(!text.contains("a&b<host>"), "{text}");
    }

    #[test]
    fn the_launch_agent_lands_under_launch_agents() {
        let path = super::macos::plist_path_in(std::path::Path::new("/Users/demo"));
        assert_eq!(
            path,
            std::path::Path::new("/Users/demo/Library/LaunchAgents/com.openbutler.daemon.plist")
        );
    }

    #[test]
    fn launchctl_receives_the_domain_and_our_label() {
        let path =
            std::path::Path::new("/Users/demo/Library/LaunchAgents/com.openbutler.daemon.plist");
        assert_eq!(
            super::macos::bootstrap_arguments("gui/501", path),
            vec![
                "bootstrap".to_owned(),
                "gui/501".to_owned(),
                path.display().to_string()
            ]
        );
        assert_eq!(
            super::macos::bootout_arguments("gui/501"),
            vec![
                "bootout".to_owned(),
                "gui/501/com.openbutler.daemon".to_owned()
            ]
        );
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    #[test]
    fn platforms_without_a_login_mechanism_refuse_cleanly() {
        let error = super::install(&entry()).expect_err("no mechanism, no entry");
        assert!(error.contains("not available"), "{error}");
        assert!(!super::installed(&std::path::Path::new("openbutlerd")));
    }
}

#[cfg(test)]
mod auto_supervise_tests {
    use super::should_auto_supervise;

    /// The standard install provisions itself; a custom data directory is
    /// the operator's own layout and is never touched - which is also
    /// what keeps every test run off this machine's real registration.
    #[test]
    fn only_the_standard_data_dir_provisions_itself() {
        assert!(should_auto_supervise(None));
        assert!(should_auto_supervise(Some(std::ffi::OsString::new())));
        assert!(!should_auto_supervise(Some(std::ffi::OsString::from(
            "C:\\Temp\\ob-test-data"
        ))));
        assert!(!should_auto_supervise(Some(std::ffi::OsString::from(
            "/tmp/ob-test-data"
        ))));
    }
}
