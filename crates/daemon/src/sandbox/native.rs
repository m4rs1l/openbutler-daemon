//! The OS-native boundary for the plain `install.sh` shape (spec:
//! "Deployment shapes and boundary backends" and the Windows MXC
//! decision). Detection is fail-honest: a missing binary, an unreadable
//! build number or a failed probe answers [`NativeSandbox::ApprovalGated`]
//! - only a real backend may claim protection in any label.
use std::path::Path;
use std::time::Duration;

#[cfg(windows)]
use crate::process_run::output_with_timeout;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::process_run::status_with_timeout;

/// How long a platform probe run may take: one trivial command
/// (`/bin/true`, `cmd /c ver`) that answers at once when healthy.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// What the platform probes reported. Injected so the detection table is
/// testable without the real binaries.
#[derive(Debug, Clone, Copy)]
pub struct Probe {
    pub bwrap_available: bool,
    pub seatbelt_available: bool,
    /// The Windows build number; `None` when unreadable.
    pub windows_build: Option<u32>,
}

/// The boundary backend an install actually has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSandbox {
    /// Linux bubblewrap.
    Bwrap,
    /// macOS Seatbelt (`sandbox-exec`).
    Seatbelt,
    /// Windows Execution Containers (MXC) on 26100.9278+.
    Mxc,
    /// No boundary: the approval gate is the only layer, and no label
    /// may say "sandboxed".
    ApprovalGated,
}

/// MXC's build floor (the owner's decision record, 2026-12-06):
/// Windows 11 24H2 build 26100.9278+.
#[cfg(windows)]
const MXC_MIN_BUILD: u32 = 26100;

impl NativeSandbox {
    /// Detection for this machine: platform probes, fail-honest.
    /// Cached per process — a platform capability does not change
    /// at runtime, and hot paths (every spawn, every gate check)
    /// must not re-probe the machine each call. A present backend
    /// binary is necessary but not sufficient (MXC can refuse
    /// process creation, CI runners can refuse unshare), so an
    /// MXC/Bwrap/Seatbelt verdict additionally proves itself with
    /// one real boundary run mirroring the spawn shape; a machine
    /// whose backend cannot spawn reads ApprovalGated, never a
    /// boundary it cannot provide.
    pub fn detect() -> Self {
        static CACHE: std::sync::OnceLock<NativeSandbox> = std::sync::OnceLock::new();
        *CACHE.get_or_init(|| {
            let detected = Self::detect_with(&real_probe());
            #[cfg(target_os = "linux")]
            if detected == Self::Bwrap && !bwrap_operational() {
                return Self::ApprovalGated;
            }
            #[cfg(target_os = "macos")]
            if detected == Self::Seatbelt && !seatbelt_operational() {
                return Self::ApprovalGated;
            }
            detected
        })
    }

    /// The detection table over an injected probe.
    pub fn detect_with(probe: &Probe) -> Self {
        detect_platform(probe).unwrap_or(Self::ApprovalGated)
    }

    /// The boundary for one specific spawn-shaped command line:
    /// on Windows the MXC candidate only counts when this exact
    /// (backend, shell) pair demonstrably spawns; everywhere
    /// else the plain detection stands.
    pub fn detect_for_commandline(commandline: &str) -> Self {
        let detected = Self::detect();
        #[cfg(windows)]
        if detected == Self::Mxc && !mxc_operational_for(commandline) {
            return Self::ApprovalGated;
        }
        let _ = commandline;
        detected
    }

    /// Whether this backend is a real boundary (the label and the gate
    /// read this one fact, never two).
    pub fn has_boundary(self) -> bool {
        self != Self::ApprovalGated
    }

    /// The user-facing label (spec strings verbatim). The native
    /// layer is the client's protection, never the agent's computer —
    /// it never borrows the container's vocabulary (product rule,
    /// 2026-12-10).
    pub fn user_label(self) -> &'static str {
        match self {
            Self::Bwrap | Self::Seatbelt | Self::Mxc => "OS-protected",
            Self::ApprovalGated => "Agent's area (approval required)",
        }
    }
}

/// The bwrap argv for one shell run: the granted roots become binds,
/// the state directory is never bound (it simply does not exist
/// inside), namespaces are unshared (network off, matching the docker
/// rule) and the child dies with its parent. Pure so the golden test
/// pins it on every platform; the caller decides whether the backend
/// is actually present.
///
/// Granted roots bind at their host paths (the same shape MXC
/// grants and Seatbelt allows — translated commands carry absolute
/// host paths, and a remapped mount such as `/workspace` made every
/// one of them miss inside). `cwd` stays its host path when it sits
/// under a granted root; anything else (which the scope gate
/// already refused) falls back to the workspace root.
pub fn bwrap_shell_argv(
    program: &str,
    args: &[String],
    cwd: &Path,
    workspace_root: &Path,
    scratch_root: &Path,
) -> Vec<String> {
    bwrap_shell_argv_mode(program, args, cwd, workspace_root, scratch_root, false)
}

/// The read-only variant for a `read-only` sandbox session: the
/// workspace binds read-only (`--ro-bind`) instead of read-write,
/// scratch stays writable. Everything else — system mounts, tmpfs,
/// unshared namespaces — is the workspace-write shape.
pub fn bwrap_readonly_shell_argv(
    program: &str,
    args: &[String],
    cwd: &Path,
    workspace_root: &Path,
    scratch_root: &Path,
) -> Vec<String> {
    bwrap_shell_argv_mode(program, args, cwd, workspace_root, scratch_root, true)
}

fn bwrap_shell_argv_mode(
    program: &str,
    args: &[String],
    cwd: &Path,
    workspace_root: &Path,
    scratch_root: &Path,
    readonly_workspace: bool,
) -> Vec<String> {
    // Path text built from components: bwrap argv is slash-shaped
    // on every platform (the golden test pins it off-Linux too).
    fn slash_text(path: &Path) -> String {
        use std::path::Component;
        let mut text = String::new();
        for component in path.components() {
            match component {
                Component::RootDir => text.push('/'),
                _ => {
                    if !text.is_empty() && !text.ends_with('/') {
                        text.push('/');
                    }
                    text.push_str(&component.as_os_str().to_string_lossy());
                }
            }
        }
        text
    }
    let sandbox_cwd = if cwd.starts_with(workspace_root) || cwd.starts_with(scratch_root) {
        slash_text(cwd)
    } else {
        slash_text(workspace_root)
    };
    let workspace_text = slash_text(workspace_root);
    let scratch_text = slash_text(scratch_root);

    let mut argv: Vec<String> = [
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/lib",
        "/lib",
        "--ro-bind",
        "/lib64",
        "/lib64",
        "--ro-bind",
        "/bin",
        "/bin",
        "--ro-bind",
        "/sbin",
        "/sbin",
        "--ro-bind",
        "/etc",
        "/etc",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        if readonly_workspace {
            "--ro-bind"
        } else {
            "--bind-try"
        },
        &workspace_text,
        &workspace_text,
        "--bind-try",
        &scratch_text,
        &scratch_text,
        "--chdir",
        &sandbox_cwd,
        "--unshare-all",
        "--die-with-parent",
        program,
    ]
    .iter()
    .map(|part| (*part).to_owned())
    .collect();
    argv.extend(args.iter().cloned());
    argv
}
#[cfg(target_os = "linux")]
fn detect_platform(probe: &Probe) -> Option<NativeSandbox> {
    probe.bwrap_available.then_some(NativeSandbox::Bwrap)
}

/// Whether bwrap can actually confine a process on this machine
/// right now, under the shape a real spawn uses (bound temp root +
/// chdir + unshared namespaces): one trivial run, cached by
/// [`NativeSandbox::detect`]. Binary presence alone proved too
/// weak — sandboxed CI runners refuse the unshare bwrap needs.
#[cfg(target_os = "linux")]
fn bwrap_operational() -> bool {
    let temp = std::env::temp_dir();
    let Some(temp) = temp.to_str() else {
        return false;
    };
    let mut command = std::process::Command::new("bwrap");
    command
        .args([
            "--bind",
            temp,
            temp,
            "--chdir",
            temp,
            "--unshare-all",
            "--die-with-parent",
            "/bin/true",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    status_with_timeout(&mut command, PROBE_TIMEOUT)
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn detect_platform(probe: &Probe) -> Option<NativeSandbox> {
    probe.seatbelt_available.then_some(NativeSandbox::Seatbelt)
}

/// Whether Seatbelt can actually confine a process on this machine
/// right now: one trivial sandboxed run, cached by
/// [`NativeSandbox::detect`].
#[cfg(target_os = "macos")]
fn seatbelt_operational() -> bool {
    let mut command = std::process::Command::new("sandbox-exec");
    command
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    status_with_timeout(&mut command, PROBE_TIMEOUT)
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn detect_platform(probe: &Probe) -> Option<NativeSandbox> {
    probe
        .windows_build
        .is_some_and(|build| build >= MXC_MIN_BUILD)
        .then_some(NativeSandbox::Mxc)
}

/// Whether MXC can actually create a process on this machine right
/// now, under the same shape a real spawn uses (filesystem policy +
/// working directory + the resolved shell): one trivial container
/// run, cached by [`NativeSandbox::detect`] for the process lifetime.
/// A build number alone proved too weak — MXC answered CreateProcessW
/// access-denied on a supported build, and a bare `cmd.exe` probe
/// passed while the real pwsh spawn failed, so the probe mirrors the
/// real request (shell included) instead of approximating it.
/// Builds the one MXC command line a run uses. A double quote
/// anywhere in the parts refuses (`None`): the quoted shape
/// cannot carry one without altering the text, and silently
/// stripping quotes would run a different command than the one
/// that was approved. Callers fail closed on `None`.
#[cfg(windows)]
pub fn mxc_window_commandline(
    executable: &str,
    launcher_args: &[String],
    command: &str,
) -> Option<String> {
    if executable.contains('"')
        || launcher_args.iter().any(|flag| flag.contains('"'))
        || command.contains('"')
    {
        return None;
    }
    let mut cmdline = String::from("\"");
    cmdline.push_str(executable);
    cmdline.push('\u{22}');
    for flag in launcher_args {
        cmdline.push_str(" \"");
        cmdline.push_str(flag);
        cmdline.push('\u{22}');
    }
    cmdline.push_str(" \"");
    cmdline.push_str(command);
    cmdline.push('\u{22}');
    Some(cmdline)
}

/// Whether MXC can actually create a process running this exact
/// command line right now, under the same policy shape a real
/// spawn uses (temp workspace granted, System32 read-only, the
/// minimal env). Cached per command line for the process life:
/// the verdict belongs to the (backend, shell) pair, never to
/// the backend alone — a packaged MSIX shell can be refused
/// while cmd.exe spawns fine on the same host.
#[cfg(windows)]
pub fn mxc_operational_for(commandline: &str) -> bool {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, bool>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(commandline)
    {
        return *hit;
    }
    let verdict = mxc_probe(commandline);
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(commandline.to_owned(), verdict);
    verdict
}

#[cfg(windows)]
fn mxc_probe(commandline: &str) -> bool {
    use mxc_sdk::v1::policy::FilesystemPolicy;
    use mxc_sdk::v1::{ContainerRequest, RunOptions, run};
    let temp = std::env::temp_dir();
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let mut request = ContainerRequest::new(commandline.to_owned());
    request.filesystem = Some(FilesystemPolicy {
        readwrite_paths: vec![temp.display().to_string()],
        readonly_paths: vec![format!("{system_root}\\System32")],
        denied_paths: Vec::new(),
        clear_policy_on_exit: None,
    });
    request.working_directory = Some(temp.display().to_string());
    request.environment = Some(vec![
        ("SystemRoot".to_owned(), system_root),
        ("LOCALAPPDATA".to_owned(), temp.display().to_string()),
        ("TEMP".to_owned(), temp.display().to_string()),
        ("TMP".to_owned(), temp.display().to_string()),
    ]);
    request.timeout_ms = Some(10_000);
    run(request, RunOptions { telemetry: None })
        .map(|execution| matches!(execution.outcome, mxc_sdk::v1::WaitResult::Exited(_)))
        .unwrap_or(false)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn detect_platform(_probe: &Probe) -> Option<NativeSandbox> {
    None
}

/// The Seatbelt profile for one shell run (spec phase 5): deny-default,
/// the baseline any child process needs, system reads, and the granted
/// roots read-write. Network stays out (matching the bwrap
/// `--unshare-all` and docker network rules). The profile language is
/// last-match-wins, so the trailing workspace allows open exactly the
/// granted trees and nothing else.
///
/// Pure, so the golden test pins it on every platform; the spawn runs
/// it through `sandbox-exec -p` on macOS only.
pub fn seatbelt_profile(workspace_root: &Path, scratch_root: &Path) -> String {
    seatbelt_profile_mode(workspace_root, scratch_root, true)
}

/// The read-only variant for a `read-only` sandbox session: the
/// workspace allow is read-only — a deny-write stance for the tree,
/// since Seatbelt has no explicit deny-write grant beyond omitting
/// the write allow deny-default already implies — while scratch
/// stays read-write. The baseline and system reads are unchanged.
pub fn seatbelt_readonly_profile(workspace_root: &Path, scratch_root: &Path) -> String {
    seatbelt_profile_mode(workspace_root, scratch_root, false)
}

fn seatbelt_profile_mode(
    workspace_root: &Path,
    scratch_root: &Path,
    workspace_writable: bool,
) -> String {
    // SBPL strings are double-quoted: a path carrying a quote, a
    // backslash or a newline must not break out of its literal and
    // inject rules (the profile language is last-match-wins, so an
    // injected trailing allow would open the filesystem). Escape
    // in that order — backslash first so later escapes stay intact.
    let quote = |path: &Path| {
        // Seatbelt matches rules against resolved vnode paths: a
        // symlinked spelling (/var/..., /tmp/...) in the rule would
        // miss the granted tree it names. Canonicalize first; a
        // path that does not exist keeps its spelling.
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        resolved
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t")
    };
    let workspace_rule = if workspace_writable {
        format!(
            "(allow file-read* file-write*\n (subpath \"{}\"))",
            quote(workspace_root)
        )
    } else {
        format!(
            "(allow file-read*\n (subpath \"{}\"))",
            quote(workspace_root)
        )
    };
    format!(
        r#"(version 1)
(deny default)
;; baseline: what any child process needs to start
(allow process-fork)
(allow process-exec)
(allow signal (target self))
(allow sysctl-read)
(allow file-read-metadata)
(allow mach-lookup
 (global-name "com.apple.system.notification_center")
 (global-name "com.apple.system.logger")
 (global-name "com.apple.distributed_notifications@Uv3")
 (global-name "com.apple.CoreServices.coreservicesd")
 (global-name "com.apple.FSEvents"))
;; read-only system locations (loader, libraries, time zones)
(allow file-read-data (literal "/"))
(allow file-read*
 (subpath "/bin")
 (subpath "/sbin")
 (subpath "/usr")
 (subpath "/opt/homebrew")
 (subpath "/opt/local")
 (subpath "/System")
 (subpath "/Library")
 (subpath "/private/var/db/timezone")
 (subpath "/private/var/db/dyld")
 (subpath "/private/var/select")
 (subpath "/private/etc"))
;; entropy and bit-bucket devices (shell redirections need both ways)
(allow file-read* file-write*
 (literal "/dev/null")
 (literal "/dev/zero")
 (literal "/dev/random")
 (literal "/dev/urandom"))
;; the granted roots; nothing else is writable
{workspace_rule}
(allow file-read* file-write*
 (subpath "{scratch}"))
"#,
        scratch = quote(scratch_root),
    )
}

/// The `sandbox-exec` arguments for one run: the profile travels
/// inline (`-p`), the command tail follows unchanged. Like
/// [`bwrap_shell_argv`], the result excludes the program itself -
/// the caller spawns `sandbox-exec` with this argv.
pub fn seatbelt_shell_argv(profile: &str, program: &str, args: &[String]) -> Vec<String> {
    let mut argv = vec!["-p".to_owned(), profile.to_owned()];
    argv.push(program.to_owned());
    argv.extend(args.iter().cloned());
    argv
}

/// The real machine's probes: PATH lookup for the tools, the build
/// number on Windows. Every failure reads as "not available".
fn real_probe() -> Probe {
    Probe {
        bwrap_available: probe_bwrap(),
        seatbelt_available: probe_seatbelt(),
        windows_build: windows_build(),
    }
}

#[cfg(target_os = "linux")]
fn probe_bwrap() -> bool {
    tool_on_path("bwrap")
}

#[cfg(not(target_os = "linux"))]
fn probe_bwrap() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn probe_seatbelt() -> bool {
    std::path::Path::new("/usr/bin/sandbox-exec").is_file()
}

#[cfg(not(target_os = "macos"))]
fn probe_seatbelt() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn tool_on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// The running Windows build number from the registry; `None` when the
/// key or value cannot be read (fail-honest).
#[cfg(windows)]
fn windows_build() -> Option<u32> {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new("cmd");
    command.args(["/c", "ver"]);
    command.creation_flags(0x0800_0000);
    let output = output_with_timeout(&mut command, PROBE_TIMEOUT).ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    // `Microsoft Windows [Version 10.0.26300.x]`
    let start = text.find("10.0.")? + "10.0.".len();
    let rest = &text[start..];
    let end = rest.find(|ch: char| !ch.is_ascii_digit())?;
    rest[..end].parse().ok()
}

#[cfg(not(windows))]
fn windows_build() -> Option<u32> {
    None
}
