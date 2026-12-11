//! The login entry: the one machine change that outlives the process.
//!
//! One entry per machine, written by the platform's own mechanism - the
//! per-user Run key on Windows, a systemd user unit on Linux - and it starts
//! the *host*, never the client: a login that opened a terminal window would
//! be a bug. This module lives in the host for the same reason the local-only
//! actions do: the guard that refuses a foreign value, the unit text and the
//! command line are the host's answers, and the client asks for them over the
//! local pipe (`daemon.enable`, `daemon.disable`) instead of touching the
//! machine itself.
//!
//! Every string the platform receives is built by a pure function here, so the
//! command line, the value name and the unit text are pinned by tests without
//! touching a machine.

#[cfg(target_os = "linux")]
pub mod linux;
pub mod macos;
#[cfg(windows)]
pub mod windows;

use std::path::PathBuf;

/// Which login entry this is: the host entry boots the supervisor,
/// the executor entry boots the origin executor. Each kind owns its
/// own platform name so the two never overwrite each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Host,
    Executor,
}

/// What the entry runs: the binary plus the flags it was installed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The binary the login starts.
    pub program: PathBuf,
    /// Extra flags the entry carries (empty today: the host resolves its own
    /// data directory and runs in the foreground the service manager owns).
    pub arguments: Vec<String>,
    /// Which named entry this is.
    pub kind: EntryKind,
}

impl Entry {
    /// The host entry every supervisor records. It always carries
    /// `supervise`: the registered command starts the control plane,
    /// which lives on past every stop and starts the serving host itself.
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            arguments: vec!["supervise".to_owned()],
            kind: EntryKind::Host,
        }
    }

    /// The executor entry: the standalone binary needs no flags; the
    /// daemon binary carries its `executor` mode argument.
    pub fn executor(program: PathBuf) -> Self {
        let arguments = if program
            .file_stem()
            .map(|s| s == "openbutlerd")
            .unwrap_or(false)
        {
            vec!["executor".to_owned()]
        } else {
            Vec::new()
        };
        Self {
            program,
            arguments,
            kind: EntryKind::Executor,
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
        let config_dir = linux::config_dir()?;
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
    Ok(installed_sentence_for(entry.kind))
}

/// Registers the login entry without starting anything now: the
/// write-only half of [`install`], for registration from inside a
/// running serve (starting a second instance then would fight the
/// lock the caller already holds).
pub fn register(entry: &Entry) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::install(entry)?;
    }
    #[cfg(target_os = "linux")]
    {
        let config_dir = linux::config_dir()?;
        linux::register(&config_dir, entry)?;
    }
    #[cfg(target_os = "macos")]
    {
        macos::register(entry)?;
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = entry;
        return Err(UNSUPPORTED.to_owned());
    }
    Ok(())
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
    installed_sentence_for(EntryKind::Host)
}

/// The install sentence for one entry kind: the host wording is the
/// historical one; the executor wording names its own entry and undo.
pub fn installed_sentence_for(kind: EntryKind) -> String {
    #[cfg(windows)]
    {
        match kind {
            EntryKind::Host => format!(
                "Login entry written: {} starts the host at every sign-in. Undo it with `openbutler daemon uninstall`.",
                windows::VALUE
            ),
            EntryKind::Executor => format!(
                "Login entry written: {} starts the executor at every sign-in. Undo it with `openbutler executor disable`.",
                windows::EXECUTOR_VALUE
            ),
        }
    }
    #[cfg(target_os = "linux")]
    {
        match kind {
            EntryKind::Host => format!(
                "User unit enabled: {} starts the host at every login. Undo it with `openbutler daemon uninstall`.",
                linux::UNIT
            ),
            EntryKind::Executor => format!(
                "User unit enabled: {} starts the executor at every login. Undo it with `openbutler executor disable`.",
                linux::EXECUTOR_UNIT
            ),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match kind {
            EntryKind::Host => format!(
                "Launch agent loaded: {} starts the host at every login. Undo it with `openbutler daemon uninstall`.",
                macos::LABEL
            ),
            EntryKind::Executor => format!(
                "Launch agent loaded: {} starts the executor at every login. Undo it with `openbutler executor disable`.",
                macos::EXECUTOR_LABEL
            ),
        }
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

/// Whether this product's login entry for `kind` is present AND
/// carries the current command for `program`.
pub fn installed_for(kind: EntryKind, program: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        windows::read(kind)
            .map(|value| {
                windows::belongs_to(&value, program)
                    && (kind == EntryKind::Executor || value.contains("supervise"))
            })
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        linux::config_dir()
            .map(|dir| {
                std::fs::read_to_string(linux::unit_path(&dir, kind))
                    .map(|text| match kind {
                        EntryKind::Host => text.contains("supervise"),
                        EntryKind::Executor => text.contains(&executor_marker(program)),
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        macos::plist_path_for(kind)
            .map(|path| {
                std::fs::read_to_string(path)
                    .map(|text| match kind {
                        EntryKind::Host => text.contains("<string>supervise</string>"),
                        EntryKind::Executor => text.contains(&executor_marker(program)),
                    })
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

/// The file-name fragment an executor entry's stored command carries
/// on text-shaped platforms (systemd unit, launchd plist).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn executor_marker(program: &std::path::Path) -> String {
    program
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether the host login entry is present for `program`.
pub fn installed(program: &std::path::Path) -> bool {
    installed_for(EntryKind::Host, program)
}

/// Registers the executor's sign-in entry on first serve start under
/// the standard layout — the same auto-provision the host runs for
/// its supervisor: idempotent, and a failure is the caller's to
/// report, never fatal to the serve. Registration writes the entry
/// without starting a second instance beside the running serve.
pub fn ensure_executor_entry(
    data_dir: &std::path::Path,
    program: &std::path::Path,
) -> Result<(), String> {
    if is_standard_layout(data_dir) && !installed_for(EntryKind::Executor, program) {
        register(&Entry::executor(program.to_path_buf()))?;
    }
    Ok(())
}

/// The standard-layout rule, data-dir aware: no override means the
/// standard layout; an override that resolves to the standard
/// default directory counts too (the CLI always passes its resolved
/// data directory explicitly, default or not).
fn is_standard_layout(data_dir: &std::path::Path) -> bool {
    is_standard_layout_for(data_dir, std::env::var_os("OPENBUTLER_DATA_DIR"))
}

fn is_standard_layout_for(
    data_dir: &std::path::Path,
    env_value: Option<std::ffi::OsString>,
) -> bool {
    match env_value {
        None => true,
        Some(value) if value.is_empty() => true,
        Some(value) => {
            crate::state::strip_windows_prefix(&crate::config::absolute_path(
                std::path::PathBuf::from(value),
            )) == crate::state::strip_windows_prefix(data_dir)
        }
    }
}

/// Removes the login entry for `kind`, whether or not it was there.
pub fn uninstall_for(kind: EntryKind, program: &std::path::Path) -> Result<String, String> {
    #[cfg(windows)]
    {
        windows::remove(kind, program)?;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = program;
        let config_dir = linux::config_dir()?;
        linux::remove(&config_dir, kind)?;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = program;
        macos::remove(kind)?;
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = program;
        return Err(UNSUPPORTED.to_owned());
    }
    Ok(removed_sentence())
}

/// Removes the host login entry, whether or not it was there.
pub fn uninstall(program: &std::path::Path) -> Result<String, String> {
    uninstall_for(EntryKind::Host, program)
}

#[cfg(test)]
mod tests {
    use super::{Entry, EntryKind};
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
            kind: EntryKind::Host,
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
            super::windows::parse_query(stdout, "OpenButler").as_deref(),
            Some("\"C:\\bin\\openbutlerd.exe\"")
        );
        assert_eq!(
            super::windows::parse_query("no value here", "OpenButler"),
            None
        );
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
        let arguments = super::windows::delete_arguments(super::EntryKind::Host);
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
    fn the_enable_sentence_says_how_to_undo_it() {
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
            super::macos::bootout_arguments("gui/501", super::EntryKind::Host),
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

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_executor_sentence_names_the_executor_and_its_undo() {
        let sentence = super::installed_sentence_for(super::EntryKind::Executor);
        assert!(sentence.contains("executor"), "{sentence}");
        assert!(
            sentence.contains("openbutler executor disable"),
            "{sentence}"
        );
        let host = super::installed_sentence_for(super::EntryKind::Host);
        assert!(host.contains("openbutler daemon uninstall"), "{host}");
    }

    #[test]
    fn executor_entry_carries_no_arguments_for_the_standalone_binary() {
        let entry = Entry::executor(std::path::PathBuf::from(
            "C:/Users/u/.openbutler/bin/openbutler-executor.exe",
        ));
        assert_eq!(entry.kind, super::EntryKind::Executor);
        assert!(entry.arguments.is_empty());
        assert!(
            entry.command_line().ends_with("openbutler-executor.exe\""),
            "{}",
            entry.command_line()
        );
    }

    #[test]
    fn executor_entry_keeps_the_mode_argument_for_openbutlerd() {
        let entry = Entry::executor(std::path::PathBuf::from(
            "C:/Program Files/OpenButler/bin/openbutlerd.exe",
        ));
        assert_eq!(entry.arguments, vec!["executor".to_owned()]);
    }

    #[cfg(windows)]
    #[test]
    fn the_executor_run_value_is_named_separately_from_the_host() {
        let entry = Entry::executor(std::path::PathBuf::from(
            "C:/Users/u/.openbutler/bin/openbutler-executor.exe",
        ));
        let arguments = super::windows::write_arguments(&entry);
        assert_eq!(arguments[3], "OpenButlerExecutor");
        let host = super::windows::write_arguments(&super::Entry::new(std::path::PathBuf::from(
            "C:/bin/openbutlerd.exe",
        )));
        assert_eq!(host[3], "OpenButler");
    }

    #[test]
    fn the_executor_launch_agent_carries_its_own_label() {
        let entry = Entry::executor(std::path::PathBuf::from("/opt/openbutler-executor"));
        let text = super::macos::plist(&entry);
        assert!(
            text.contains("<string>com.openbutler.executor</string>"),
            "{text}"
        );
        assert_eq!(
            super::macos::bootout_arguments("gui/501", super::EntryKind::Executor),
            vec![
                "bootout".to_owned(),
                "gui/501/com.openbutler.executor".to_owned()
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_executor_unit_is_named_and_described_separately() {
        let entry = Entry::executor(std::path::PathBuf::from("/opt/openbutler-executor"));
        let text = super::linux::unit(&entry);
        assert!(text.contains("Description=OpenButler executor"), "{text}");
        assert_eq!(
            super::linux::unit_name(super::EntryKind::Executor),
            "openbutler-executor.service"
        );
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
