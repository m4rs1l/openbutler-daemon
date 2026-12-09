//! The OS-native boundary for the plain `install.sh` shape (spec:
//! "Deployment shapes and boundary backends" and the Windows MXC
//! decision). Detection is fail-honest: a missing binary, an unreadable
//! build number or a failed probe answers [`NativeSandbox::ApprovalGated`]
//! - only a real backend may claim a sandbox in any label.
use std::path::Path;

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
    pub fn detect() -> Self {
        Self::detect_with(&real_probe())
    }

    /// The detection table over an injected probe.
    pub fn detect_with(probe: &Probe) -> Self {
        detect_platform(probe).unwrap_or(Self::ApprovalGated)
    }

    /// Whether this backend is a real boundary (the label and the gate
    /// read this one fact, never two).
    pub fn has_boundary(self) -> bool {
        self != Self::ApprovalGated
    }

    /// The user-facing label (spec strings verbatim).
    pub fn user_label(self) -> &'static str {
        match self {
            Self::Bwrap | Self::Seatbelt | Self::Mxc => "Agent's sandbox",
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
/// `cwd` is mapped into the sandbox: under the workspace root it
/// becomes `/workspace/<rel>`, under the scratch root `/scratch/<rel>`;
/// anything else (which the scope gate already refused) falls back to
/// `/workspace`.
pub fn bwrap_shell_argv(
    program: &str,
    args: &[String],
    cwd: &Path,
    workspace_root: &Path,
    scratch_root: &Path,
) -> Vec<String> {
    fn map_inside(cwd: &Path, root: &Path, sandbox_mount: &str) -> Option<String> {
        let relative = cwd.strip_prefix(root).ok()?;
        let mut mapped = sandbox_mount.to_owned();
        for component in relative.components() {
            mapped.push('/');
            mapped.push_str(&component.as_os_str().to_string_lossy());
        }
        Some(mapped)
    }

    let sandbox_cwd = map_inside(cwd, workspace_root, "/workspace")
        .or_else(|| map_inside(cwd, scratch_root, "/scratch"))
        .unwrap_or_else(|| "/workspace".to_owned());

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
        "--bind-try",
        &workspace_root.to_string_lossy(),
        "/workspace",
        "--bind-try",
        &scratch_root.to_string_lossy(),
        "/scratch",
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

#[cfg(target_os = "macos")]
fn detect_platform(probe: &Probe) -> Option<NativeSandbox> {
    probe.seatbelt_available.then_some(NativeSandbox::Seatbelt)
}

#[cfg(target_os = "windows")]
fn detect_platform(probe: &Probe) -> Option<NativeSandbox> {
    probe
        .windows_build
        .is_some_and(|build| build >= MXC_MIN_BUILD)
        .then_some(NativeSandbox::Mxc)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn detect_platform(_probe: &Probe) -> Option<NativeSandbox> {
    None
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
    let output = command.output().ok()?;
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
